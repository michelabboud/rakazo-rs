//! Wave 9 batch 2 — mail, tickets, notifications procedures (19
//! client-called rows still Missing in the Wave-7 gap inventory, plus
//! the sibling reads they need: `mail/threads`, `mail/labels/list`,
//! `tickets/get`, `tickets/move`, `notifications/unregisterPush`).
//!
//! Mail (7 gap rows): `mail/mailboxes`, `mail/thread`,
//! `mail/setThreadState`, `mail/send`, `mail/labels/create`,
//! `mail/labels/delete`, `mail/labels/setOnThread`. Ported from
//! `apps/api/src/routes/mail.ts` over the BotMailProvider
//! (`packages/adapters/src/providers/mail/bot/bot-mail-provider.ts`):
//! mailbox id is the bot id, owner-only access, folder/label thread
//! grouping (`groupRowsIntoThreadSummaries`), through-message state
//! updates, label replace-on-thread. Sending mirrors
//! `sendBotEmailCore`'s stored-row semantics (thread inheritance via
//! `inReplyToMessageId`, `Re:` subject derivation, references capped
//! at 20, outbound `<rowId@domain>` Message-ID) minus SMTP delivery
//! and the daily allowance reservation (`reserveBotEmailSend` —
//! Wave-8 provider seam; see module TODO).
//!
//! Tickets (5 gap rows): `tickets/list`, `tickets/create`,
//! `tickets/update`, `tickets/comment`, `tickets/comments`. Ported
//! from `apps/api/src/routes/boards.ts` + the adapter functions in
//! `packages/adapters/src/tasks/ticket-tools.ts`: per-Space board
//! with allocated numbers (`RK-1` refs), scope/status/assignee/text
//! list filters, `completedAt` stamped (kept) on done/closed and
//! cleared otherwise, priority null -> normal on update. Assigning
//! starts work: create/reassign/restore enqueues a wake for the new
//! assignee, exactly the TS `onTicketChange` rule — see
//! [`TicketWakeRecord`] for the enqueue shape (Task+Run `queued`,
//! trigger `tickets`, `ticketWakePrompt(ref)`); the job publish
//! (`wakeRun`) is the Wave-8 seam. A plain status move does not wake.
//!
//! Notifications (7 gap rows): `notifications/subscribe`,
//! `subscribeCalls`, `declineIncomingCall`, `registerCallPush`,
//! `registerPush`, `followWorkActivity`,
//! `registerWorkActivityStarts` (+ `unregisterPush`). Ported from
//! `apps/api/src/routes/account.ts`: push tokens are per-session
//! (`registerPush`/`registerCallPush`/`followWorkActivity`/
//! `registerWorkActivityStarts` answer UNAUTHORIZED without a
//! session), `unregisterPush` ends only the calling session,
//! `followWorkActivity` without a token is a support check returning
//! `{following: <work activities enabled>}`, and declining settles a
//! ringing call (`ringing -> declined`; unknown NOT_FOUND, already
//! settled CONFLICT). The two subscribe procedures are SSE snapshot
//! streams in this offline module: `subscribe` replays
//! roster/organizations/heartbeat frames and `subscribeCalls`
//! replays the user's ringing calls plus heartbeat, each frame as
//! `data: {"json": <event>}` (the oRPC event-iterator form); the
//! live `followChatAlerts`/`followIncomingCalls` broadcast swap is
//! the Wave-8 seam.
//!
//! Wire shapes are `rakazo-contracts` structs in the oRPC
//! `{"json": ...}` envelope; errors reuse `rpc::RpcError` typed
//! envelopes like the sibling routers. All state is module-scoped
//! in-memory with seeded fixtures ([`Mail2Store::new_seeded`]); the
//! Postgres twins swap behind the same dispatch.
//!
//! Auth: every procedure is `signedIn` in TS. Mount with
//! [`router_with_guard`] so `auth_guard` resolves the actor and
//! session; the plain [`router`] (pre-resolver legacy mount, as in
//! `rpc_memory2`) falls back to the fixture actor
//! `user_fixture`/`space_fixture` with a fixture session so offline
//! clients and shape tests get the seeded behaviour.

use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex},
};

use axum::{
    Json, Router,
    body::Bytes,
    extract::{Extension, State},
    http::StatusCode,
    middleware,
    response::{IntoResponse, Response, Sse, sse::Event},
    routing::{MethodRouter, post},
};
use futures_util::stream;
use rakazo_contracts::{
    artifacts::{
        Board, CreateMailLabelInput, CreateTicketInput, DeleteMailLabelInput, GetMailThreadInput,
        GetTicketInput, ListMailThreadsInput, ListTicketsInput, MailFolder, MailLabel, MailMailbox,
        MailMessage, MailProviderKind, MailThreadDetail, MailThreadSummary, SendMailInput,
        SendMailOutput, SetMailThreadLabelsInput, SetMailThreadStateInput,
        SetMailThreadStateOutput, Ticket, TicketComment, TicketPriority, TicketStatus,
        UpdateTicketInput, is_ticket_completed_status, parse_ticket_ref, ticket_ref,
    },
    bots::BotIncomingCall,
    bots::IncomingBotCall,
    ids::{Actor, Id},
    threads_rpc::{
        CallPushPlatform, DeclineIncomingCallInput, FollowWorkActivityInput,
        FollowWorkActivityOutput, NotificationSubscribeEvent, NotificationSubscribeKind,
        RegisterCallPushInput, RegisterPushInput, RegisterWorkActivityStartsInput,
        SubscribeCallsEvent, SubscribeCallsKind, SubscribeCallsPayload,
    },
};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::{
    auth_guard::{ActorContext, SignedInGuard, signed_in_guard},
    rpc::RpcError,
};

const SEED_TIME: &str = "2026-12-11T00:00:00.000Z";
const FIXTURE_USER: &str = "user_fixture";
const FIXTURE_SPACE: &str = "space_fixture";
const FIXTURE_SESSION: &str = "session_fixture";
/// Offline inbound mail domain (TS `inboundEmailDomain` env seam).
const INBOUND_DOMAIN: &str = "inbound.example.com";
const SNIPPET_CHARS: usize = 160;
const DEFAULT_THREAD_LIMIT: i64 = 50;
const MAX_REFERENCES: usize = 20;
const SEEDED_CALL_ID: &str = "00000000-0000-4000-8000-000000000001";

fn now_iso() -> String {
    chrono::Utc::now()
        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string()
}

fn id_of(value: &str) -> Id {
    Id::new(value.to_owned()).expect("fixture id is non-empty without NUL")
}

/// The actor the unguarded mount falls back to (see module doc).
pub fn fixture_actor() -> Actor {
    Actor {
        user_id: id_of(FIXTURE_USER),
        space_id: id_of(FIXTURE_SPACE),
        email: "fixture@example.com".into(),
        is_deployment_owner: false,
    }
}

fn bad_request(message: impl Into<String>) -> RpcError {
    RpcError::bad_request(message)
}

fn bad_input(procedure: &str, problem: impl Into<String>) -> RpcError {
    RpcError::bad_request(format!("{procedure} input is invalid: {}", problem.into()))
}

fn not_found(message: impl Into<String>) -> RpcError {
    RpcError {
        code: "NOT_FOUND",
        message: message.into(),
        status: 404,
    }
}

fn conflict(message: impl Into<String>) -> RpcError {
    RpcError {
        code: "CONFLICT",
        message: message.into(),
        status: 409,
    }
}

fn unauthorized() -> RpcError {
    RpcError {
        code: "UNAUTHORIZED",
        message: "Unauthorized".into(),
        status: 401,
    }
}

/// TS `IsolationError`: another Space's record answers as not found.
fn isolation_not_found() -> RpcError {
    not_found("Resource not found")
}

fn parse<T: DeserializeOwned>(input: &Value, procedure: &str) -> Result<T, RpcError> {
    serde_json::from_value(input.clone()).map_err(|err| bad_input(procedure, format!("{err}")))
}

fn to_value<T: serde::Serialize>(value: &T) -> Value {
    serde_json::to_value(value).expect("contract value serializes")
}

fn ok_true() -> Value {
    json!({ "ok": true })
}

fn char_len(value: &str) -> usize {
    value.chars().count()
}

fn trimmed_len_ok(value: &str, min: usize, max: usize) -> bool {
    (min..=max).contains(&char_len(value.trim()))
}

fn require_session(session_id: Option<&str>) -> Result<(), RpcError> {
    if session_id.is_some_and(|s| !s.is_empty()) {
        Ok(())
    } else {
        Err(unauthorized())
    }
}

/// Standard hyphenated UUID shape (TS `z.string().uuid()` inputs).
fn is_uuid(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.len() != 36 {
        return false;
    }
    bytes.iter().enumerate().all(|(i, b)| {
        if matches!(i, 8 | 13 | 18 | 23) {
            *b == b'-'
        } else {
            b.is_ascii_hexdigit()
        }
    })
}

fn is_hex_token(value: &str, min: usize, max: usize) -> bool {
    (min..=max).contains(&value.len()) && value.chars().all(|c| c.is_ascii_hexdigit())
}

fn no_whitespace_len(value: &str, min: usize, max: usize) -> bool {
    (min..=max).contains(&value.len()) && !value.chars().any(|c| c.is_whitespace())
}

/// TS `BotEmailRecipientSchema`: a plain email address; the domain is
/// lowercased on the way in. Returns the normalized address.
fn normalize_recipient(raw: &str) -> Result<String, RpcError> {
    let addr = raw.trim();
    let invalid = || bad_request(format!("Invalid recipient: {raw}"));
    if addr.is_empty()
        || char_len(addr) > 254
        || addr.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(invalid());
    }
    let Some(at) = addr.rfind('@') else {
        return Err(invalid());
    };
    let (local, domain) = (&addr[..at], &addr[at + 1..]);
    if local.is_empty()
        || char_len(local) > 64
        || domain.is_empty()
        || !domain.contains('.')
        || domain.starts_with('.')
        || domain.ends_with('.')
        || domain
            .split('.')
            .any(|label| label.is_empty() || char_len(label) > 63)
        || !domain
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.')
    {
        return Err(invalid());
    }
    Ok(format!("{local}@{}", domain.to_lowercase()))
}

/// TS `snippetOf`: first 160 chars, whitespace collapsed, trimmed.
fn snippet_of(text: &str) -> String {
    let head: String = text.chars().take(SNIPPET_CHARS).collect();
    head.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// A bot mailbox: the bot row BotMailProvider reads (mailbox id = bot id).
#[derive(Debug, Clone)]
struct BotMailboxRecord {
    space_id: String,
    owner_user_id: String,
    bot_id: String,
    name: String,
    color: String,
    avatar_set: Option<String>,
    email_local: Option<String>,
    pinned: bool,
    archived: bool,
}

impl BotMailboxRecord {
    fn address(&self) -> Option<String> {
        self.email_local
            .as_deref()
            .map(|local| format!("{local}@{INBOUND_DOMAIN}"))
    }
}

/// Flat stored mail message (BotEmailMessage row equivalent).
#[derive(Debug, Clone)]
struct MailMessageRecord {
    id: String,
    space_id: String,
    mailbox_id: String,
    thread_id: String,
    message_id: Option<String>,
    references: Vec<String>,
    from_address: String,
    from_name: String,
    to: Vec<String>,
    cc: Vec<String>,
    subject: String,
    text: String,
    sent: bool,
    verified: bool,
    read_at: Option<String>,
    archived_at: Option<String>,
    received_at: String,
    attachments: Vec<rakazo_contracts::artifacts::MailAttachment>,
    label_ids: Vec<String>,
}

impl MailMessageRecord {
    fn to_dto(&self) -> MailMessage {
        MailMessage {
            id: id_of(&self.id),
            thread_id: id_of(&self.thread_id),
            mailbox_id: id_of(&self.mailbox_id),
            message_id: self.message_id.clone(),
            references: self.references.clone(),
            from_address: self.from_address.clone(),
            from_name: self.from_name.clone(),
            to: self.to.clone(),
            cc: self.cc.clone(),
            subject: self.subject.clone(),
            text: self.text.clone(),
            sent: self.sent,
            verified: self.verified,
            read_at: self.read_at.clone(),
            archived_at: self.archived_at.clone(),
            received_at: self.received_at.clone(),
            attachments: self.attachments.clone(),
            label_ids: self.label_ids.iter().map(|l| id_of(l)).collect(),
        }
    }
}

#[derive(Debug, Clone)]
struct MailLabelRecord {
    id: String,
    space_id: String,
    mailbox_id: String,
    name: String,
    color: Option<String>,
    created_at: String,
}

impl MailLabelRecord {
    fn to_dto(&self) -> MailLabel {
        MailLabel {
            id: id_of(&self.id),
            mailbox_id: id_of(&self.mailbox_id),
            name: self.name.clone(),
            color: self.color.clone(),
            created_at: self.created_at.clone(),
        }
    }
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
struct BoardRecord {
    id: String,
    space_id: String,
    name: String,
    ticket_prefix: String,
    created_at: String,
    updated_at: String,
    next_number: i64,
}

impl BoardRecord {
    #[allow(dead_code)]
    fn to_dto(&self) -> Board {
        Board {
            id: id_of(&self.id),
            space_id: id_of(&self.space_id),
            name: self.name.clone(),
            ticket_prefix: self.ticket_prefix.clone(),
            created_at: self.created_at.clone(),
            updated_at: self.updated_at.clone(),
        }
    }
}

#[derive(Debug, Clone)]
struct TicketRecord {
    id: String,
    board_id: String,
    space_id: String,
    number: i64,
    title: String,
    description: Option<String>,
    status: TicketStatus,
    priority: TicketPriority,
    assignee_bot_id: Option<String>,
    created_by_bot_id: Option<String>,
    created_by_user_id: Option<String>,
    created_at: String,
    updated_at: String,
    completed_at: Option<String>,
    archived_at: Option<String>,
}

impl TicketRecord {
    fn to_dto(&self, prefix: &str) -> Ticket {
        Ticket {
            id: id_of(&self.id),
            board_id: id_of(&self.board_id),
            space_id: id_of(&self.space_id),
            number: self.number,
            ref_: ticket_ref(prefix, self.number),
            title: self.title.clone(),
            description: self.description.clone(),
            status: self.status,
            priority: self.priority,
            assignee_bot_id: self.assignee_bot_id.as_deref().map(id_of),
            created_by_bot_id: self.created_by_bot_id.as_deref().map(id_of),
            created_by_user_id: self.created_by_user_id.as_deref().map(id_of),
            created_at: self.created_at.clone(),
            updated_at: self.updated_at.clone(),
            completed_at: self.completed_at.clone(),
            archived_at: Some(self.archived_at.clone()),
        }
    }
}

#[derive(Debug, Clone)]
struct TicketCommentRecord {
    id: String,
    ticket_id: String,
    body: String,
    author_bot_id: Option<String>,
    author_user_id: Option<String>,
    created_at: String,
    updated_at: String,
}

/// The wake enqueued when a ticket is assigned (or restored) to a bot:
/// TS `wakeTicketAssignee` creates a queued Task carrying
/// `ticketWakePrompt(ref)` plus a queued Run with trigger `tickets`,
/// then publishes the run (`wakeRun`). Offline the publish is this
/// record; the job publisher swaps in Wave 8. A wake only enqueues
/// for a bot that still owns an unarchived, incomplete ticket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TicketWakeRecord {
    pub space_id: String,
    pub board_id: String,
    pub ticket_id: String,
    pub ticket_ref: String,
    pub assignee_bot_id: String,
    pub trigger: String,
    pub task_status: String,
    pub run_status: String,
    pub prompt: String,
}

/// TS `ticketWakePrompt` (`runs/wakeups/wakes.prompt.ts`): the queued
/// task prompt naming the ticket ref.
fn ticket_wake_prompt(ticket_ref: &str) -> String {
    format!(
        "Work on ticket {ticket_ref}. Read it with ticket_get. Keep progress in ticket comments and update its status with ticket_update. Use ask or approval cards when user input is needed."
    )
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
struct PushRecord {
    token: String,
    presentation: Option<String>,
    session_id: String,
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
struct CallDeviceRecord {
    platform: CallPushPlatform,
    expo_token: Option<String>,
    voip_token: Option<String>,
    session_id: String,
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
struct IncomingCallRecord {
    call_id: String,
    user_id: String,
    space_id: String,
    bot_id: String,
    bot_name: String,
    bot_color: String,
    thread_id: String,
    reason: String,
    opening: String,
    expires_at: String,
    /// `ringing` until settled; decline settles to `declined`.
    status: &'static str,
}

#[derive(Debug)]
struct Inner {
    bots: Vec<BotMailboxRecord>,
    messages: Vec<MailMessageRecord>,
    labels: Vec<MailLabelRecord>,
    boards: HashMap<String, BoardRecord>,
    tickets: Vec<TicketRecord>,
    comments: Vec<TicketCommentRecord>,
    wakes: Vec<TicketWakeRecord>,
    user_names: HashMap<(String, String), String>,
    push_tokens: HashMap<String, Vec<PushRecord>>,
    call_devices: HashMap<(String, String), CallDeviceRecord>,
    work_starts: HashMap<String, String>,
    work_followed_sessions: HashSet<(String, String)>,
    incoming_calls: Vec<IncomingCallRecord>,
    next_message: u64,
    next_label: u64,
    next_ticket: u64,
    next_comment: u64,
}

/// In-memory mail/tickets/notifications store. `TODO(wave-8+)`: swap
/// the Vecs/maps for their Postgres tables behind the same dispatch.
#[derive(Debug)]
pub struct Mail2Store {
    inner: Mutex<Inner>,
}

/// `tickets/comments` input (inline object in artifacts-rpc.ts).
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct TicketCommentsInput {
    ticket_id: Id,
}

#[allow(clippy::too_many_arguments)]
fn seed_message(
    inner: &mut Inner,
    id: &str,
    mailbox_id: &str,
    thread_id: &str,
    message_id: Option<&str>,
    references: Vec<String>,
    from_address: &str,
    from_name: &str,
    to: Vec<String>,
    subject: &str,
    text: &str,
    sent: bool,
    read_at: Option<&str>,
    archived_at: Option<&str>,
    received_at: &str,
    label_ids: Vec<String>,
) {
    inner.messages.push(MailMessageRecord {
        id: id.to_owned(),
        space_id: FIXTURE_SPACE.to_owned(),
        mailbox_id: mailbox_id.to_owned(),
        thread_id: thread_id.to_owned(),
        message_id: message_id.map(str::to_owned),
        references,
        from_address: from_address.to_owned(),
        from_name: from_name.to_owned(),
        to,
        cc: Vec::new(),
        subject: subject.to_owned(),
        text: text.to_owned(),
        sent,
        verified: !sent,
        read_at: read_at.map(str::to_owned),
        archived_at: archived_at.map(str::to_owned),
        received_at: received_at.to_owned(),
        attachments: Vec::new(),
        label_ids,
    });
}

impl Mail2Store {
    /// Seeded store: two bot mailboxes, a short inbox (one multi-
    /// message thread, one unread, one archived), one board with
    /// three tickets, and one ringing incoming call.
    pub fn new_seeded() -> Self {
        let mut inner = Inner {
            bots: Vec::new(),
            messages: Vec::new(),
            labels: Vec::new(),
            boards: HashMap::new(),
            tickets: Vec::new(),
            comments: Vec::new(),
            wakes: Vec::new(),
            user_names: HashMap::new(),
            push_tokens: HashMap::new(),
            call_devices: HashMap::new(),
            work_starts: HashMap::new(),
            work_followed_sessions: HashSet::new(),
            incoming_calls: Vec::new(),
            next_message: 0,
            next_label: 0,
            next_ticket: 0,
            next_comment: 0,
        };
        inner.bots.push(BotMailboxRecord {
            space_id: FIXTURE_SPACE.into(),
            owner_user_id: FIXTURE_USER.into(),
            bot_id: "bot_fixture_chief".into(),
            name: "Chief".into(),
            color: "#2563eb".into(),
            avatar_set: None,
            email_local: Some("chief".into()),
            pinned: true,
            archived: false,
        });
        inner.bots.push(BotMailboxRecord {
            space_id: FIXTURE_SPACE.into(),
            owner_user_id: "user_other".into(),
            bot_id: "bot_fixture_helper".into(),
            name: "Helper".into(),
            color: "#16a34a".into(),
            avatar_set: None,
            email_local: Some("helper".into()),
            pinned: false,
            archived: false,
        });
        inner.labels.push(MailLabelRecord {
            id: "label_fixture_work".into(),
            space_id: FIXTURE_SPACE.into(),
            mailbox_id: "bot_fixture_chief".into(),
            name: "Work".into(),
            color: Some("#2563eb".into()),
            created_at: SEED_TIME.into(),
        });
        let chief_addr = "chief@inbound.example.com";
        seed_message(
            &mut inner,
            "msg_fixture_1",
            "bot_fixture_chief",
            "thread_mail_fixture_1",
            Some("<msg1@inbound.example.com>"),
            vec![],
            "alice@example.com",
            "Alice Anders",
            vec![chief_addr.into()],
            "Launch plan",
            "Please review the attached launch plan.\n\nIt   has\n  whitespace\tand a long tail of detail for the snippet test.",
            false,
            None,
            None,
            "2026-12-11T09:00:00.000Z",
            vec![],
        );
        seed_message(
            &mut inner,
            "msg_fixture_2",
            "bot_fixture_chief",
            "thread_mail_fixture_1",
            Some("<msg2@inbound.example.com>"),
            vec!["<msg1@inbound.example.com>".into()],
            "bob@example.com",
            "Bob Brown",
            vec![chief_addr.into()],
            "Re: Launch plan",
            "Seconded — shipping Friday works for me.",
            false,
            Some("2026-12-11T10:05:00.000Z"),
            None,
            "2026-12-11T10:00:00.000Z",
            vec![],
        );
        seed_message(
            &mut inner,
            "msg_fixture_3",
            "bot_fixture_chief",
            "thread_mail_fixture_1",
            Some("<msg3@inbound.example.com>"),
            vec![
                "<msg1@inbound.example.com>".into(),
                "<msg2@inbound.example.com>".into(),
            ],
            chief_addr,
            "Chief",
            vec!["alice@example.com".into()],
            "Re: Launch plan",
            "Thanks both — Friday it is.",
            true,
            Some("2026-12-11T11:00:00.000Z"),
            None,
            "2026-12-11T11:00:00.000Z",
            vec![],
        );
        seed_message(
            &mut inner,
            "msg_fixture_4",
            "bot_fixture_chief",
            "thread_mail_fixture_2",
            Some("<msg4@inbound.example.com>"),
            vec![],
            "carol@example.com",
            "Carol Clark",
            vec![chief_addr.into()],
            "Invoice #42",
            "Your invoice for December is ready.",
            false,
            None,
            None,
            "2026-12-11T12:00:00.000Z",
            vec!["label_fixture_work".into()],
        );
        seed_message(
            &mut inner,
            "msg_fixture_5",
            "bot_fixture_chief",
            "thread_mail_fixture_3",
            Some("<msg5@inbound.example.com>"),
            vec![],
            "dave@example.com",
            "Dave Doe",
            vec![chief_addr.into()],
            "Old newsletter",
            "Last month's news digest.",
            false,
            Some("2026-12-10T08:05:00.000Z"),
            Some("2026-12-10T08:06:00.000Z"),
            "2026-12-10T08:00:00.000Z",
            vec![],
        );
        seed_message(
            &mut inner,
            "msg_fixture_6",
            "bot_fixture_helper",
            "thread_mail_fixture_9",
            Some("<msg6@inbound.example.com>"),
            vec![],
            "erin@example.com",
            "Erin Evans",
            vec!["helper@inbound.example.com".into()],
            "Helper hello",
            "A note for the helper bot.",
            false,
            None,
            None,
            "2026-12-11T12:30:00.000Z",
            vec![],
        );
        inner.user_names.insert(
            (FIXTURE_SPACE.into(), FIXTURE_USER.into()),
            "Fixture User".into(),
        );
        let mut board = BoardRecord {
            id: "board_fixture".into(),
            space_id: FIXTURE_SPACE.into(),
            name: "Board".into(),
            ticket_prefix: "RK".into(),
            created_at: SEED_TIME.into(),
            updated_at: SEED_TIME.into(),
            next_number: 4,
        };
        let _ = &mut board;
        inner.boards.insert(FIXTURE_SPACE.to_owned(), board);
        inner.tickets.push(TicketRecord {
            id: "ticket_fixture_1".into(),
            board_id: "board_fixture".into(),
            space_id: FIXTURE_SPACE.into(),
            number: 1,
            title: "Fix login redirect".into(),
            description: Some("The dashboard link drops the return path.".into()),
            status: TicketStatus::Todo,
            priority: TicketPriority::High,
            assignee_bot_id: Some("bot_fixture_chief".into()),
            created_by_bot_id: None,
            created_by_user_id: Some(FIXTURE_USER.into()),
            created_at: SEED_TIME.into(),
            updated_at: SEED_TIME.into(),
            completed_at: None,
            archived_at: None,
        });
        inner.tickets.push(TicketRecord {
            id: "ticket_fixture_2".into(),
            board_id: "board_fixture".into(),
            space_id: FIXTURE_SPACE.into(),
            number: 2,
            title: "Write docs".into(),
            description: None,
            status: TicketStatus::Done,
            priority: TicketPriority::Normal,
            assignee_bot_id: Some("bot_fixture_chief".into()),
            created_by_bot_id: None,
            created_by_user_id: Some(FIXTURE_USER.into()),
            created_at: SEED_TIME.into(),
            updated_at: "2026-12-11T01:00:00.000Z".into(),
            completed_at: Some("2026-12-11T01:00:00.000Z".into()),
            archived_at: None,
        });
        inner.tickets.push(TicketRecord {
            id: "ticket_fixture_3".into(),
            board_id: "board_fixture".into(),
            space_id: FIXTURE_SPACE.into(),
            number: 3,
            title: "Archived cleanup".into(),
            description: None,
            status: TicketStatus::Todo,
            priority: TicketPriority::Low,
            assignee_bot_id: Some("bot_fixture_chief".into()),
            created_by_bot_id: None,
            created_by_user_id: Some(FIXTURE_USER.into()),
            created_at: SEED_TIME.into(),
            updated_at: SEED_TIME.into(),
            completed_at: None,
            archived_at: Some("2026-12-11T02:00:00.000Z".into()),
        });
        inner.comments.push(TicketCommentRecord {
            id: "ticket_comment_fixture_1".into(),
            ticket_id: "ticket_fixture_1".into(),
            body: "Looking into this.".into(),
            author_bot_id: None,
            author_user_id: Some(FIXTURE_USER.into()),
            created_at: SEED_TIME.into(),
            updated_at: SEED_TIME.into(),
        });
        inner.incoming_calls.push(IncomingCallRecord {
            call_id: SEEDED_CALL_ID.into(),
            user_id: FIXTURE_USER.into(),
            space_id: FIXTURE_SPACE.into(),
            bot_id: "bot_fixture_chief".into(),
            bot_name: "Chief".into(),
            bot_color: "#2563eb".into(),
            thread_id: "thread_fixture_chief".into(),
            reason: "status update".into(),
            opening: "Hello, I finished the report.".into(),
            expires_at: "2026-12-11T01:00:00.000Z".into(),
            status: "ringing",
        });
        inner.next_message = 6;
        inner.next_label = 1;
        inner.next_ticket = 3;
        inner.next_comment = 1;
        Self {
            inner: Mutex::new(inner),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Wakes enqueued by ticket assignment/restore, in order (tests,
    /// the Wave-8 job publisher).
    pub fn pending_wakes(&self) -> Vec<TicketWakeRecord> {
        self.lock().wakes.clone()
    }

    /// Seed/upsert a bot mailbox in a space (tests, scripted boot).
    pub fn seed_bot_mailbox(
        &self,
        space_id: &str,
        owner_user_id: &str,
        bot_id: &str,
        name: &str,
        email_local: Option<&str>,
    ) {
        let mut inner = self.lock();
        inner.bots.retain(|bot| bot.bot_id != bot_id);
        inner.bots.push(BotMailboxRecord {
            space_id: space_id.to_owned(),
            owner_user_id: owner_user_id.to_owned(),
            bot_id: bot_id.to_owned(),
            name: name.to_owned(),
            color: "#2563eb".into(),
            avatar_set: None,
            email_local: email_local.map(str::to_owned),
            pinned: false,
            archived: false,
        });
    }

    /// Seed a user's display name (comment authorName).
    pub fn seed_user_name(&self, space_id: &str, user_id: &str, name: &str) {
        self.lock()
            .user_names
            .insert((space_id.to_owned(), user_id.to_owned()), name.to_owned());
    }

    /// Seed a ringing incoming call for a user; returns its call id.
    pub fn seed_incoming_call(
        &self,
        user_id: &str,
        space_id: &str,
        bot_id: &str,
        thread_id: &str,
        call_id: &str,
    ) -> String {
        let mut inner = self.lock();
        let bot = inner.bots.iter().find(|bot| bot.bot_id == bot_id).cloned();
        let (bot_name, bot_color) = bot
            .as_ref()
            .map(|bot| (bot.name.clone(), bot.color.clone()))
            .unwrap_or_else(|| ("Bot".into(), "#2563eb".into()));
        inner.incoming_calls.push(IncomingCallRecord {
            call_id: call_id.to_owned(),
            user_id: user_id.to_owned(),
            space_id: space_id.to_owned(),
            bot_id: bot_id.to_owned(),
            bot_name,
            bot_color,
            thread_id: thread_id.to_owned(),
            reason: "status update".into(),
            opening: "Hello.".into(),
            expires_at: "2026-12-11T01:00:00.000Z".into(),
            status: "ringing",
        });
        call_id.to_owned()
    }

    /// TS `requireOwnedBot`: mailbox owner in the actor's Space, else
    /// NOT_FOUND "Mailbox not found" (any other Space/user included).
    fn require_owned_bot(
        inner: &Inner,
        actor: &Actor,
        mailbox_id: &str,
    ) -> Result<BotMailboxRecord, RpcError> {
        inner
            .bots
            .iter()
            .find(|bot| {
                bot.bot_id == mailbox_id
                    && bot.space_id == actor.space_id.as_str()
                    && bot.owner_user_id == actor.user_id.as_str()
                    && !bot.archived
            })
            .cloned()
            .ok_or_else(|| not_found("Mailbox not found"))
    }

    /// TS `listMailboxes` bot set: the actor's unarchived bots with an
    /// email address, pinned first then name ascending.
    fn actor_mailboxes(inner: &Inner, actor: &Actor) -> Vec<BotMailboxRecord> {
        let mut bots: Vec<BotMailboxRecord> = inner
            .bots
            .iter()
            .filter(|bot| {
                bot.space_id == actor.space_id.as_str()
                    && bot.owner_user_id == actor.user_id.as_str()
                    && !bot.archived
                    && bot.email_local.is_some()
            })
            .cloned()
            .collect();
        bots.sort_by(|a, b| b.pinned.cmp(&a.pinned).then_with(|| a.name.cmp(&b.name)));
        bots
    }

    /// TS `ensureBoard`: the Space's board, created on first use.
    fn ensure_board(inner: &mut Inner, space_id: &str) -> BoardRecord {
        if let Some(board) = inner.boards.get(space_id) {
            return board.clone();
        }
        let board = BoardRecord {
            id: format!("board_{space_id}"),
            space_id: space_id.to_owned(),
            name: "Board".into(),
            ticket_prefix: "RK".into(),
            created_at: SEED_TIME.into(),
            updated_at: SEED_TIME.into(),
            next_number: 1,
        };
        inner.boards.insert(space_id.to_owned(), board.clone());
        board
    }

    /// TS `resolveSpaceBoard`: an explicit boardId must be this
    /// Space's board, else BAD_REQUEST "Unknown board."
    fn resolve_board(
        inner: &mut Inner,
        space_id: &str,
        board_id: Option<&str>,
    ) -> Result<BoardRecord, RpcError> {
        let board = Self::ensure_board(inner, space_id);
        match board_id {
            None => Ok(board),
            Some(id) if id == board.id => Ok(board),
            Some(_) => inner
                .boards
                .values()
                .find(|candidate| {
                    candidate.space_id == space_id && candidate.id == board_id.unwrap()
                })
                .cloned()
                .ok_or_else(|| bad_request("Unknown board.")),
        }
    }

    /// TS `ownBotInSpace`: an unarchived bot owned by the acting user
    /// in their Space (the route's `repos.getBot` uses the same set
    /// here because assignable bots are exactly the actor's own).
    fn own_bot(inner: &Inner, actor: &Actor, bot_id: &str) -> bool {
        inner.bots.iter().any(|bot| {
            bot.bot_id == bot_id
                && bot.space_id == actor.space_id.as_str()
                && bot.owner_user_id == actor.user_id.as_str()
                && !bot.archived
        })
    }

    /// TS `wakeTicketAssignee` gates beyond `onTicketChange`: the
    /// ticket is unarchived and not in a completed status.
    fn enqueue_wake(inner: &mut Inner, ticket: &TicketRecord, prefix: &str) {
        if ticket.archived_at.is_some() || is_ticket_completed_status(ticket.status) {
            return;
        }
        let Some(assignee) = ticket.assignee_bot_id.clone() else {
            return;
        };
        let ticket_ref = ticket_ref(prefix, ticket.number);
        inner.wakes.push(TicketWakeRecord {
            space_id: ticket.space_id.clone(),
            board_id: ticket.board_id.clone(),
            ticket_id: ticket.id.clone(),
            ticket_ref: ticket_ref.clone(),
            assignee_bot_id: assignee,
            trigger: "tickets".into(),
            task_status: "queued".into(),
            run_status: "queued".into(),
            prompt: ticket_wake_prompt(&ticket_ref),
        });
    }

    /// Dispatch one procedure. `session_id` is the caller's session
    /// when the guard resolved one (push registration requires it);
    /// the unguarded mount passes the fixture session.
    pub fn dispatch(
        &self,
        actor: &Actor,
        session_id: Option<&str>,
        domain: &str,
        procedure: &str,
        input: &Value,
    ) -> Result<Value, RpcError> {
        match (domain, procedure) {
            ("mail", "mailboxes") => self.mail_mailboxes(actor),
            ("mail", "threads") => self.mail_threads(actor, input),
            ("mail", "thread") => self.mail_thread(actor, input),
            ("mail", "setThreadState") => self.mail_set_thread_state(actor, input),
            ("mail", "send") => self.mail_send(actor, input),
            ("mail", "labels/list") => self.mail_labels_list(actor, input),
            ("mail", "labels/create") => self.mail_labels_create(actor, input),
            ("mail", "labels/delete") => self.mail_labels_delete(actor, input),
            ("mail", "labels/setOnThread") => self.mail_labels_set_on_thread(actor, input),
            ("tickets", "list") => self.tickets_list(actor, input),
            ("tickets", "get") => self.tickets_get(actor, input),
            ("tickets", "create") => self.tickets_create(actor, input),
            ("tickets", "update") => self.tickets_update(actor, input),
            ("tickets", "move") => self.tickets_move(actor, input),
            ("tickets", "comment") => self.tickets_comment(actor, input),
            ("tickets", "comments") => self.tickets_comments(actor, input),
            ("notifications", "declineIncomingCall") => {
                self.notifications_decline_call(actor, input)
            }
            ("notifications", "registerCallPush") => {
                self.notifications_register_call_push(actor, session_id, input)
            }
            ("notifications", "registerPush") => {
                self.notifications_register_push(actor, session_id, input)
            }
            ("notifications", "unregisterPush") => {
                self.notifications_unregister_push(actor, session_id)
            }
            ("notifications", "followWorkActivity") => {
                self.notifications_follow_work_activity(actor, session_id, input)
            }
            ("notifications", "registerWorkActivityStarts") => {
                self.notifications_register_work_starts(actor, session_id, input)
            }
            ("notifications", "subscribe") | ("notifications", "subscribeCalls") => Err(
                bad_request("notifications subscribe is a streaming procedure; use the SSE route"),
            ),
            _ => Err(RpcError::not_found(&format!("{domain}/{procedure}"))),
        }
    }

    fn mail_mailboxes(&self, actor: &Actor) -> Result<Value, RpcError> {
        let inner = self.lock();
        let mailboxes: Vec<MailMailbox> = Self::actor_mailboxes(&inner, actor)
            .iter()
            .map(|bot| {
                let unread_count = inner
                    .messages
                    .iter()
                    .filter(|m| {
                        m.space_id == bot.space_id
                            && m.mailbox_id == bot.bot_id
                            && !m.sent
                            && m.read_at.is_none()
                            && m.archived_at.is_none()
                    })
                    .count() as i64;
                MailMailbox {
                    id: id_of(&bot.bot_id),
                    provider: MailProviderKind::Bot,
                    address: bot.address().unwrap_or_default(),
                    display_name: bot.name.clone(),
                    bot_id: Some(id_of(&bot.bot_id)),
                    bot_color: Some(bot.color.clone()),
                    bot_avatar_set: bot.avatar_set.clone(),
                    unread_count,
                }
            })
            .collect();
        Ok(to_value(&mailboxes))
    }

    /// TS `groupRowsIntoThreadSummaries` folder/label filtering over
    /// one (mailbox, thread) group sorted by (receivedAt, id).
    fn thread_summary(
        group: &[MailMessageRecord],
        folder: MailFolder,
        label_id: Option<&str>,
    ) -> Option<MailThreadSummary> {
        let label_ids: Vec<String> = {
            let mut seen: Vec<String> = Vec::new();
            for m in group {
                for label in &m.label_ids {
                    if !seen.contains(label) {
                        seen.push(label.clone());
                    }
                }
            }
            seen
        };
        if let Some(label) = label_id
            && !label_ids.iter().any(|l| l == label)
        {
            return None;
        }
        let has_active_inbound = group.iter().any(|m| !m.sent && m.archived_at.is_none());
        let has_unread = group
            .iter()
            .any(|m| !m.sent && m.read_at.is_none() && m.archived_at.is_none());
        let has_sent = group.iter().any(|m| m.sent);
        let is_archived = group.iter().all(|m| m.archived_at.is_some());
        if label_id.is_none() {
            let keep = match folder {
                MailFolder::Inbox => has_active_inbound,
                MailFolder::Sent => has_sent,
                MailFolder::Archived => is_archived,
                MailFolder::Unread => has_unread,
            };
            if !keep {
                return None;
            }
        }
        let first = &group[0];
        let latest = group.last().expect("non-empty group");
        let participants: Vec<String> = {
            let mut seen: Vec<String> = Vec::new();
            for m in group {
                let name = if !m.from_name.is_empty() {
                    m.from_name.clone()
                } else {
                    m.from_address.clone()
                };
                if !name.is_empty() && !seen.contains(&name) {
                    seen.push(name);
                }
            }
            seen
        };
        Some(MailThreadSummary {
            id: id_of(&first.thread_id),
            mailbox_id: id_of(&first.mailbox_id),
            subject: if !first.subject.is_empty() {
                first.subject.clone()
            } else {
                latest.subject.clone()
            },
            snippet: snippet_of(&latest.text),
            from_address: latest.from_address.clone(),
            from_name: latest.from_name.clone(),
            participants,
            last_message_id: id_of(&latest.id),
            last_message_at: latest.received_at.clone(),
            message_count: group.len() as i64,
            unread: has_unread,
            archived: is_archived,
            has_sent,
            has_attachments: group.iter().any(|m| !m.attachments.is_empty()),
            label_ids: label_ids.iter().map(|l| id_of(l)).collect(),
        })
    }

    fn mail_threads(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        const PROC: &str = "mail/threads";
        let parsed: ListMailThreadsInput = parse(input, PROC)?;
        if let Some(limit) = parsed.limit
            && !(1..=100).contains(&limit)
        {
            return Err(bad_input(PROC, "limit must be between 1 and 100"));
        }
        let limit = parsed.limit.unwrap_or(DEFAULT_THREAD_LIMIT);
        let inner = self.lock();
        let bot_ids: Vec<String> = match &parsed.mailbox_id {
            Some(mailbox_id) => {
                let bot = Self::require_owned_bot(&inner, actor, mailbox_id.as_str())?;
                vec![bot.bot_id]
            }
            None => Self::actor_mailboxes(&inner, actor)
                .iter()
                .map(|bot| bot.bot_id.clone())
                .collect(),
        };
        if bot_ids.is_empty() {
            return Ok(json!({ "threads": [] }));
        }
        let search = parsed
            .search
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_lowercase);
        let mut groups: Vec<Vec<MailMessageRecord>> = Vec::new();
        for bot_id in &bot_ids {
            let mut by_thread: Vec<(String, Vec<MailMessageRecord>)> = Vec::new();
            for message in inner
                .messages
                .iter()
                .filter(|m| m.space_id == actor.space_id.as_str() && &m.mailbox_id == bot_id)
            {
                // Search below selects whole threads (any matching
                // message), mirroring the TS matched-pairs step.
                match by_thread.iter_mut().find(|(t, _)| t == &message.thread_id) {
                    Some((_, group)) => group.push(message.clone()),
                    None => by_thread.push((message.thread_id.clone(), vec![message.clone()])),
                }
            }
            for (_, mut group) in by_thread {
                group.sort_by(|a, b| {
                    a.received_at
                        .cmp(&b.received_at)
                        .then_with(|| a.id.cmp(&b.id))
                });
                groups.push(group);
            }
        }
        if let Some(query) = &search {
            groups.retain(|group| {
                group.iter().any(|m| {
                    m.from_address.to_lowercase().contains(query)
                        || m.from_name.to_lowercase().contains(query)
                        || m.subject.to_lowercase().contains(query)
                        || m.text.to_lowercase().contains(query)
                })
            });
        }
        let mut summaries: Vec<MailThreadSummary> = groups
            .iter()
            .filter_map(|group| {
                Self::thread_summary(
                    group,
                    parsed.folder,
                    parsed.label_id.as_ref().map(|i| i.as_str()),
                )
            })
            .collect();
        summaries.sort_by(|a, b| b.last_message_at.cmp(&a.last_message_at));
        summaries.truncate(limit.max(0) as usize);
        Ok(json!({ "threads": to_value(&summaries) }))
    }

    fn mail_thread(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        const PROC: &str = "mail/thread";
        let parsed: GetMailThreadInput = parse(input, PROC)?;
        let inner = self.lock();
        let bot = Self::require_owned_bot(&inner, actor, parsed.mailbox_id.as_str())?;
        let mut rows: Vec<MailMessageRecord> = inner
            .messages
            .iter()
            .filter(|m| {
                m.space_id == actor.space_id.as_str()
                    && m.mailbox_id == bot.bot_id
                    && m.thread_id == parsed.thread_id.as_str()
            })
            .cloned()
            .collect();
        if rows.is_empty() {
            return Err(not_found("Thread not found"));
        }
        rows.sort_by(|a, b| {
            a.received_at
                .cmp(&b.received_at)
                .then_with(|| a.id.cmp(&b.id))
        });
        let mut labels: Vec<MailLabel> = Vec::new();
        for message in &rows {
            for label_id in &message.label_ids {
                if labels.iter().any(|l| l.id.as_str() == label_id) {
                    continue;
                }
                if let Some(record) = inner
                    .labels
                    .iter()
                    .find(|l| &l.id == label_id && l.mailbox_id == bot.bot_id)
                {
                    labels.push(record.to_dto());
                }
            }
        }
        labels.sort_by(|a, b| a.name.cmp(&b.name));
        let detail = MailThreadDetail {
            id: parsed.thread_id.clone(),
            mailbox_id: id_of(&bot.bot_id),
            subject: rows.first().map(|m| m.subject.clone()).unwrap_or_default(),
            messages: rows.iter().map(|m| m.to_dto()).collect(),
            labels,
        };
        Ok(to_value(&detail))
    }

    fn mail_set_thread_state(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        const PROC: &str = "mail/setThreadState";
        let parsed: SetMailThreadStateInput = parse(input, PROC)?;
        if parsed.read.is_none() && parsed.archived.is_none() {
            return Err(bad_request("Specify read or archived"));
        }
        let mut inner = self.lock();
        let bot = Self::require_owned_bot(&inner, actor, parsed.mailbox_id.as_str())?;
        let in_thread = |m: &MailMessageRecord| {
            m.space_id == actor.space_id.as_str()
                && m.mailbox_id == bot.bot_id
                && m.thread_id == parsed.thread_id.as_str()
        };
        // `throughMessageId` bounds by (receivedAt, id) within the thread.
        let boundary: Option<(String, String)> = match &parsed.through_message_id {
            Some(message_id) => {
                let found = inner
                    .messages
                    .iter()
                    .find(|m| in_thread(m) && m.id == message_id.as_str());
                match found {
                    Some(m) => Some((m.received_at.clone(), m.id.clone())),
                    None => return Err(not_found("Message not found in thread")),
                }
            }
            None => None,
        };
        let through = |m: &MailMessageRecord| match &boundary {
            None => true,
            Some((at, id)) => (m.received_at.as_str(), m.id.as_str()) <= (at.as_str(), id.as_str()),
        };
        let now = now_iso();
        let mut updated: i64 = 0;
        if let Some(read) = parsed.read {
            let mut count: i64 = 0;
            for m in inner
                .messages
                .iter_mut()
                .filter(|m| in_thread(m) && through(m))
            {
                let matches = if read { m.read_at.is_none() } else { !m.sent };
                if matches {
                    m.read_at = if read { Some(now.clone()) } else { None };
                    count += 1;
                }
            }
            updated = count;
        }
        if let Some(archived) = parsed.archived {
            let mut count: i64 = 0;
            for m in inner
                .messages
                .iter_mut()
                .filter(|m| in_thread(m) && through(m))
            {
                m.archived_at = if archived { Some(now.clone()) } else { None };
                count += 1;
            }
            updated = updated.max(count);
        }
        Ok(to_value(&SetMailThreadStateOutput {
            thread_id: parsed.thread_id.clone(),
            updated,
        }))
    }

    fn mail_send(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        const PROC: &str = "mail/send";
        let parsed: SendMailInput = parse(input, PROC)?;
        if parsed.to.is_empty() {
            return Err(bad_request("Name at least one recipient."));
        }
        let cc = parsed.cc.clone().unwrap_or_default();
        if parsed.to.len() + cc.len() > 10 {
            return Err(bad_request("Send to at most 10 people at once."));
        }
        if parsed.to.len() > 10 || cc.len() > 10 {
            return Err(bad_input(PROC, "too many recipients"));
        }
        let to: Vec<String> = parsed
            .to
            .iter()
            .map(|addr| normalize_recipient(addr))
            .collect::<Result<_, _>>()?;
        let cc: Vec<String> = cc
            .iter()
            .map(|addr| normalize_recipient(addr))
            .collect::<Result<_, _>>()?;
        let text = parsed.text.trim().to_owned();
        if text.is_empty() || char_len(&text) > 20_000 {
            return Err(bad_request(
                "The email body is empty or exceeds the maximum length.",
            ));
        }
        if let Some(subject) = &parsed.subject
            && char_len(subject.trim()) > 500
        {
            return Err(bad_input(PROC, "subject too long"));
        }
        let mut inner = self.lock();
        let bot = Self::require_owned_bot(&inner, actor, parsed.mailbox_id.as_str())?;
        let address = bot
            .address()
            .ok_or_else(|| not_found("You don't have an email address yet."))?;
        // Reply threading: inherit the original's thread and references.
        let original = match &parsed.in_reply_to_message_id {
            Some(message_id) => {
                let found = inner
                    .messages
                    .iter()
                    .find(|m| {
                        m.space_id == actor.space_id.as_str()
                            && m.mailbox_id == bot.bot_id
                            && m.id == message_id.as_str()
                    })
                    .cloned();
                match found {
                    Some(m) => Some(m),
                    None => {
                        return Err(not_found("No email with that id in your inbox."));
                    }
                }
            }
            None => None,
        };
        let raw_subject = match parsed.subject.as_deref().map(str::trim) {
            Some(s) if !s.is_empty() => s.to_owned(),
            _ => match &original {
                Some(o) if o.subject.to_lowercase().starts_with("re:") => o.subject.clone(),
                Some(o) => format!("Re: {}", o.subject),
                None => String::new(),
            },
        };
        let subject: String = raw_subject
            .replace(['\r', '\n'], " ")
            .chars()
            .take(500)
            .collect();
        let subject = subject.trim().to_owned();
        if subject.is_empty() {
            return Err(bad_request("Give the email a subject."));
        }
        let references: Vec<String> = match &original {
            Some(o) => {
                if let Some(message_id) = &o.message_id {
                    let mut refs = o.references.clone();
                    refs.push(message_id.clone());
                    refs.split_off(refs.len().saturating_sub(MAX_REFERENCES))
                } else {
                    o.references.clone()
                }
            }
            None => Vec::new(),
        };
        inner.next_message += 1;
        let row_id = format!("msg_seed_{}", inner.next_message);
        let thread_id = original
            .as_ref()
            .map(|o| o.thread_id.clone())
            .unwrap_or_else(|| row_id.clone());
        let message_id = format!("<{row_id}@{INBOUND_DOMAIN}>");
        let now = now_iso();
        inner.messages.push(MailMessageRecord {
            id: row_id.clone(),
            space_id: actor.space_id.as_str().to_owned(),
            mailbox_id: bot.bot_id.clone(),
            thread_id: thread_id.clone(),
            message_id: Some(message_id.clone()),
            references,
            from_address: address.clone(),
            from_name: bot.name.clone(),
            to: to.clone(),
            cc: cc.clone(),
            subject,
            text,
            sent: true,
            verified: true,
            read_at: Some(now.clone()),
            archived_at: None,
            received_at: now,
            attachments: Vec::new(),
            label_ids: Vec::new(),
        });
        // Contracts `SendMailOutput` lacks `rename_all = "camelCase"`
        // (sibling-owned crate); emit the TS camelCase wire keys here.
        let _ = SendMailOutput {
            id: id_of(&row_id),
            thread_id: id_of(&thread_id),
            message_id: Some(message_id.clone()),
            from: address.clone(),
            to: to.clone(),
            cc: cc.clone(),
        };
        Ok(json!({
            "id": row_id,
            "threadId": thread_id,
            "messageId": message_id,
            "from": address,
            "to": to,
            "cc": cc,
        }))
    }

    fn mail_labels_list(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        const PROC: &str = "mail/labels/list";
        let mailbox_id: Id =
            parse::<rakazo_contracts::artifacts::MailboxIdInput>(input, PROC)?.mailbox_id;
        let inner = self.lock();
        let bot = Self::require_owned_bot(&inner, actor, mailbox_id.as_str())?;
        let mut labels: Vec<MailLabel> = inner
            .labels
            .iter()
            .filter(|l| l.space_id == actor.space_id.as_str() && l.mailbox_id == bot.bot_id)
            .map(|l| l.to_dto())
            .collect();
        labels.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(to_value(&labels))
    }

    fn mail_labels_create(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        const PROC: &str = "mail/labels/create";
        let parsed: CreateMailLabelInput = parse(input, PROC)?;
        let mut inner = self.lock();
        let bot = Self::require_owned_bot(&inner, actor, parsed.mailbox_id.as_str())?;
        let name = parsed.name.trim().to_owned();
        if name.is_empty() || char_len(&name) > 60 {
            return Err(bad_request(
                "Label name must be between 1 and 60 characters",
            ));
        }
        let color: Option<String> = match &parsed.color {
            None => None,
            Some(None) => None,
            Some(Some(raw)) => {
                let trimmed = raw.trim();
                if char_len(trimmed) > 32 {
                    return Err(bad_input(PROC, "color too long"));
                }
                if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed.to_owned())
                }
            }
        };
        if inner.labels.iter().any(|l| {
            l.space_id == actor.space_id.as_str() && l.mailbox_id == bot.bot_id && l.name == name
        }) {
            return Err(conflict("A label with that name already exists"));
        }
        inner.next_label += 1;
        let record = MailLabelRecord {
            id: format!("label_seed_{}", inner.next_label),
            space_id: actor.space_id.as_str().to_owned(),
            mailbox_id: bot.bot_id.clone(),
            name,
            color,
            created_at: now_iso(),
        };
        let dto = record.to_dto();
        inner.labels.push(record);
        Ok(to_value(&dto))
    }

    fn mail_labels_delete(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        const PROC: &str = "mail/labels/delete";
        let parsed: DeleteMailLabelInput = parse(input, PROC)?;
        let mut inner = self.lock();
        let bot = Self::require_owned_bot(&inner, actor, parsed.mailbox_id.as_str())?;
        let before = inner.labels.len();
        inner.labels.retain(|l| {
            !(l.id == parsed.label_id.as_str()
                && l.space_id == actor.space_id.as_str()
                && l.mailbox_id == bot.bot_id)
        });
        if inner.labels.len() == before {
            return Err(not_found("Label not found"));
        }
        for message in inner.messages.iter_mut() {
            message
                .label_ids
                .retain(|label| label != parsed.label_id.as_str());
        }
        Ok(ok_true())
    }

    fn mail_labels_set_on_thread(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        const PROC: &str = "mail/labels/setOnThread";
        let parsed: SetMailThreadLabelsInput = parse(input, PROC)?;
        if parsed.label_ids.len() > 50 {
            return Err(bad_input(PROC, "labelIds exceeds 50"));
        }
        let mut inner = self.lock();
        let bot = Self::require_owned_bot(&inner, actor, parsed.mailbox_id.as_str())?;
        let mut unique: Vec<String> = Vec::new();
        for label in &parsed.label_ids {
            if !unique.contains(&label.as_str().to_owned()) {
                unique.push(label.as_str().to_owned());
            }
        }
        let mut valid: Vec<MailLabel> = Vec::new();
        for label_id in &unique {
            match inner.labels.iter().find(|l| {
                &l.id == label_id
                    && l.space_id == actor.space_id.as_str()
                    && l.mailbox_id == bot.bot_id
            }) {
                Some(record) => valid.push(record.to_dto()),
                None => {
                    return Err(bad_request(
                        "One or more labels do not belong to this mailbox",
                    ));
                }
            }
        }
        let mut touched = false;
        for message in inner.messages.iter_mut().filter(|m| {
            m.space_id == actor.space_id.as_str()
                && m.mailbox_id == bot.bot_id
                && m.thread_id == parsed.thread_id.as_str()
        }) {
            message.label_ids = unique.clone();
            touched = true;
        }
        if !touched {
            return Err(not_found("Thread not found"));
        }
        valid.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(to_value(&valid))
    }

    fn tickets_list(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        const PROC: &str = "tickets/list";
        let parsed: ListTicketsInput = parse(input, PROC)?;
        let mut inner = self.lock();
        let space_id = actor.space_id.as_str();
        let board = Self::resolve_board(
            &mut inner,
            space_id,
            parsed.board_id.as_ref().map(|id| id.as_str()),
        )?;
        let q = parsed.q.as_deref().map(str::trim).filter(|s| !s.is_empty());
        let scope = parsed.scope;
        let mut rows: Vec<TicketRecord> = inner
            .tickets
            .iter()
            .filter(|t| t.space_id == space_id && t.board_id == board.id)
            .filter(|t| {
                let archived_match = match scope {
                    Some(rakazo_contracts::artifacts::TicketListScope::Archived) => {
                        t.archived_at.is_some()
                    }
                    _ => t.archived_at.is_none(),
                };
                if !archived_match {
                    return false;
                }
                if matches!(
                    scope,
                    Some(rakazo_contracts::artifacts::TicketListScope::Open)
                ) && is_ticket_completed_status(t.status)
                {
                    return false;
                }
                if let Some(status) = parsed.status
                    && t.status != status
                {
                    return false;
                }
                if let Some(assignee) = &parsed.assignee_bot_id
                    && t.assignee_bot_id.as_deref() != Some(assignee.as_str())
                {
                    return false;
                }
                if let Some(query) = q {
                    let needle = query.to_lowercase();
                    let in_title = t.title.to_lowercase().contains(&needle);
                    let in_desc = t
                        .description
                        .as_deref()
                        .is_some_and(|d| d.to_lowercase().contains(&needle));
                    if !in_title && !in_desc {
                        return false;
                    }
                }
                true
            })
            .cloned()
            .collect();
        rows.sort_by(|a, b| {
            b.updated_at
                .cmp(&a.updated_at)
                .then_with(|| b.id.cmp(&a.id))
        });
        let tickets: Vec<Ticket> = rows
            .iter()
            .map(|t| t.to_dto(&board.ticket_prefix))
            .collect();
        Ok(json!({ "tickets": to_value(&tickets) }))
    }

    fn tickets_get(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        const PROC: &str = "tickets/get";
        let parsed: GetTicketInput = parse(input, PROC)?;
        if parsed.id.is_some() == parsed.ref_.is_some() {
            return Err(bad_request("Provide exactly one of id or ref"));
        }
        let mut inner = self.lock();
        let space_id = actor.space_id.as_str();
        let board = Self::ensure_board(&mut inner, space_id);
        let found: Option<TicketRecord> = if let Some(id) = &parsed.id {
            inner
                .tickets
                .iter()
                .find(|t| t.id == id.as_str() && t.space_id == space_id && t.board_id == board.id)
                .cloned()
        } else if let Some(reference) = &parsed.ref_ {
            match parse_ticket_ref(reference, Some(&board.ticket_prefix)) {
                None => return Err(bad_request("Invalid ticket reference.")),
                Some((_, number)) => inner
                    .tickets
                    .iter()
                    .find(|t| {
                        t.number == number && t.space_id == space_id && t.board_id == board.id
                    })
                    .cloned(),
            }
        } else {
            None
        };
        match found {
            Some(ticket) => Ok(to_value(&ticket.to_dto(&board.ticket_prefix))),
            None => Err(isolation_not_found()),
        }
    }

    fn tickets_create(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        const PROC: &str = "tickets/create";
        let parsed: CreateTicketInput = parse(input, PROC)?;
        if !trimmed_len_ok(&parsed.title, 1, 200) {
            return Err(bad_input(PROC, "title must be 1..200 characters"));
        }
        if parsed
            .description
            .as_deref()
            .is_some_and(|d| char_len(d) > 20_000)
        {
            return Err(bad_input(PROC, "description too long"));
        }
        let mut inner = self.lock();
        let space_id = actor.space_id.as_str();
        let board = Self::resolve_board(
            &mut inner,
            space_id,
            parsed.board_id.as_ref().map(|id| id.as_str()),
        )?;
        if !Self::own_bot(&inner, actor, parsed.assignee_bot_id.as_str()) {
            return Err(bad_request("Unknown bot."));
        }
        let board_mut = inner.boards.get_mut(space_id).expect("board ensured above");
        let number = board_mut.next_number;
        board_mut.next_number += 1;
        board_mut.updated_at = now_iso();
        inner.next_ticket += 1;
        let now = now_iso();
        let ticket = TicketRecord {
            id: format!("ticket_seed_{}", inner.next_ticket),
            board_id: board.id.clone(),
            space_id: space_id.to_owned(),
            number,
            title: parsed.title.trim().to_owned(),
            description: parsed.description.clone(),
            status: TicketStatus::Todo,
            priority: parsed.priority,
            assignee_bot_id: Some(parsed.assignee_bot_id.as_str().to_owned()),
            created_by_bot_id: None,
            created_by_user_id: Some(actor.user_id.as_str().to_owned()),
            created_at: now.clone(),
            updated_at: now,
            completed_at: None,
            archived_at: None,
        };
        // TS createTicket: wakeAssignee = assignee != creating bot
        // (here the creator is the user), gated by ticket-wake checks.
        Self::enqueue_wake(&mut inner, &ticket, &board.ticket_prefix);
        let dto = ticket.to_dto(&board.ticket_prefix);
        inner.tickets.push(ticket);
        Ok(to_value(&dto))
    }

    /// Shared `updateTicket` core for `tickets/update` and
    /// `tickets/move` (the move route is update with only a status).
    fn apply_ticket_update(
        &self,
        actor: &Actor,
        parsed: &UpdateTicketInput,
    ) -> Result<Ticket, RpcError> {
        const PROC: &str = "tickets/update";
        if let Some(title) = &parsed.title
            && !trimmed_len_ok(title, 1, 200)
        {
            return Err(bad_input(PROC, "title must be 1..200 characters"));
        }
        if let Some(Some(desc)) = &parsed.description
            && char_len(desc) > 20_000
        {
            return Err(bad_input(PROC, "description too long"));
        }
        let mut inner = self.lock();
        if let Some(assignee) = &parsed.assignee_bot_id
            && !Self::own_bot(&inner, actor, assignee.as_str())
        {
            return Err(bad_request("Unknown bot."));
        }
        let space_id = actor.space_id.as_str();
        let board = Self::ensure_board(&mut inner, space_id);
        let index = inner.tickets.iter().position(|t| {
            t.id == parsed.id.as_str() && t.space_id == space_id && t.board_id == board.id
        });
        let Some(index) = index else {
            return Err(bad_request("Ticket not found."));
        };
        let now = now_iso();
        let (reassigned, restored, dto) = {
            let prev_assignee = inner.tickets[index].assignee_bot_id.clone();
            let prev_archived_at = inner.tickets[index].archived_at.clone();
            let prev_completed_at = inner.tickets[index].completed_at.clone();
            let was_archived = prev_archived_at.is_some();
            let ticket = &mut inner.tickets[index];
            if let Some(title) = &parsed.title {
                ticket.title = title.trim().to_owned();
            }
            if let Some(description) = &parsed.description {
                ticket.description = description.clone();
            }
            if let Some(priority) = &parsed.priority {
                ticket.priority = priority.unwrap_or(TicketPriority::Normal);
            }
            if let Some(assignee) = &parsed.assignee_bot_id {
                ticket.assignee_bot_id = Some(assignee.as_str().to_owned());
            }
            if let Some(archived) = parsed.archived {
                ticket.archived_at = if archived {
                    if was_archived {
                        prev_archived_at.clone()
                    } else {
                        Some(now.clone())
                    }
                } else {
                    None
                };
            }
            if let Some(status) = parsed.status {
                ticket.status = status;
                ticket.completed_at = if is_ticket_completed_status(status) {
                    match &prev_completed_at {
                        Some(existing) => Some(existing.clone()),
                        None => Some(now.clone()),
                    }
                } else {
                    None
                };
            }
            ticket.updated_at = now.clone();
            let reassigned = ticket.assignee_bot_id != prev_assignee;
            let restored = was_archived && ticket.archived_at.is_none();
            let dto = ticket.to_dto(&board.ticket_prefix);
            (reassigned, restored, dto)
        };
        // TS wake rule: unarchived after the write, reassigned or
        // restored, and (for a restore) the assignee is the actor's
        // own bot; enqueue_wake applies the completed/archived gates.
        let ticket_after = inner.tickets[index].clone();
        let wake = ticket_after.archived_at.is_none()
            && (reassigned || restored)
            && (reassigned
                || ticket_after
                    .assignee_bot_id
                    .as_deref()
                    .is_some_and(|bot| Self::own_bot(&inner, actor, bot)));
        if wake {
            Self::enqueue_wake(&mut inner, &ticket_after, &board.ticket_prefix);
        }
        Ok(dto)
    }

    fn tickets_update(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        let parsed: UpdateTicketInput = parse(input, "tickets/update")?;
        Ok(to_value(&self.apply_ticket_update(actor, &parsed)?))
    }

    fn tickets_move(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        let parsed: rakazo_contracts::artifacts::MoveTicketInput = parse(input, "tickets/move")?;
        let update = UpdateTicketInput {
            id: parsed.id,
            title: None,
            description: None,
            priority: None,
            status: Some(parsed.status),
            archived: None,
            assignee_bot_id: None,
        };
        Ok(to_value(&self.apply_ticket_update(actor, &update)?))
    }

    fn comment_dto(inner: &Inner, space_id: &str, record: &TicketCommentRecord) -> TicketComment {
        // TS toTicketCommentDto: authorName = bot name ?? user name.
        let author_name = record
            .author_bot_id
            .as_deref()
            .and_then(|bot_id| {
                inner
                    .bots
                    .iter()
                    .find(|b| b.bot_id == bot_id)
                    .map(|b| b.name.clone())
            })
            .or_else(|| {
                record.author_user_id.as_deref().and_then(|user_id| {
                    inner
                        .user_names
                        .get(&(space_id.to_owned(), user_id.to_owned()))
                        .cloned()
                })
            });
        TicketComment {
            id: id_of(&record.id),
            ticket_id: id_of(&record.ticket_id),
            body: record.body.clone(),
            author_bot_id: record.author_bot_id.as_deref().map(id_of),
            author_user_id: record.author_user_id.as_deref().map(id_of),
            author_name,
            created_at: record.created_at.clone(),
            updated_at: record.updated_at.clone(),
        }
    }

    fn tickets_comment(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        const PROC: &str = "tickets/comment";
        let parsed: rakazo_contracts::artifacts::CommentTicketInput = parse(input, PROC)?;
        if !trimmed_len_ok(&parsed.body, 1, 10_000) {
            return Err(bad_input(PROC, "body must be 1..10000 characters"));
        }
        let mut inner = self.lock();
        let space_id = actor.space_id.as_str();
        let board = Self::ensure_board(&mut inner, space_id);
        let ticket_id = inner
            .tickets
            .iter()
            .find(|t| {
                t.id == parsed.ticket_id.as_str()
                    && t.space_id == space_id
                    && t.board_id == board.id
            })
            .map(|t| t.id.clone());
        let Some(ticket_id) = ticket_id else {
            return Err(bad_request("Ticket not found."));
        };
        inner.next_comment += 1;
        let now = now_iso();
        let record = TicketCommentRecord {
            id: format!("ticket_comment_seed_{}", inner.next_comment),
            ticket_id: ticket_id.clone(),
            body: parsed.body.trim().to_owned(),
            author_bot_id: None,
            author_user_id: Some(actor.user_id.as_str().to_owned()),
            created_at: now.clone(),
            updated_at: now.clone(),
        };
        let dto = Self::comment_dto(&inner, space_id, &record);
        inner.comments.push(record);
        if let Some(ticket) = inner.tickets.iter_mut().find(|t| t.id == ticket_id) {
            ticket.updated_at = now;
        }
        Ok(to_value(&dto))
    }

    fn tickets_comments(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        const PROC: &str = "tickets/comments";
        // Inline `z.object({ ticketId: Id })` in artifacts-rpc.ts.
        let parsed: TicketCommentsInput = parse(input, PROC)?;
        let mut inner = self.lock();
        let space_id = actor.space_id.as_str();
        let board = Self::ensure_board(&mut inner, space_id);
        let exists = inner.tickets.iter().any(|t| {
            t.id == parsed.ticket_id.as_str() && t.space_id == space_id && t.board_id == board.id
        });
        if !exists {
            return Err(isolation_not_found());
        }
        let mut rows: Vec<TicketCommentRecord> = inner
            .comments
            .iter()
            .filter(|c| c.ticket_id == parsed.ticket_id.as_str())
            .cloned()
            .collect();
        rows.sort_by(|a, b| {
            a.created_at
                .cmp(&b.created_at)
                .then_with(|| a.id.cmp(&b.id))
        });
        let comments: Vec<TicketComment> = rows
            .iter()
            .map(|r| Self::comment_dto(&inner, space_id, r))
            .collect();
        Ok(to_value(&comments))
    }

    fn notifications_decline_call(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        const PROC: &str = "notifications/declineIncomingCall";
        let parsed: DeclineIncomingCallInput = parse(input, PROC)?;
        if !is_uuid(&parsed.call_id) {
            return Err(bad_input(PROC, "callId must be a uuid"));
        }
        let mut inner = self.lock();
        let user_id = actor.user_id.as_str();
        let Some(call) = inner
            .incoming_calls
            .iter_mut()
            .find(|c| c.call_id == parsed.call_id && c.user_id == user_id)
        else {
            return Err(not_found("Resource not found"));
        };
        if call.status != "ringing" {
            return Err(conflict("Incoming call already settled"));
        }
        call.status = "declined";
        Ok(ok_true())
    }

    fn notifications_register_call_push(
        &self,
        actor: &Actor,
        session_id: Option<&str>,
        input: &Value,
    ) -> Result<Value, RpcError> {
        const PROC: &str = "notifications/registerCallPush";
        require_session(session_id)?;
        let parsed: RegisterCallPushInput = parse(input, PROC)?;
        if !is_uuid(&parsed.device_id) {
            return Err(bad_input(PROC, "deviceId must be a uuid"));
        }
        if let Some(token) = &parsed.expo_token
            && !no_whitespace_len(token, 8, 512)
        {
            return Err(bad_input(PROC, "expoToken is invalid"));
        }
        if let Some(token) = &parsed.voip_token
            && !is_hex_token(token, 64, 200)
        {
            return Err(bad_input(PROC, "voipToken is invalid"));
        }
        let has_token = parsed.expo_token.is_some()
            || (parsed.platform == CallPushPlatform::Ios && parsed.voip_token.is_some());
        if !has_token {
            return Err(bad_input(PROC, "expoToken or iOS voipToken is required"));
        }
        let mut inner = self.lock();
        inner.call_devices.insert(
            (actor.user_id.as_str().to_owned(), parsed.device_id.clone()),
            CallDeviceRecord {
                platform: parsed.platform,
                expo_token: parsed.expo_token.clone(),
                voip_token: parsed.voip_token.clone(),
                session_id: session_id.expect("session checked").to_owned(),
            },
        );
        Ok(ok_true())
    }

    fn notifications_register_push(
        &self,
        actor: &Actor,
        session_id: Option<&str>,
        input: &Value,
    ) -> Result<Value, RpcError> {
        const PROC: &str = "notifications/registerPush";
        require_session(session_id)?;
        let parsed: RegisterPushInput = parse(input, PROC)?;
        if !no_whitespace_len(&parsed.token, 8, 512) {
            return Err(bad_input(PROC, "token is invalid"));
        }
        if let Some(presentation) = &parsed.presentation
            && presentation != "android_sender"
        {
            return Err(bad_input(PROC, "presentation is invalid"));
        }
        let mut inner = self.lock();
        let tokens = inner
            .push_tokens
            .entry(actor.user_id.as_str().to_owned())
            .or_default();
        tokens.retain(|record| record.session_id != session_id.expect("session checked"));
        tokens.push(PushRecord {
            token: parsed.token.clone(),
            presentation: parsed.presentation.clone(),
            session_id: session_id.expect("session checked").to_owned(),
        });
        Ok(ok_true())
    }

    fn notifications_unregister_push(
        &self,
        actor: &Actor,
        session_id: Option<&str>,
    ) -> Result<Value, RpcError> {
        let mut inner = self.lock();
        let user_id = actor.user_id.as_str().to_owned();
        match session_id.filter(|s| !s.is_empty()) {
            Some(session) => {
                if let Some(tokens) = inner.push_tokens.get_mut(&user_id) {
                    tokens.retain(|record| record.session_id != session);
                }
                let session_owned = session.to_owned();
                inner
                    .work_followed_sessions
                    .retain(|(user, sess)| !(user == &user_id && sess == &session_owned));
            }
            None => {
                inner.push_tokens.remove(&user_id);
                inner
                    .work_followed_sessions
                    .retain(|(user, _)| user != &user_id);
            }
        }
        Ok(ok_true())
    }

    fn notifications_follow_work_activity(
        &self,
        actor: &Actor,
        session_id: Option<&str>,
        input: &Value,
    ) -> Result<Value, RpcError> {
        const PROC: &str = "notifications/followWorkActivity";
        require_session(session_id)?;
        let parsed: FollowWorkActivityInput = parse(input, PROC)?;
        // Offline work activities are supported (in-memory registry),
        // so the no-token support check answers following=true.
        match &parsed.token {
            None => Ok(to_value(&FollowWorkActivityOutput { following: true })),
            Some(token) => {
                if !is_hex_token(token, 64, 512) {
                    return Err(bad_input(PROC, "token is invalid"));
                }
                let mut inner = self.lock();
                inner.work_followed_sessions.insert((
                    actor.user_id.as_str().to_owned(),
                    session_id.expect("session checked").to_owned(),
                ));
                Ok(to_value(&FollowWorkActivityOutput { following: true }))
            }
        }
    }

    fn notifications_register_work_starts(
        &self,
        actor: &Actor,
        session_id: Option<&str>,
        input: &Value,
    ) -> Result<Value, RpcError> {
        const PROC: &str = "notifications/registerWorkActivityStarts";
        require_session(session_id)?;
        let parsed: RegisterWorkActivityStartsInput = parse(input, PROC)?;
        if !is_hex_token(&parsed.token, 64, 512) {
            return Err(bad_input(PROC, "token is invalid"));
        }
        let mut inner = self.lock();
        inner
            .work_starts
            .insert(actor.user_id.as_str().to_owned(), parsed.token.clone());
        Ok(ok_true())
    }

    /// Seeded `notifications/subscribe` snapshot frames (see module
    /// doc for the live-stream seam).
    pub fn subscribe_frames(&self, actor: &Actor) -> Vec<NotificationSubscribeEvent> {
        let _ = actor;
        vec![
            NotificationSubscribeEvent {
                type_: NotificationSubscribeKind::Roster,
                alert: None,
            },
            NotificationSubscribeEvent {
                type_: NotificationSubscribeKind::Organizations,
                alert: None,
            },
            NotificationSubscribeEvent {
                type_: NotificationSubscribeKind::Heartbeat,
                alert: None,
            },
        ]
    }

    /// Seeded `notifications/subscribeCalls` snapshot frames: the
    /// user's ringing calls, then heartbeat.
    pub fn subscribe_calls_frames(&self, actor: &Actor) -> Vec<SubscribeCallsEvent> {
        let inner = self.lock();
        let calls: Vec<IncomingBotCall> = inner
            .incoming_calls
            .iter()
            .filter(|c| c.user_id == actor.user_id.as_str() && c.status == "ringing")
            .map(|c| IncomingBotCall {
                id: c.call_id.clone(),
                space_id: c.space_id.clone(),
                name: c.bot_name.clone(),
                color: c.bot_color.clone(),
                avatar_set: None,
                incoming_call: BotIncomingCall {
                    call_id: c.call_id.clone(),
                    reason: c.reason.clone(),
                    opening: c.opening.clone(),
                    expires_at: c.expires_at.clone(),
                },
                thread_id: Some(c.thread_id.clone()),
            })
            .collect();
        vec![
            SubscribeCallsEvent {
                type_: SubscribeCallsKind::IncomingCalls,
                payload: Some(SubscribeCallsPayload { calls }),
            },
            SubscribeCallsEvent {
                type_: SubscribeCallsKind::Heartbeat,
                payload: None,
            },
        ]
    }
}

/// Axum state for the mail2 router.
#[derive(Clone)]
pub struct Mail2State {
    pub store: Arc<Mail2Store>,
}

/// Router with a freshly seeded store (unguarded legacy mount; see
/// the module doc for the fixture-actor fallback).
pub fn router() -> Router {
    router_with_store(Arc::new(Mail2Store::new_seeded()))
}

/// Router over a caller-supplied store.
pub fn router_with_store(store: Arc<Mail2Store>) -> Router {
    build_router(store, None)
}

/// Postgres-backed `mail.*` router without the auth
/// guard layer (MSG-18).
pub fn router_pg(pool: sqlx::PgPool) -> Router {
    crate::mail_pg::router_with_guard(pool.clone(), None)
        .merge(crate::rpc_push_pg::router_pg(pool.clone()))
        .merge(crate::rpc_work_activity_pg::router_pg(pool))
}

/// Postgres-backed `mail.*` router with the guard.
pub fn router_with_guard_pg(pool: sqlx::PgPool, guard: SignedInGuard) -> Router {
    crate::mail_pg::router_with_guard(pool.clone(), Some(guard.clone()))
        .merge(crate::rpc_push_pg::router_with_guard(
            pool.clone(),
            Some(guard.clone()),
        ))
        .merge(crate::rpc_work_activity_pg::router_with_guard(
            pool,
            Some(guard),
        ))
}

/// Router with the `signedIn` guard layered over these procedures.
pub fn router_with_guard(store: Arc<Mail2Store>, guard: SignedInGuard) -> Router {
    build_router(store, Some(guard))
}

fn build_router(store: Arc<Mail2Store>, guard: Option<SignedInGuard>) -> Router {
    let mut router = Router::new();
    for procedure in [
        "mailboxes",
        "threads",
        "thread",
        "setThreadState",
        "send",
        "declineIncomingCall",
        "registerCallPush",
        "registerPush",
        "unregisterPush",
        "followWorkActivity",
        "registerWorkActivityStarts",
        "list",
        "get",
        "create",
        "update",
        "move",
        "comment",
        "comments",
    ] {
        let (path, domain_proc): (String, (&str, String)) = if matches!(
            procedure,
            "mailboxes" | "threads" | "thread" | "setThreadState" | "send"
        ) {
            (
                format!("/rpc/mail/{procedure}"),
                ("mail", procedure.to_owned()),
            )
        } else if matches!(
            procedure,
            "declineIncomingCall"
                | "registerCallPush"
                | "registerPush"
                | "unregisterPush"
                | "followWorkActivity"
                | "registerWorkActivityStarts"
        ) {
            (
                format!("/rpc/notifications/{procedure}"),
                ("notifications", procedure.to_owned()),
            )
        } else {
            (
                format!("/rpc/tickets/{procedure}"),
                ("tickets", procedure.to_owned()),
            )
        };
        router = router.route(&path, procedure_route(domain_proc.0, domain_proc.1));
    }
    for procedure in ["list", "create", "delete", "setOnThread"] {
        let path = format!("/rpc/mail/labels/{procedure}");
        router = router.route(
            &path,
            procedure_route("mail", format!("labels/{procedure}")),
        );
    }
    let router = router
        .route(
            "/rpc/notifications/subscribe",
            post(notifications_subscribe).get(notifications_subscribe),
        )
        .route(
            "/rpc/notifications/subscribeCalls",
            post(notifications_subscribe_calls).get(notifications_subscribe_calls),
        )
        .with_state(Mail2State { store });
    match guard {
        Some(guard) => router.layer(middleware::from_fn_with_state(guard, signed_in_guard)),
        None => router,
    }
}

/// One static procedure route. Static segments win over the generic
/// `/rpc/{domain}/{procedure}` route in rpc.rs (matchit priority).
fn procedure_route(domain: &'static str, procedure: String) -> MethodRouter<Mail2State> {
    post(
        move |State(state): State<Mail2State>,
              actor: Option<Extension<ActorContext>>,
              body: Bytes| async move {
            let (actor, session_id) = resolve_actor(&actor);
            handle_envelope(
                &state.store,
                &actor,
                session_id.as_deref(),
                domain,
                &procedure,
                body,
            )
        },
    )
}

fn resolve_actor(actor: &Option<Extension<ActorContext>>) -> (Actor, Option<String>) {
    match actor {
        Some(Extension(ctx)) => (ctx.actor.clone(), ctx.session_id.clone()),
        None => (fixture_actor(), Some(FIXTURE_SESSION.to_owned())),
    }
}

fn handle_envelope(
    store: &Arc<Mail2Store>,
    actor: &Actor,
    session_id: Option<&str>,
    domain: &str,
    procedure: &str,
    body: Bytes,
) -> Response {
    let input: Value = if body.is_empty() {
        Value::Null
    } else {
        match serde_json::from_slice::<Value>(&body) {
            Ok(value) => value.get("json").cloned().unwrap_or(value),
            Err(err) => {
                return error_response(RpcError::bad_request(format!(
                    "Request body is not valid JSON: {err}"
                )));
            }
        }
    };
    match store.dispatch(actor, session_id, domain, procedure, &input) {
        Ok(output) => Json(json!({ "json": output })).into_response(),
        Err(err) => error_response(err),
    }
}

fn error_response(err: RpcError) -> Response {
    let status = StatusCode::from_u16(err.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (
        status,
        Json(json!({
            "code": err.code,
            "message": err.message,
            "status": err.status,
        })),
    )
        .into_response()
}

/// oRPC event-iterator SSE frame: `data: {"json": <event>}`.
fn sse_frame<T: serde::Serialize>(event: &T) -> Event {
    let wrapped = json!({ "json": to_value(event) });
    Event::default().data(wrapped.to_string())
}

async fn notifications_subscribe(
    State(state): State<Mail2State>,
    actor: Option<Extension<ActorContext>>,
) -> Response {
    let (actor, _) = resolve_actor(&actor);
    let frames = state.store.subscribe_frames(&actor);
    let events: Vec<Result<Event, std::convert::Infallible>> =
        frames.iter().map(|f| Ok(sse_frame(f))).collect();
    Sse::new(stream::iter(events)).into_response()
}

async fn notifications_subscribe_calls(
    State(state): State<Mail2State>,
    actor: Option<Extension<ActorContext>>,
) -> Response {
    let (actor, _) = resolve_actor(&actor);
    let frames = state.store.subscribe_calls_frames(&actor);
    let events: Vec<Result<Event, std::convert::Infallible>> =
        frames.iter().map(|f| Ok(sse_frame(f))).collect();
    Sse::new(stream::iter(events)).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    fn actor(user: &str, space: &str) -> Actor {
        Actor {
            user_id: id_of(user),
            space_id: id_of(space),
            email: format!("{user}@example.com"),
            is_deployment_owner: false,
        }
    }

    fn fixture() -> Actor {
        actor(FIXTURE_USER, FIXTURE_SPACE)
    }

    fn call(
        store: &Mail2Store,
        who: &Actor,
        session: Option<&str>,
        path: &str,
        input: Value,
    ) -> Value {
        let (domain, procedure) = path.split_once('/').expect("domain/procedure");
        store
            .dispatch(who, session, domain, procedure, &input)
            .expect("procedure succeeds")
    }

    fn call_err(
        store: &Mail2Store,
        who: &Actor,
        session: Option<&str>,
        path: &str,
        input: Value,
    ) -> RpcError {
        let (domain, procedure) = path.split_once('/').expect("domain/procedure");
        store
            .dispatch(who, session, domain, procedure, &input)
            .expect_err("procedure fails")
    }

    fn threads_of(out: &Value) -> &Vec<Value> {
        out["threads"].as_array().expect("threads array")
    }

    fn ticket_ids(out: &Value) -> Vec<String> {
        out["tickets"]
            .as_array()
            .expect("tickets array")
            .iter()
            .map(|t| t["id"].as_str().expect("ticket id").to_owned())
            .collect()
    }

    #[test]
    fn mailboxes_seeded_unread_and_owner_scope() {
        let store = Mail2Store::new_seeded();
        let boxes = call(&store, &fixture(), None, "mail/mailboxes", Value::Null);
        let boxes = boxes.as_array().expect("mailbox array");
        assert_eq!(boxes.len(), 1, "helper belongs to another user: {boxes:?}");
        assert_eq!(boxes[0]["id"], "bot_fixture_chief");
        assert_eq!(boxes[0]["address"], "chief@inbound.example.com");
        assert_eq!(boxes[0]["provider"], "bot");
        assert_eq!(boxes[0]["unreadCount"], 2);
    }

    #[test]
    fn mail_threads_folders_paging_and_search() {
        let store = Mail2Store::new_seeded();
        let who = fixture();
        let inbox = call(
            &store,
            &who,
            None,
            "mail/threads",
            json!({"mailboxId": "bot_fixture_chief", "folder": "inbox"}),
        );
        let ids: Vec<&str> = threads_of(&inbox)
            .iter()
            .map(|t| t["id"].as_str().expect("thread id"))
            .collect();
        assert_eq!(ids, ["thread_mail_fixture_2", "thread_mail_fixture_1"]);

        // Paging cap: limit=1 keeps only the most recent thread.
        let page = call(
            &store,
            &who,
            None,
            "mail/threads",
            json!({"mailboxId": "bot_fixture_chief", "limit": 1}),
        );
        assert_eq!(threads_of(&page).len(), 1);
        assert_eq!(threads_of(&page)[0]["id"], "thread_mail_fixture_2");

        let sent = call(
            &store,
            &who,
            None,
            "mail/threads",
            json!({"folder": "sent"}),
        );
        assert_eq!(threads_of(&sent).len(), 1);
        let first = &threads_of(&sent)[0];
        assert_eq!(first["messageCount"], 3);
        assert_eq!(first["hasSent"], true);
        assert_eq!(first["snippet"], "Thanks both — Friday it is.");
        assert_eq!(first["subject"], "Launch plan");

        let unread = call(
            &store,
            &who,
            None,
            "mail/threads",
            json!({"folder": "unread"}),
        );
        assert_eq!(threads_of(&unread).len(), 2);

        let archived = call(
            &store,
            &who,
            None,
            "mail/threads",
            json!({"folder": "archived"}),
        );
        assert_eq!(threads_of(&archived).len(), 1);
        assert_eq!(threads_of(&archived)[0]["id"], "thread_mail_fixture_3");
        assert_eq!(threads_of(&archived)[0]["archived"], true);

        let search = call(
            &store,
            &who,
            None,
            "mail/threads",
            json!({"search": "INVOICE"}),
        );
        assert_eq!(threads_of(&search).len(), 1);
        assert_eq!(threads_of(&search)[0]["id"], "thread_mail_fixture_2");
        assert_eq!(threads_of(&search)[0]["labelIds"][0], "label_fixture_work");

        let by_label = call(
            &store,
            &who,
            None,
            "mail/threads",
            json!({"labelId": "label_fixture_work", "folder": "sent"}),
        );
        assert_eq!(threads_of(&by_label).len(), 1);

        let err = call_err(
            &store,
            &who,
            None,
            "mail/threads",
            json!({"mailboxId": "bot_fixture_helper"}),
        );
        assert_eq!(err.code, "NOT_FOUND");
        assert_eq!(err.message, "Mailbox not found");
    }

    #[test]
    fn mail_thread_detail_shape() {
        let store = Mail2Store::new_seeded();
        let detail = call(
            &store,
            &fixture(),
            None,
            "mail/thread",
            json!({"mailboxId": "bot_fixture_chief", "threadId": "thread_mail_fixture_1"}),
        );
        assert_eq!(detail["subject"], "Launch plan");
        let messages = detail["messages"].as_array().expect("messages");
        assert_eq!(messages.len(), 3);
        assert_eq!(messages[0]["id"], "msg_fixture_1");
        assert_eq!(messages[0]["readAt"], Value::Null);
        assert_eq!(messages[2]["sent"], true);
        assert_eq!(messages[2]["fromAddress"], "chief@inbound.example.com");

        let labelled = call(
            &store,
            &fixture(),
            None,
            "mail/thread",
            json!({"mailboxId": "bot_fixture_chief", "threadId": "thread_mail_fixture_2"}),
        );
        assert_eq!(labelled["labels"][0]["name"], "Work");

        let err = call_err(
            &store,
            &fixture(),
            None,
            "mail/thread",
            json!({"mailboxId": "bot_fixture_chief", "threadId": "nope"}),
        );
        assert_eq!(err.code, "NOT_FOUND");
        assert_eq!(err.message, "Thread not found");
    }

    #[test]
    fn mail_set_thread_state_caps_and_counts() {
        let store = Mail2Store::new_seeded();
        let who = fixture();
        // Through msg_fixture_1 only: msg_2 is already read, msg_3 is
        // sent with readAt set — exactly 1 matches read=true.
        let out = call(
            &store,
            &who,
            None,
            "mail/setThreadState",
            json!({"mailboxId": "bot_fixture_chief", "threadId": "thread_mail_fixture_1", "throughMessageId": "msg_fixture_1", "read": true}),
        );
        assert_eq!(out["updated"], 1);
        let boxes = call(&store, &who, None, "mail/mailboxes", Value::Null);
        assert_eq!(boxes[0]["unreadCount"], 1);

        // read=false counts inbound messages only (sent excluded).
        let out = call(
            &store,
            &who,
            None,
            "mail/setThreadState",
            json!({"mailboxId": "bot_fixture_chief", "threadId": "thread_mail_fixture_1", "read": false}),
        );
        assert_eq!(out["updated"], 2);

        // Archive counts every message in scope; updated = max().
        let out = call(
            &store,
            &who,
            None,
            "mail/setThreadState",
            json!({"mailboxId": "bot_fixture_chief", "threadId": "thread_mail_fixture_2", "archived": true}),
        );
        assert_eq!(out["updated"], 1);
        let archived = call(
            &store,
            &who,
            None,
            "mail/threads",
            json!({"folder": "archived"}),
        );
        assert_eq!(threads_of(&archived).len(), 2);

        let err = call_err(
            &store,
            &who,
            None,
            "mail/setThreadState",
            json!({"mailboxId": "bot_fixture_chief", "threadId": "thread_mail_fixture_1"}),
        );
        assert_eq!(err.code, "BAD_REQUEST");

        let err = call_err(
            &store,
            &who,
            None,
            "mail/setThreadState",
            json!({"mailboxId": "bot_fixture_chief", "threadId": "thread_mail_fixture_1", "throughMessageId": "msg_fixture_4", "read": true}),
        );
        assert_eq!(err.code, "NOT_FOUND");
        assert_eq!(err.message, "Message not found in thread");
    }

    #[test]
    fn mail_send_threading_and_validation() {
        let store = Mail2Store::new_seeded();
        let who = fixture();
        let sent = call(
            &store,
            &who,
            None,
            "mail/send",
            json!({"mailboxId": "bot_fixture_chief", "to": ["Alice@Example.COM"], "subject": "Hello", "text": "Body text"}),
        );
        assert_eq!(sent["to"][0], "Alice@example.com");
        assert_eq!(sent["from"], "chief@inbound.example.com");
        assert_eq!(sent["threadId"], sent["id"]);
        assert!(
            sent["messageId"]
                .as_str()
                .expect("messageId")
                .starts_with('<')
        );

        // Reply inherits thread, derives Re: subject, extends references.
        let reply = call(
            &store,
            &who,
            None,
            "mail/send",
            json!({"mailboxId": "bot_fixture_chief", "to": ["alice@example.com"], "text": "Reply body", "inReplyToMessageId": "msg_fixture_1"}),
        );
        assert_eq!(reply["threadId"], "thread_mail_fixture_1");
        let detail = call(
            &store,
            &who,
            None,
            "mail/thread",
            json!({"mailboxId": "bot_fixture_chief", "threadId": "thread_mail_fixture_1"}),
        );
        let messages = detail["messages"].as_array().expect("messages");
        let last = messages.last().expect("reply stored");
        assert_eq!(last["subject"], "Re: Launch plan");
        assert_eq!(last["references"][0], "<msg1@inbound.example.com>");

        let err = call_err(
            &store,
            &who,
            None,
            "mail/send",
            json!({"mailboxId": "bot_fixture_chief", "to": ["alice@example.com"], "text": "No subject"}),
        );
        assert_eq!(err.code, "BAD_REQUEST");
        assert_eq!(err.message, "Give the email a subject.");

        let err = call_err(
            &store,
            &who,
            None,
            "mail/send",
            json!({"mailboxId": "bot_fixture_chief", "to": ["alice@example.com"], "text": "x", "subject": "s", "inReplyToMessageId": "msg_nope"}),
        );
        assert_eq!(err.code, "NOT_FOUND");

        let many: Vec<Value> = (0..11).map(|_| json!("a@example.com")).collect();
        let err = call_err(
            &store,
            &who,
            None,
            "mail/send",
            json!({"mailboxId": "bot_fixture_chief", "to": many, "text": "x", "subject": "s"}),
        );
        assert_eq!(err.code, "BAD_REQUEST");

        let err = call_err(
            &store,
            &who,
            None,
            "mail/send",
            json!({"mailboxId": "bot_fixture_chief", "to": ["not-an-email"], "text": "x", "subject": "s"}),
        );
        assert_eq!(err.code, "BAD_REQUEST");
    }

    #[test]
    fn mail_labels_crud_and_conflicts() {
        let store = Mail2Store::new_seeded();
        let who = fixture();
        let dup = call_err(
            &store,
            &who,
            None,
            "mail/labels/create",
            json!({"mailboxId": "bot_fixture_chief", "name": "Work"}),
        );
        assert_eq!(dup.code, "CONFLICT");

        let created = call(
            &store,
            &who,
            None,
            "mail/labels/create",
            json!({"mailboxId": "bot_fixture_chief", "name": "Travel", "color": "#00aa00"}),
        );
        let travel_id = created["id"].as_str().expect("label id").to_owned();
        assert_eq!(created["color"], "#00aa00");

        let list = call(
            &store,
            &who,
            None,
            "mail/labels/list",
            json!({"mailboxId": "bot_fixture_chief"}),
        );
        let names: Vec<&str> = list
            .as_array()
            .expect("labels")
            .iter()
            .map(|l| l["name"].as_str().expect("label name"))
            .collect();
        assert_eq!(names, ["Travel", "Work"]);

        let applied = call(
            &store,
            &who,
            None,
            "mail/labels/setOnThread",
            json!({"mailboxId": "bot_fixture_chief", "threadId": "thread_mail_fixture_1", "labelIds": [travel_id]}),
        );
        assert_eq!(applied.as_array().expect("labels")[0]["name"], "Travel");
        let detail = call(
            &store,
            &who,
            None,
            "mail/thread",
            json!({"mailboxId": "bot_fixture_chief", "threadId": "thread_mail_fixture_1"}),
        );
        assert_eq!(detail["labels"][0]["name"], "Travel");

        let err = call_err(
            &store,
            &who,
            None,
            "mail/labels/setOnThread",
            json!({"mailboxId": "bot_fixture_chief", "threadId": "thread_mail_fixture_1", "labelIds": ["label_nope"]}),
        );
        assert_eq!(err.code, "BAD_REQUEST");

        let err = call_err(
            &store,
            &who,
            None,
            "mail/labels/setOnThread",
            json!({"mailboxId": "bot_fixture_chief", "threadId": "thread_nope", "labelIds": []}),
        );
        assert_eq!(err.code, "NOT_FOUND");

        let deleted = call(
            &store,
            &who,
            None,
            "mail/labels/delete",
            json!({"mailboxId": "bot_fixture_chief", "labelId": travel_id}),
        );
        assert_eq!(deleted["ok"], true);
        let err = call_err(
            &store,
            &who,
            None,
            "mail/labels/delete",
            json!({"mailboxId": "bot_fixture_chief", "labelId": travel_id}),
        );
        assert_eq!(err.code, "NOT_FOUND");
    }

    #[test]
    fn tickets_list_scopes_and_filters() {
        let store = Mail2Store::new_seeded();
        let who = fixture();
        let board = call(&store, &who, None, "tickets/list", json!({}));
        assert_eq!(
            ticket_ids(&board),
            ["ticket_fixture_2", "ticket_fixture_1"],
            "board scope: unarchived, newest update first"
        );
        assert_eq!(board["tickets"][0]["ref"], "RK-2");

        let open = call(&store, &who, None, "tickets/list", json!({"scope": "open"}));
        assert_eq!(ticket_ids(&open), ["ticket_fixture_1"]);

        let archived = call(
            &store,
            &who,
            None,
            "tickets/list",
            json!({"scope": "archived"}),
        );
        assert_eq!(ticket_ids(&archived), ["ticket_fixture_3"]);

        let done = call(
            &store,
            &who,
            None,
            "tickets/list",
            json!({"status": "done"}),
        );
        assert_eq!(ticket_ids(&done), ["ticket_fixture_2"]);

        let search = call(&store, &who, None, "tickets/list", json!({"q": "LOGIN"}));
        assert_eq!(ticket_ids(&search), ["ticket_fixture_1"]);

        let err = call_err(
            &store,
            &who,
            None,
            "tickets/list",
            json!({"boardId": "board_nope"}),
        );
        assert_eq!(err.code, "BAD_REQUEST");
        assert_eq!(err.message, "Unknown board.");
    }

    #[test]
    fn tickets_get_by_id_and_ref() {
        let store = Mail2Store::new_seeded();
        let who = fixture();
        let by_ref = call(&store, &who, None, "tickets/get", json!({"ref": "rk-1"}));
        assert_eq!(by_ref["id"], "ticket_fixture_1");
        let by_id = call(
            &store,
            &who,
            None,
            "tickets/get",
            json!({"id": "ticket_fixture_1"}),
        );
        assert_eq!(by_id["ref"], "RK-1");

        let err = call_err(&store, &who, None, "tickets/get", json!({"ref": "XX-1"}));
        assert_eq!(err.code, "BAD_REQUEST");
        assert_eq!(err.message, "Invalid ticket reference.");

        let err = call_err(
            &store,
            &who,
            None,
            "tickets/get",
            json!({"id": "ticket_fixture_1", "ref": "RK-1"}),
        );
        assert_eq!(err.code, "BAD_REQUEST");

        let err = call_err(
            &store,
            &who,
            None,
            "tickets/get",
            json!({"id": "ticket_nope"}),
        );
        assert_eq!(err.code, "NOT_FOUND");
    }

    #[test]
    fn tickets_create_assign_wakes_assignee() {
        let store = Mail2Store::new_seeded();
        let who = fixture();
        let created = call(
            &store,
            &who,
            None,
            "tickets/create",
            json!({"title": "New thing", "assigneeBotId": "bot_fixture_chief"}),
        );
        assert_eq!(created["number"], 4);
        assert_eq!(created["ref"], "RK-4");
        assert_eq!(created["status"], "todo");
        assert_eq!(created["priority"], "normal");
        let wakes = store.pending_wakes();
        assert_eq!(wakes.len(), 1);
        assert_eq!(wakes[0].trigger, "tickets");
        assert_eq!(wakes[0].task_status, "queued");
        assert_eq!(wakes[0].run_status, "queued");
        assert_eq!(wakes[0].ticket_ref, "RK-4");
        assert!(wakes[0].prompt.contains("RK-4"));

        // Another user's bot is not assignable by this actor.
        let err = call_err(
            &store,
            &who,
            None,
            "tickets/create",
            json!({"title": "Nope", "assigneeBotId": "bot_fixture_helper"}),
        );
        assert_eq!(err.code, "BAD_REQUEST");
        assert_eq!(err.message, "Unknown bot.");
        assert_eq!(store.pending_wakes().len(), 1, "no wake on failed create");
    }

    #[test]
    fn tickets_status_transitions_completion_stamp() {
        let store = Mail2Store::new_seeded();
        let who = fixture();
        let doing = call(
            &store,
            &who,
            None,
            "tickets/move",
            json!({"id": "ticket_fixture_1", "status": "doing"}),
        );
        assert_eq!(doing["status"], "doing");
        assert_eq!(doing["completedAt"], Value::Null);
        assert_eq!(
            store.pending_wakes().len(),
            0,
            "a status move alone does not wake"
        );

        let done = call(
            &store,
            &who,
            None,
            "tickets/update",
            json!({"id": "ticket_fixture_1", "status": "done"}),
        );
        let stamp = done["completedAt"]
            .as_str()
            .expect("completedAt")
            .to_owned();
        assert!(!stamp.is_empty());

        // Reopening clears the stamp; completing again re-stamps.
        let reopened = call(
            &store,
            &who,
            None,
            "tickets/update",
            json!({"id": "ticket_fixture_1", "status": "review"}),
        );
        assert_eq!(reopened["completedAt"], Value::Null);
        let redone = call(
            &store,
            &who,
            None,
            "tickets/update",
            json!({"id": "ticket_fixture_1", "status": "closed"}),
        );
        assert!(redone["completedAt"].as_str().expect("completedAt") >= stamp.as_str());

        // Priority explicit null resets to normal (adapter rule).
        let updated = call(
            &store,
            &who,
            None,
            "tickets/update",
            json!({"id": "ticket_fixture_1", "priority": null, "status": "todo"}),
        );
        assert_eq!(updated["priority"], "normal");
        assert_eq!(updated["completedAt"], Value::Null);

        let err = call_err(
            &store,
            &who,
            None,
            "tickets/update",
            json!({"id": "ticket_nope", "status": "doing"}),
        );
        assert_eq!(err.code, "BAD_REQUEST");
        assert_eq!(err.message, "Ticket not found.");
    }

    #[test]
    fn tickets_reassign_and_restore_wake_completed_does_not() {
        let store = Mail2Store::new_seeded();
        let who = fixture();
        store.seed_bot_mailbox(
            FIXTURE_SPACE,
            FIXTURE_USER,
            "bot_fixture_second",
            "Second",
            Some("second"),
        );
        // Reassign an open ticket: wakes the new assignee.
        let moved = call(
            &store,
            &who,
            None,
            "tickets/update",
            json!({"id": "ticket_fixture_1", "assigneeBotId": "bot_fixture_second"}),
        );
        assert_eq!(moved["assigneeBotId"], "bot_fixture_second");
        assert_eq!(store.pending_wakes().len(), 1);
        assert_eq!(
            store.pending_wakes()[0].assignee_bot_id,
            "bot_fixture_second"
        );

        // Reassigning a completed ticket does not wake (wake gate).
        let _ = call(
            &store,
            &who,
            None,
            "tickets/update",
            json!({"id": "ticket_fixture_2", "assigneeBotId": "bot_fixture_second"}),
        );
        assert_eq!(store.pending_wakes().len(), 1);

        // Archive then restore: restore wakes the current assignee.
        let _ = call(
            &store,
            &who,
            None,
            "tickets/update",
            json!({"id": "ticket_fixture_1", "archived": true}),
        );
        assert_eq!(store.pending_wakes().len(), 1, "archiving does not wake");
        let restored = call(
            &store,
            &who,
            None,
            "tickets/update",
            json!({"id": "ticket_fixture_1", "archived": false}),
        );
        assert_eq!(restored["archivedAt"], Value::Null);
        assert_eq!(store.pending_wakes().len(), 2);
    }

    #[test]
    fn tickets_comments_flow() {
        let store = Mail2Store::new_seeded();
        let who = fixture();
        let comment = call(
            &store,
            &who,
            None,
            "tickets/comment",
            json!({"ticketId": "ticket_fixture_1", "body": "  On it  "}),
        );
        assert_eq!(comment["body"], "On it");
        assert_eq!(comment["authorUserId"], FIXTURE_USER);
        assert_eq!(comment["authorName"], "Fixture User");

        let list = call(
            &store,
            &who,
            None,
            "tickets/comments",
            json!({"ticketId": "ticket_fixture_1"}),
        );
        let bodies: Vec<&str> = list
            .as_array()
            .expect("comments")
            .iter()
            .map(|c| c["body"].as_str().expect("body"))
            .collect();
        assert_eq!(bodies, ["Looking into this.", "On it"]);

        let err = call_err(
            &store,
            &who,
            None,
            "tickets/comment",
            json!({"ticketId": "ticket_nope", "body": "hi"}),
        );
        assert_eq!(err.code, "BAD_REQUEST");

        let err = call_err(
            &store,
            &who,
            None,
            "tickets/comments",
            json!({"ticketId": "ticket_nope"}),
        );
        assert_eq!(err.code, "NOT_FOUND");
    }

    #[test]
    fn notifications_push_registration_and_sessions() {
        let store = Mail2Store::new_seeded();
        let who = fixture();
        // Push registration requires a session (TS UNAUTHORIZED).
        let err = call_err(
            &store,
            &who,
            None,
            "notifications/registerPush",
            json!({"token": "ExponentPushToken[abc]"}),
        );
        assert_eq!(err.code, "UNAUTHORIZED");
        assert_eq!(err.status, 401);

        let ok = call(
            &store,
            &who,
            Some(FIXTURE_SESSION),
            "notifications/registerPush",
            json!({"token": "ExponentPushToken[abc]"}),
        );
        assert_eq!(ok["ok"], true);

        let err = call_err(
            &store,
            &who,
            Some(FIXTURE_SESSION),
            "notifications/registerPush",
            json!({"token": "has space in it"}),
        );
        assert_eq!(err.code, "BAD_REQUEST");

        // iOS VoIP-only registration passes the token refine.
        let voip = "a".repeat(64);
        let ok = call(
            &store,
            &who,
            Some(FIXTURE_SESSION),
            "notifications/registerCallPush",
            json!({"deviceId": "00000000-0000-4000-8000-0000000000aa", "platform": "ios", "voipToken": voip}),
        );
        assert_eq!(ok["ok"], true);

        // Android with neither token fails the refine.
        let err = call_err(
            &store,
            &who,
            Some(FIXTURE_SESSION),
            "notifications/registerCallPush",
            json!({"deviceId": "00000000-0000-4000-8000-0000000000bb", "platform": "android"}),
        );
        assert_eq!(err.code, "BAD_REQUEST");

        // Unregister without a session clears the user's tokens.
        let ok = call(
            &store,
            &who,
            None,
            "notifications/unregisterPush",
            Value::Null,
        );
        assert_eq!(ok["ok"], true);
    }

    #[test]
    fn notifications_work_activity_and_caps() {
        let store = Mail2Store::new_seeded();
        let who = fixture();
        // No token: support check only.
        let check = call(
            &store,
            &who,
            Some(FIXTURE_SESSION),
            "notifications/followWorkActivity",
            json!({}),
        );
        assert_eq!(check["following"], true);

        let err = call_err(
            &store,
            &who,
            Some(FIXTURE_SESSION),
            "notifications/followWorkActivity",
            json!({"token": "too-short"}),
        );
        assert_eq!(err.code, "BAD_REQUEST");

        let token = "0123456789abcdef".repeat(4);
        let followed = call(
            &store,
            &who,
            Some(FIXTURE_SESSION),
            "notifications/followWorkActivity",
            json!({"token": token}),
        );
        assert_eq!(followed["following"], true);

        let err = call_err(
            &store,
            &who,
            None,
            "notifications/registerWorkActivityStarts",
            json!({"token": token}),
        );
        assert_eq!(err.code, "UNAUTHORIZED");

        let ok = call(
            &store,
            &who,
            Some(FIXTURE_SESSION),
            "notifications/registerWorkActivityStarts",
            json!({"token": token}),
        );
        assert_eq!(ok["ok"], true);
    }

    #[test]
    fn notifications_decline_call_lifecycle() {
        let store = Mail2Store::new_seeded();
        let who = fixture();
        let frames = store.subscribe_calls_frames(&who);
        let calls = frames[0].payload.as_ref().expect("payload").calls.clone();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].id, SEEDED_CALL_ID);
        assert_eq!(calls[0].incoming_call.call_id, SEEDED_CALL_ID);

        let declined = call(
            &store,
            &who,
            None,
            "notifications/declineIncomingCall",
            json!({"callId": SEEDED_CALL_ID}),
        );
        assert_eq!(declined["ok"], true);

        // Settled calls leave the ringing snapshot.
        let frames = store.subscribe_calls_frames(&who);
        assert!(
            frames[0]
                .payload
                .as_ref()
                .expect("payload")
                .calls
                .is_empty()
        );

        let err = call_err(
            &store,
            &who,
            None,
            "notifications/declineIncomingCall",
            json!({"callId": SEEDED_CALL_ID}),
        );
        assert_eq!(err.code, "CONFLICT");

        let err = call_err(
            &store,
            &who,
            None,
            "notifications/declineIncomingCall",
            json!({"callId": "00000000-0000-4000-8000-000000000099"}),
        );
        assert_eq!(err.code, "NOT_FOUND");

        let err = call_err(
            &store,
            &who,
            None,
            "notifications/declineIncomingCall",
            json!({"callId": "not-a-uuid"}),
        );
        assert_eq!(err.code, "BAD_REQUEST");

        let subscribe = store.subscribe_frames(&who);
        let kinds: Vec<&str> = subscribe
            .iter()
            .map(|f| match f.type_ {
                NotificationSubscribeKind::Roster => "roster",
                NotificationSubscribeKind::Organizations => "organizations",
                NotificationSubscribeKind::Heartbeat => "heartbeat",
                _ => "other",
            })
            .collect();
        assert_eq!(kinds, ["roster", "organizations", "heartbeat"]);
    }

    #[tokio::test]
    async fn http_envelope_and_sse_snapshot() {
        let store = Arc::new(Mail2Store::new_seeded());
        let router = router_with_store(store);
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/rpc/mail/mailboxes")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"json":null}"#))
                    .expect("request"),
            )
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        let parsed: Value = serde_json::from_slice(&bytes).expect("json body");
        assert_eq!(parsed["json"][0]["id"], "bot_fixture_chief");

        let response = router
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/rpc/notifications/subscribeCalls")
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        let text = String::from_utf8(bytes.to_vec()).expect("utf8");
        assert!(
            text.contains("data: {\"json\":{") && text.contains(r#""type":"incoming.calls""#),
            "oRPC event frame expected, got: {text}"
        );
        assert!(
            text.contains(SEEDED_CALL_ID),
            "seeded call in payload: {text}"
        );
        assert!(text.contains(r#""type":"heartbeat""#), "heartbeat: {text}");
    }
}
