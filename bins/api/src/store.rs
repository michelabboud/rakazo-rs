//! Shared in-memory store for the bots/threads/spaces RPC procedures
//! (`rpc_bts`), ported from the TS repo semantics:
//! - `apps/api/src/routes/{bots,threads,spaces}.ts` handlers over
//!   `packages/db` bot repository and thread reads.
//! - `packages/db/src/threads/thread-reads.ts` + `read-advance.ts`:
//!   per-user read state, `markRead` capped at the client's displayed seq.
//! - `apps/api/src/routes/shared.ts`: `THREAD_MESSAGE_PAGE_SIZE = 100`.
//!
//! Everything is keyed by space first: an actor only ever sees rows in
//! `actor.space_id` (the TS tenant wall). Postgres-backed repositories
//! replace this store behind the same method shapes later; tests stay
//! offline against this store. Wire types are `rakazo-contracts` structs
//! end to end — this module never hand-builds JSON.
//!
//! Deliberate simplifications vs TS (documented, owned by the integrator):
//! - No group/external-conversation rows beyond the minimal group record
//!   needed for thread targets, space DTOs and bot-removal cleanup.
//! - Avatar-set resolution against the owner's default set (bot-details /
//!   create) is skipped: created bots carry `avatarSet: null`.

mod conversations;

use conversations::ChatTarget;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Mutex,
};

use chrono::Utc;
use rakazo_contracts::{
    bots::{
        Bot, BotSection, ComputerMode, CreateBotInput, InstructionVersion, ReorderBotsInput,
        UpdateBotInput, validate_distinct_ids, validate_reserved_bot_id,
        validate_update_model_pair,
    },
    bots_avatar::{BotAvatarSet, validate_bot_avatar_value},
    bots_email::{BOT_EMAIL_NAME_TAKEN, BotEmailAddress, BotEmailAddresses, parse_bot_email_name},
    bots_rpc::{RemoveBotInput, RemoveBotOutput, RemovePreviewEntry, RestoreInstructionsInput},
    bots_template::{
        BotTemplate, BotTemplateContent, BotTemplateShare, BotTemplateShareStatus,
        BotTemplateSharing, ReviewBotTemplateShareInput,
    },
    computers::BrowserEgressSettings,
    ids::{Actor, ConversationMode, Id},
    spaces::{
        CreateSpaceInput, GROUP_MEMBER_MAX, GROUP_MEMBER_MIN, GROUP_NAME_MAX_LENGTH, Group,
        GroupMember, Space, SpaceBot, SpaceGroup, SpaceIdInput, SpaceNavigation,
        SpaceNavigationCurrent,
    },
    threads::{
        MessageAuthor, ThreadMessage, ThreadSendOutput, send_has_content, thread_target_problem,
    },
    threads_message_blocks::{MessageBlock, MessageRole},
    threads_rpc::{MarkReadInput, MarkReadOutput, MarkUnreadInput, ThreadMessagesInput},
};

/// TS failure classes this store surfaces, mapped to typed RPC errors by
/// the handlers (`IsolationError` -> NOT_FOUND per `rpc-errors.ts:77-80`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoreError {
    NotFound,
    Conflict(String),
    BadRequest(String),
    /// Send refused because the bot's chat for this person moved
    /// (`CHAT_MOVED`, contracts `threads::CHAT_MOVED_ERROR_CODE`).
    ChatMoved,
    /// The caller sees the bot, but this change is not theirs to make.
    Forbidden(&'static str),
}

pub(crate) const BOT_MODE_FORBIDDEN: &str =
    "Only this bot's creator or a Space owner can change who sees its chats.";
pub(crate) const BOT_SETTINGS_FORBIDDEN: &str =
    "Only this bot's creator or a Space owner can change this bot's settings.";
pub(crate) const SPACE_OWNER_REQUIRED: &str = "Only the space owner can do that";
pub(crate) const BROWSER_ROUTING_FORBIDDEN: &str = "Only the bot owner can set browser routing.";
pub(crate) const WEBHOOK_CREATE_FORBIDDEN: &str = "Only the bot's creator can set its webhook key.";
pub(crate) const SHARE_ONLY_CREATOR: &str = "Only the person who made this bot can share it.";
pub(crate) const TEMPLATE_CHANGED: &str = "This bot changed since you opened this. Send it again.";

pub type StoreResult<T> = Result<T, StoreError>;

fn not_found<T>() -> StoreResult<T> {
    Err(StoreError::NotFound)
}

/// Current UTC instant in the fixtures' wire format.
pub fn now_iso() -> String {
    Utc::now().format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()
}

fn id_of(value: &str) -> Id {
    Id::new(value.to_owned()).unwrap_or_else(|_| Id::new("unknown").expect("non-empty"))
}

fn avatar_str(set: Option<BotAvatarSet>) -> Option<String> {
    set.and_then(|s| serde_json::to_value(s).ok())
        .and_then(|v| v.as_str().map(str::to_owned))
}

/// One member's read state for a chat (TS `thread_reads` row).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReadState {
    pub unread: bool,
    pub last_read_seq: i64,
}

/// Pure `markRead` decision (TS `resolveMarkReadAdvance`, read-advance.ts):
/// the client's `displayedSeq` caps the advance at
/// `min(displayedSeq, latestSeq)` so a cached transcript cannot acknowledge
/// unseen messages; the unread flag clears only when the cap itself reaches
/// the latest seq. A missing row is a caught-up noop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReadAdvance {
    pub noop: bool,
    pub seq: i64,
    pub clear_unread: bool,
    pub caught_up: bool,
    pub unread_after_seq: Option<i64>,
}

pub fn resolve_mark_read_advance(
    latest_seq: i64,
    read: Option<&ReadState>,
    displayed_seq: Option<i64>,
) -> ReadAdvance {
    let Some(read) = read else {
        return ReadAdvance {
            noop: true,
            seq: 0,
            clear_unread: false,
            caught_up: true,
            unread_after_seq: None,
        };
    };
    let cap = match displayed_seq {
        Some(displayed) if displayed >= 0 => displayed.min(latest_seq),
        _ => latest_seq,
    };
    let seq = read.last_read_seq.max(cap);
    let already_current = !read.unread && read.last_read_seq >= latest_seq;
    if already_current {
        return ReadAdvance {
            noop: true,
            seq: read.last_read_seq,
            clear_unread: false,
            caught_up: true,
            unread_after_seq: None,
        };
    }
    let caught_up = cap >= latest_seq;
    let unread_after_seq = if read.unread && read.last_read_seq < latest_seq {
        Some(read.last_read_seq)
    } else {
        None
    };
    let noop = seq == read.last_read_seq && !caught_up;
    ReadAdvance {
        noop,
        seq,
        clear_unread: caught_up,
        caught_up,
        unread_after_seq,
    }
}

struct SpaceRecord {
    id: String,
    name: String,
    is_default: bool,
    members: Vec<String>,
}

struct BotRecord {
    bot: Bot,
    position: i64,
    /// Saved browser-routing setting (TS `bots.browserEgress` column).
    browser_egress: Option<BrowserEgressSettings>,
    /// Webhook key plaintext (in-memory only; Postgres swap seals it).
    /// Never serialized on `Bot`; only webhook handlers read it.
    webhook_secret: Option<String>,
    /// Claimed email local-part for this bot (mirrors `email_names`).
    email_name: Option<String>,
}

/// One `bot_template_shares` row (TS `bot-template-shares.ts`).
struct TemplateShareRecord {
    id: String,
    bot_id: String,
    user_id: String,
    template_id: String,
    version: i64,
    status: BotTemplateShareStatus,
    reason: Option<String>,
    template: BotTemplateContent,
    created_at: String,
    reviewed_at: Option<String>,
}

/// One agent-import record keyed by (space, user, importKey) — the
/// idempotency seam behind `importCreate`/`importMany`/`createFromTemplate`.
struct ImportRecord {
    digest: String,
    bot_id: String,
}

fn template_share_dto(record: &TemplateShareRecord) -> BotTemplateShare {
    BotTemplateShare {
        id: record.id.clone(),
        status: record.status,
        reason: record.reason.clone(),
        template: record.template.clone(),
        created_at: record.created_at.clone(),
    }
}

/// Deterministic FNV-1a hex digest. Offline stand-in for TS's sha256
/// template fingerprint: clients only echo it back, so internal
/// consistency (sharing reads, share compares) is what matters.
pub fn fnv_hex(text: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in text.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")
}

/// TS `import_reused` refusal message marker (agent-import.ts). The
/// handler maps this exact store message to the per-item `data.reason`.
pub const IMPORT_REUSED_MESSAGE: &str = "This import key was already used for a different bot.";

struct GroupRecord {
    id: String,
    space_id: String,
    name: String,
    pinned: bool,
    section_id: Option<String>,
    archived_at: Option<String>,
    member_bot_ids: Vec<String>,
    thread_id: String,
    preview: String,
    unread: bool,
    created_at: String,
    updated_at: String,
}

struct ThreadRecord {
    messages: Vec<ThreadMessage>,
    /// `clientNonce` -> accepted send output (TS send idempotency replay).
    nonces: BTreeMap<String, ThreadSendOutput>,
}

/// One uploaded artifact row in the memory store (the PG `artifacts`
/// twin for sends; `seed_artifact` is the test/upload seam).
#[derive(Clone, Debug)]
pub struct MemoryArtifact {
    pub id: String,
    pub space_id: String,
    pub bot_id: Option<String>,
    pub group_id: Option<String>,
    pub member_user_id: Option<String>,
    pub name: String,
    pub mime_type: String,
    pub size: i64,
}

#[derive(Default)]
struct Inner {
    spaces: BTreeMap<String, SpaceRecord>,
    space_order: Vec<String>,
    bots: BTreeMap<String, BotRecord>,
    groups: BTreeMap<String, GroupRecord>,
    /// (spaceId, sectionId) -> section (`botSections` rows).
    sections: BTreeMap<(String, String), BotSection>,
    threads: BTreeMap<String, ThreadRecord>,
    member_threads: BTreeMap<(String, String), String>,
    pins: BTreeMap<String, Vec<String>>,
    /// (threadId, userId) -> read state.
    reads: BTreeMap<(String, String), ReadState>,
    /// Claimed email name -> bot id. Names are never reissued, even
    /// after the bot is deleted (TS `claimBotEmailName`), so rows stay.
    email_names: BTreeMap<String, String>,
    /// Template-share requests/listings, oldest first.
    template_shares: Vec<TemplateShareRecord>,
    /// (spaceId, userId, importKey) -> import record.
    imports: BTreeMap<(String, String, String), ImportRecord>,
    /// Device ids paired for browser routing (seed seam; TS reads
    /// `user_devices` rows).
    paired_devices: BTreeSet<String>,
    /// Inbound email domain (`RAKAZO_INBOUND_EMAIL_DOMAIN` seam).
    inbound_email_domain: Option<String>,
    /// Published webhook origin (`publishedInboundOrigin` seam).
    published_inbound_origin: Option<String>,
    /// Admin emails, lowercased (`RAKAZO_ADMIN_EMAILS` seam).
    admin_emails: BTreeSet<String>,
    /// Run records created by bot-targeted sends (review C2): the
    /// receipt's run id resolves here instead of being a bare minted
    /// string. Superseded queued runs are cancelled on the next send
    /// to the same thread/bot (TS cancelSupersededQueuedRuns).
    runs: BTreeMap<String, MemoryRun>,
    artifacts: BTreeMap<String, MemoryArtifact>,
    /// Search tokens per message id (H1): computed on append when a
    /// content keyring is configured, empty in plaintext mode like TS.
    search_tokens: BTreeMap<String, Vec<i32>>,
    /// Optional content keyring (env `ENCRYPTION_KEY`); memory-mode space
    /// keys are minted in-process and not persisted.
    content_ring: Option<std::sync::Arc<rakazo_auth::content_rows::ContentKeyRing>>,
    counter: u64,
}

/// One send-created run record in the in-memory store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryRun {
    pub run_id: String,
    pub bot_id: String,
    pub thread_id: String,
    pub prompt: String,
    pub status: String,
}

impl Inner {
    fn next_id(&mut self, prefix: &str) -> String {
        self.counter += 1;
        format!("{prefix}_mem_{}", self.counter)
    }

    fn bots_in_space(&self, space_id: &str, include_archived: bool) -> Vec<&BotRecord> {
        let mut rows: Vec<&BotRecord> = self
            .bots
            .values()
            .filter(|r| r.bot.space_id == space_id)
            .filter(|r| include_archived || r.bot.archived_at.is_none())
            .collect();
        // TS list order: pinned first, then position, then createdAt.
        rows.sort_by(|a, b| {
            b.bot
                .pinned
                .cmp(&a.bot.pinned)
                .then(a.position.cmp(&b.position))
                .then(a.bot.created_at.cmp(&b.bot.created_at))
                .then(a.bot.id.cmp(&b.bot.id))
        });
        rows
    }

    fn group_members(&self, group: &GroupRecord) -> Vec<GroupMember> {
        group
            .member_bot_ids
            .iter()
            .filter_map(|bot_id| self.bots.get(bot_id))
            .map(|r| GroupMember {
                bot_id: id_of(&r.bot.id),
                name: r.bot.name.clone(),
                color: r.bot.color.clone(),
                avatar_set: avatar_str(r.bot.avatar_set),
                status: Some(r.bot.status.clone()),
            })
            .collect()
    }

    fn space_group_dto(&self, group: &GroupRecord) -> SpaceGroup {
        SpaceGroup {
            id: id_of(&group.id),
            space_id: id_of(&group.space_id),
            name: group.name.clone(),
            pinned: group.pinned,
            section_id: group.section_id.as_deref().map(id_of),
            members: self.group_members(group),
            preview: group.preview.clone(),
            unread: group.unread,
            snoozed_until: None,
            updated_at: group.updated_at.clone(),
        }
    }

    fn full_group_dto(&self, group: &GroupRecord) -> Group {
        Group {
            id: id_of(&group.id),
            space_id: id_of(&group.space_id),
            name: group.name.clone(),
            pinned: group.pinned,
            section_id: group.section_id.as_deref().map(id_of),
            archived_at: group.archived_at.clone(),
            members: self.group_members(group),
            thread_id: id_of(&group.thread_id),
            preview: group.preview.clone(),
            unread: group.unread,
            snoozed_until: None,
            updated_at: group.updated_at.clone(),
            created_at: group.created_at.clone(),
        }
    }

    fn space_dto(&self, space: &SpaceRecord, user_id: &str) -> Space {
        let bots: Vec<SpaceBot> = self
            .bots_in_space(&space.id, false)
            .iter()
            .map(|r| space_bot_dto(&self.bot_view(r, user_id)))
            .collect();
        let groups: Vec<SpaceGroup> = self
            .groups
            .values()
            .filter(|g| g.space_id == space.id && g.archived_at.is_none())
            .map(|g| self.space_group_dto(g))
            .collect();
        let bot_sections: Vec<rakazo_contracts::spaces::BotSection> = self
            .sections
            .iter()
            .filter(|((space_id, _), _)| space_id == &space.id)
            .map(|(_, s)| rakazo_contracts::spaces::BotSection {
                id: id_of(&s.id),
                name: s.name.clone(),
                position: s.position,
                created_at: s.created_at.clone(),
                updated_at: s.updated_at.clone(),
            })
            .collect();
        Space {
            id: id_of(&space.id),
            name: space.name.clone(),
            is_default: space.is_default,
            has_content: !bots.is_empty() || !groups.is_empty(),
            can_rename: Some(true),
            can_delete: Some(true),
            shared: Some(space.members.len() > 1),
            has_guests: Some(false),
            bot_count: Some(bots.len() as i64),
            bots,
            groups,
            external_conversations: Vec::new(),
            bot_sections,
        }
    }
}

fn space_bot_dto(bot: &Bot) -> SpaceBot {
    SpaceBot {
        id: id_of(&bot.id),
        space_id: id_of(&bot.space_id),
        name: bot.name.clone(),
        title: bot.title.clone(),
        color: bot.color.clone(),
        avatar_set: avatar_str(bot.avatar_set),
        notify_on_finish: bot.notify_on_finish,
        pinned: bot.pinned,
        section_id: bot.section_id.as_deref().map(id_of),
        unread: bot.unread,
        snoozed_until: bot.snoozed_until.clone(),
        parent_bot_id: bot.parent_bot_id.as_deref().map(id_of),
        preview: bot.preview.clone(),
        status: bot.status.clone(),
        thread_status: bot.thread_status.clone(),
        run_error_id: bot.run_error_id.as_deref().map(id_of),
        updated_at: bot.updated_at.clone(),
        conversation_mode: bot.conversation_mode,
    }
}

/// Thread-message page size (TS `THREAD_MESSAGE_PAGE_SIZE`, shared.ts:223).
pub const THREAD_MESSAGE_PAGE_SIZE: usize = 100;

/// Shared in-memory store behind the bots/threads/spaces procedures.
/// Clone the `Arc<InMemoryStore>` into router state; all methods lock.
pub struct InMemoryStore {
    inner: Mutex<Inner>,
}

impl Default for InMemoryStore {
    fn default() -> Self {
        Self::new()
    }
}

impl InMemoryStore {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(Inner::default()),
        }
    }

    /// Attach a content keyring so appends derive search tokens (H1).
    /// Served wiring builds it from process env; absent means plaintext.
    pub fn with_content_ring(
        ring: std::sync::Arc<rakazo_auth::content_rows::ContentKeyRing>,
    ) -> Self {
        Self {
            inner: Mutex::new(Inner {
                content_ring: Some(ring),
                ..Default::default()
            }),
        }
    }

    /// History search over decoded message text in the actor's space
    /// (TS unindexed scan semantics: word-prefix match on
    /// `historySearchText`; indexed rows match the same words).
    pub fn search_thread_messages(
        &self,
        actor: &Actor,
        query: &str,
    ) -> Vec<rakazo_contracts::threads_search::SearchHit> {
        use rakazo_contracts::threads_search::{SearchHit, SearchHitKind};
        let terms = rakazo_auth::content_rows::search_terms(query);
        if terms.is_empty() {
            return Vec::new();
        }
        let inner = self.lock();
        if !inner.is_member(actor) {
            return Vec::new();
        }
        let mut hits: Vec<(String, i64, SearchHit)> = Vec::new();
        for (thread_id, thread) in &inner.threads {
            let Some(target) = inner.visible_thread_target(actor, thread_id) else {
                continue;
            };
            for message in &thread.messages {
                if message
                    .blocks
                    .iter()
                    .any(|block| matches!(block, MessageBlock::Delivery))
                {
                    continue;
                }
                let Ok(blocks) = serde_json::to_value(&message.blocks) else {
                    continue;
                };
                let text = rakazo_auth::content_rows::history_search_text(&blocks);
                if !rakazo_auth::content_rows::message_matches_search(&text, &terms) {
                    continue;
                }
                let (bot_id, bot_name, group_id, group_name, title) = match target {
                    ChatTarget::Bot(record) => (
                        Some(record.bot.id.clone()),
                        Some(record.bot.name.clone()),
                        None,
                        None,
                        record.bot.name.clone(),
                    ),
                    ChatTarget::Group(group) => (
                        None,
                        None,
                        Some(group.id.clone()),
                        Some(group.name.clone()),
                        group.name.clone(),
                    ),
                };
                hits.push((
                    message.created_at.clone(),
                    message.seq,
                    SearchHit {
                        kind: SearchHitKind::Message,
                        bot_id,
                        bot_name,
                        group_id,
                        group_name,
                        title,
                        snippet: rakazo_auth::content_rows::search_snippet(&text, &terms),
                        message_id: Some(message.id.clone()),
                        seq: Some(message.seq),
                        artifact_id: None,
                        routine_id: None,
                        url: None,
                    },
                ));
            }
        }
        hits.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.cmp(&a.1)));
        hits.into_iter().map(|(_, _, hit)| hit).collect()
    }

    /// Register one artifact row (upload seam for sends in memory mode;
    /// the served artifact-create path lands with the object store).
    pub fn seed_artifact(&self, artifact: MemoryArtifact) {
        self.lock().artifacts.insert(artifact.id.clone(), artifact);
    }

    /// Search tokens stored for one message (empty in plaintext mode).
    pub fn search_tokens_of(&self, message_id: &str) -> Vec<i32> {
        self.lock()
            .search_tokens
            .get(message_id)
            .cloned()
            .unwrap_or_default()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().expect("store lock poisoned")
    }

    /// Seed/upsert a space with its members (tests, scripted boot). The
    /// integrator's Postgres seed calls the equivalent SQL instead.
    pub fn seed_space(
        &self,
        space_id: &str,
        name: &str,
        member_user_ids: &[&str],
        is_default: bool,
    ) {
        let mut inner = self.lock();
        insert_space(
            &mut inner,
            SpaceRecord {
                id: space_id.to_owned(),
                name: name.to_owned(),
                is_default,
                members: member_user_ids.iter().map(|s| (*s).to_owned()).collect(),
            },
        );
    }

    /// Seed a bot section in a space (tests; `botSections.create` lands
    /// with its own router sibling).
    pub fn seed_section(&self, space_id: &str, section: BotSection) {
        self.lock()
            .sections
            .insert((space_id.to_owned(), section.id.clone()), section);
    }

    /// Seed a group (and its thread) in a space; returns the group DTO.
    /// Used by tests and by bot-removal cleanup coverage.
    pub fn seed_group(&self, space_id: &str, name: &str, member_bot_ids: &[&str]) -> Group {
        let mut inner = self.lock();
        ensure_space_record(&mut inner, space_id, space_id, &[]);
        let thread_id = inner.next_id("thread");
        let now = now_iso();
        let group = GroupRecord {
            id: inner.next_id("group"),
            space_id: space_id.to_owned(),
            name: name.to_owned(),
            pinned: false,
            section_id: None,
            archived_at: None,
            member_bot_ids: member_bot_ids.iter().map(|s| (*s).to_owned()).collect(),
            thread_id: thread_id.clone(),
            preview: String::new(),
            unread: false,
            created_at: now.clone(),
            updated_at: now,
        };
        let dto = inner.full_group_dto(&group);
        inner.threads.insert(
            group.thread_id.clone(),
            ThreadRecord {
                messages: Vec::new(),
                nonces: BTreeMap::new(),
            },
        );
        inner.groups.insert(group.id.clone(), group);
        dto
    }

    /// The actor's current space, auto-provisioned on first touch: the
    /// guard already proved membership, and the in-memory store has no
    /// bootstrap row for it. Placeholder name is the space id itself;
    /// `seed_space` overrides it. First space for a user is the default.
    fn ensure_actor_space(&self, actor: &Actor) -> SpaceRecord {
        let space_id = actor.space_id.as_str();
        let user_id = actor.user_id.as_str();
        let mut inner = self.lock();
        if let Some(space) = inner.spaces.get(space_id) {
            return clone_space(space);
        }
        let is_default = !inner
            .spaces
            .values()
            .any(|s| s.members.iter().any(|m| m == user_id));
        let record = SpaceRecord {
            id: space_id.to_owned(),
            name: space_id.to_owned(),
            is_default,
            members: vec![user_id.to_owned()],
        };
        insert_space(&mut inner, clone_space(&record));
        record
    }

    // -- spaces -----------------------------------------------------------

    /// `spaces.list` output (TS `spaceNavigationDto`): the actor's current
    /// space as `current`, every space they belong to in `spaces`.
    pub fn list_spaces(&self, actor: &Actor) -> SpaceNavigation {
        self.ensure_actor_space(actor);
        let user_id = actor.user_id.as_str();
        let inner = self.lock();
        let mine: Vec<&SpaceRecord> = inner
            .space_order
            .iter()
            .filter_map(|id| inner.spaces.get(id))
            .filter(|s| s.members.iter().any(|m| m == user_id))
            .collect();
        let spaces: Vec<Space> = mine
            .iter()
            .map(|s| inner.space_dto(s, actor.user_id.as_str()))
            .collect();
        let current_space = inner
            .spaces
            .get(actor.space_id.as_str())
            .expect("actor space ensured");
        let current_member = inner.is_member(actor);
        let current_bots: Vec<serde_json::Value> = inner
            .bots_in_space(current_space.id.as_str(), false)
            .iter()
            .filter(|_| current_member)
            .map(|r| {
                serde_json::to_value(space_bot_dto(&inner.bot_view(r, user_id)))
                    .expect("SpaceBot serializes")
            })
            .collect();
        let first_bot_due = current_bots.is_empty();
        SpaceNavigation {
            current: SpaceNavigationCurrent {
                id: id_of(&current_space.id),
                name: current_space.name.clone(),
                bots: current_bots,
                groups: inner
                    .groups
                    .values()
                    .filter(|g| {
                        current_member && g.space_id == current_space.id && inner.group_chat_open(g)
                    })
                    .map(|g| inner.full_group_dto(g))
                    .collect(),
                external_conversations: Vec::new(),
                bot_sections: inner
                    .space_dto(current_space, actor.user_id.as_str())
                    .bot_sections,
            },
            spaces,
            first_bot_due,
        }
    }

    /// `spaces.get` store lookup (no TS procedure by this name; same
    /// `Space` schema `spaces.create` returns). Membership is required.
    pub fn get_space(&self, actor: &Actor, input: &SpaceIdInput) -> StoreResult<Space> {
        if input.space_id == actor.space_id {
            self.ensure_actor_space(actor);
        }
        let inner = self.lock();
        let space = inner
            .spaces
            .get(input.space_id.as_str())
            .filter(|s| s.members.iter().any(|m| m == actor.user_id.as_str()))
            .ok_or(StoreError::NotFound)?;
        Ok(inner.space_dto(space, actor.user_id.as_str()))
    }

    /// `spaces.create` (TS `createSpaceForMember`): name is trimmed
    /// 1..=60 chars (`spaceName` in spaces-rpc.ts); the creator joins.
    pub fn create_space(&self, actor: &Actor, input: &CreateSpaceInput) -> StoreResult<Space> {
        let name = input.name.trim();
        let len = name.chars().count();
        if len == 0 || len > 60 {
            return Err(StoreError::BadRequest(
                "Space name must be 1 to 60 characters".into(),
            ));
        }
        self.ensure_actor_space(actor);
        let mut inner = self.lock();
        let record = SpaceRecord {
            id: inner.next_id("space"),
            name: name.to_owned(),
            is_default: false,
            members: vec![actor.user_id.as_str().to_owned()],
        };
        let dto = inner.space_dto(&record, actor.user_id.as_str());
        insert_space(&mut inner, record);
        Ok(dto)
    }

    // -- bots -------------------------------------------------------------

    /// `bots.list`: non-archived bots of the actor's space, TS order.
    pub fn list_bots(&self, actor: &Actor) -> Vec<Bot> {
        self.ensure_actor_space(actor);
        let mut inner = self.lock();
        if !inner.is_member(actor) {
            return Vec::new();
        }
        let ids: Vec<_> = inner
            .bots_in_space(actor.space_id.as_str(), false)
            .iter()
            .map(|record| record.bot.id.clone())
            .collect();
        ids.into_iter()
            .filter_map(|id| Self::bot_for_actor(&mut inner, actor, &id, false).ok())
            .collect()
    }

    /// Archived bots are hidden from the active bot view.
    pub fn get_bot(&self, actor: &Actor, bot_id: &str) -> StoreResult<Bot> {
        self.ensure_actor_space(actor);
        Self::bot_for_actor(&mut self.lock(), actor, bot_id, false)
    }

    pub fn get_bot_including_archived(&self, actor: &Actor, bot_id: &str) -> StoreResult<Bot> {
        Self::bot_for_actor(&mut self.lock(), actor, bot_id, true)
    }

    /// Membership read for the live session resolver (`None` when the
    /// space does not exist yet and will be auto-provisioned on first
    /// touch by `ensure_actor_space`; `Some(member?)` otherwise).
    pub fn space_membership(&self, space_id: &str, user_id: &str) -> Option<bool> {
        let inner = self.lock();
        let space = inner.spaces.get(space_id)?;
        Some(space.members.iter().any(|m| m == user_id))
    }


}

fn clone_space(s: &SpaceRecord) -> SpaceRecord {
    SpaceRecord {
        id: s.id.clone(),
        name: s.name.clone(),
        is_default: s.is_default,
        members: s.members.clone(),
    }
}

fn insert_space(inner: &mut Inner, record: SpaceRecord) {
    if !inner.spaces.contains_key(&record.id) {
        inner.space_order.push(record.id.clone());
    }
    inner.spaces.insert(record.id.clone(), record);
}

fn ensure_space_record(inner: &mut Inner, space_id: &str, name: &str, members: &[String]) {
    if !inner.spaces.contains_key(space_id) {
        insert_space(
            inner,
            SpaceRecord {
                id: space_id.to_owned(),
                name: name.to_owned(),
                is_default: inner.spaces.is_empty(),
                members: members.to_vec(),
            },
        );
    }
}

fn get_bot_record<'a>(
    inner: &'a Inner,
    space_id: &str,
    bot_id: &str,
    include_archived: bool,
) -> StoreResult<&'a BotRecord> {
    inner
        .bots
        .get(bot_id)
        .filter(|r| r.bot.space_id == space_id)
        .filter(|r| include_archived || r.bot.archived_at.is_none())
        .ok_or(StoreError::NotFound)
}

fn check_len(field: &str, value: &str, min: usize, max: usize) -> StoreResult<()> {
    let len = value.chars().count();
    if len < min || len > max {
        return Err(StoreError::BadRequest(format!(
            "{field} must be {min} to {max} characters"
        )));
    }
    Ok(())
}

impl InMemoryStore {
    /// `bots.create` (TS fires an intro run after; here the bot simply
    /// starts idle with an empty thread — documented simplification).
    /// `spawnKey` (or a reserved `id`) is idempotent within the space:
    /// a replay returns the bot it already created (bot-repository.ts).
    pub fn create_bot(&self, actor: &Actor, input: &CreateBotInput) -> StoreResult<Bot> {
        self.ensure_actor_space(actor);
        Self::create_bot_locked(&mut self.lock(), actor, input)
    }

    fn create_bot_locked(
        inner: &mut Inner,
        actor: &Actor,
        input: &CreateBotInput,
    ) -> StoreResult<Bot> {
        check_len("name", &input.name, 1, 80)?;
        check_len("description", &input.description, 0, 4000)?;
        check_len("instructions", &input.instructions, 0, 20000)?;
        if let Some(id) = &input.id {
            validate_reserved_bot_id(id)
                .map_err(|_| StoreError::BadRequest("id must be a reserved bot id".into()))?;
        }
        if let Some(color) = &input.color {
            validate_bot_avatar_value(color)
                .map_err(|_| StoreError::BadRequest("color is not a bot color".into()))?;
        }
        if let Some(key) = &input.spawn_key {
            check_len("spawnKey", key, 1, 120)?;
        }
        let space_id = actor.space_id.as_str().to_owned();
        let spawn_key = input.spawn_key.clone().or_else(|| input.id.clone());
        if !inner.is_member(actor) {
            return not_found();
        }
        if let Some(key) = &spawn_key
            && let Some(existing) = inner
                .bots
                .values()
                .find(|r| r.bot.space_id == space_id && r.bot.spawn_key.as_ref() == Some(key))
        {
            let id = existing.bot.id.clone();
            return Self::bot_for_actor(inner, actor, &id, true);
        }
        let bot_id = input.id.clone().unwrap_or_else(|| inner.next_id("bot"));
        if inner.bots.contains_key(&bot_id) {
            return Err(StoreError::Conflict("Bot id already exists".into()));
        }
        let thread_id = inner.next_id("thread");
        let now = now_iso();
        let position = inner
            .bots
            .values()
            .filter(|r| r.bot.space_id == space_id)
            .map(|r| r.position)
            .max()
            .map(|p| p + 1)
            .unwrap_or(0);
        let bot = Bot {
            meetings_enabled: None,
            id: bot_id.clone(),
            space_id: space_id.clone(),
            owner_id: Some(actor.user_id.as_str().to_owned()),
            name: input.name.clone(),
            title: String::new(),
            description: input.description.clone(),
            instructions: input.instructions.clone(),
            instruction_history: None,
            color: input.color.clone().unwrap_or_else(|| "#2563eb".into()),
            avatar_set: None,
            avatar_set_pinned: None,
            default_avatar_set: None,
            notify_on_finish: input.notify_on_finish,
            pinned: false,
            section_id: None,
            archived_at: None,
            unread: false,
            snoozed_until: None,
            parent_bot_id: None,
            memory_scope: None,
            thread_id: thread_id.clone(),
            preview: String::new(),
            status: "idle".into(),
            thread_status: None,
            run_error_id: None,
            computer_mode: input.computer_mode.unwrap_or(ComputerMode::Team),
            updated_at: now.clone(),
            created_at: now,
            voice_id: None,
            auto_speak: false,
            model_provider: None,
            model_id: None,
            model_credential_id: None,
            thinking_level: None,
            team_chat_ambient_enabled: false,
            team_chat_rules: String::new(),
            cross_space_communication: None,
            daily_check_ins: input.daily_check_ins,
            fleet_management: input.fleet_management.unwrap_or(true),
            reply_mode: Default::default(),
            conversation_mode: input.conversation_mode.unwrap_or_default(),
            can_change_conversation_mode: None,
            disabled_builtin_tools: Vec::new(),
            webhook_configured: false,
            spawn_key,
            incoming_call: None,
        };
        inner.threads.insert(
            thread_id.clone(),
            ThreadRecord {
                messages: Vec::new(),
                nonces: BTreeMap::new(),
            },
        );
        inner.bots.insert(
            bot_id,
            BotRecord {
                bot: bot.clone(),
                position,
                browser_egress: None,
                webhook_secret: None,
                email_name: None,
            },
        );
        Self::bot_for_actor(inner, actor, &bot.id, false)
    }

    /// `bots.update`: optimistic-lock conflicts (`expectedInstructions`,
    /// `expectedDisabledBuiltinTools` set, `expectedColor`) are 409s, the
    /// model pair rule comes from contracts validation. `Option<Option<T>>`
    /// fields: `Some(None)` clears, `Some(Some(v))` sets.
    pub fn update_bot(&self, actor: &Actor, input: &UpdateBotInput) -> StoreResult<Bot> {
        validate_update_model_pair(input).map_err(|_| {
            StoreError::BadRequest("model provider and id must be set together".into())
        })?;
        if let Some(name) = &input.name {
            check_len("name", name, 1, 80)?;
        }
        if let Some(v) = &input.description {
            check_len("description", v, 0, 4000)?;
        }
        if let Some(v) = &input.instructions {
            check_len("instructions", v, 0, 20000)?;
        }
        if let Some(color) = &input.color {
            validate_bot_avatar_value(color)
                .map_err(|_| StoreError::BadRequest("color is not a bot color".into()))?;
        }
        self.ensure_actor_space(actor);
        let space_id = actor.space_id.as_str().to_owned();
        let mut inner = self.lock();
        if !inner.is_member(actor) {
            return not_found();
        }
        if let Some(Some(section_id)) = &input.section_id
            && !inner
                .sections
                .contains_key(&(space_id.clone(), section_id.clone()))
        {
            return not_found();
        }
        let record = inner
            .bots
            .get_mut(&input.bot_id)
            .filter(|r| r.bot.space_id == space_id && r.bot.archived_at.is_none())
            .ok_or(StoreError::NotFound)?;
        let mode_change = input
            .conversation_mode
            .is_some_and(|mode| mode != record.bot.conversation_mode);
        if record.bot.owner_id.as_deref() != Some(actor.user_id.as_str()) {
            if mode_change {
                return Err(StoreError::Forbidden(BOT_MODE_FORBIDDEN));
            }
            if record.bot.conversation_mode == ConversationMode::Private {
                return Err(StoreError::Forbidden(BOT_SETTINGS_FORBIDDEN));
            }
        }
        if let Some(expected) = &input.expected_instructions
            && *expected != record.bot.instructions
        {
            return Err(StoreError::Conflict(
                "Instructions changed. Refresh and try again.".into(),
            ));
        }
        if let Some(expected_tools) = &input.expected_disabled_builtin_tools {
            let current: std::collections::HashSet<&str> = record
                .bot
                .disabled_builtin_tools
                .iter()
                .map(String::as_str)
                .collect();
            if expected_tools.len() != current.len()
                || expected_tools.iter().any(|t| !current.contains(t.as_str()))
            {
                return Err(StoreError::Conflict(
                    "Tool settings changed. Try again.".into(),
                ));
            }
        }
        if let Some(expected_color) = &input.expected_color
            && *expected_color != record.bot.color
        {
            return Err(StoreError::Conflict(
                "Bot color changed. Refresh and try again.".into(),
            ));
        }
        let bot = &mut record.bot;
        if let Some(name) = &input.name {
            bot.name = name.clone();
        }
        if let Some(v) = &input.description {
            bot.description = v.clone();
        }
        if let Some(v) = &input.instructions
            && *v != bot.instructions
        {
            let version = InstructionVersion {
                id: format!("instr_{}", bot.id),
                instructions: bot.instructions.clone(),
                reason: String::new(),
                created_at: bot.updated_at.clone(),
            };
            bot.instruction_history
                .get_or_insert_with(Vec::new)
                .push(version);
            bot.instructions = v.clone();
        }
        if let Some(v) = input.notify_on_finish {
            bot.notify_on_finish = v;
        }
        if let Some(color) = &input.color {
            bot.color = color.clone();
        }
        if let Some(v) = input.avatar_set {
            bot.avatar_set = Some(v);
        }
        if input.follow_default_avatar_set == Some(true) {
            bot.avatar_set = None;
        }
        if let Some(v) = input.pinned {
            bot.pinned = v;
        }
        if let Some(v) = &input.section_id {
            bot.section_id = v.clone();
        }
        if let Some(v) = &input.voice_id {
            bot.voice_id = v.clone();
        }
        if let Some(v) = input.auto_speak {
            bot.auto_speak = v;
        }
        if let Some(v) = &input.model_provider {
            bot.model_provider = v.clone();
        }
        if let Some(v) = &input.model_id {
            bot.model_id = v.clone();
        }
        if let Some(v) = &input.model_credential_id {
            bot.model_credential_id = Some(v.clone());
        }
        if let Some(v) = &input.thinking_level {
            bot.thinking_level = *v;
        }
        if let Some(v) = input.team_chat_ambient_enabled {
            bot.team_chat_ambient_enabled = v;
        }
        if let Some(v) = &input.team_chat_rules {
            bot.team_chat_rules = v.clone();
        }
        if let Some(v) = input.cross_space_communication {
            bot.cross_space_communication = Some(v);
        }
        if let Some(v) = input.daily_check_ins {
            bot.daily_check_ins = Some(v);
        }
        if let Some(v) = input.fleet_management {
            bot.fleet_management = v;
        }
        if let Some(v) = input.reply_mode {
            bot.reply_mode = v;
        }
        if let Some(v) = input.conversation_mode {
            bot.conversation_mode = v;
        }
        if let Some(v) = &input.disabled_builtin_tools {
            bot.disabled_builtin_tools = v.clone();
        }
        if let Some(v) = &input.memory_scope {
            bot.memory_scope = *v;
        }
        bot.updated_at = now_iso();
        Self::bot_for_actor(&mut inner, actor, &input.bot_id, false)
    }

    /// `bots.reorder` (bot-repository.ts): `expectedBotIds` must equal the
    /// current active order (409 otherwise); `botIds` must be exactly the
    /// active set (404 IsolationError otherwise).
    pub fn reorder_bots(&self, actor: &Actor, input: &ReorderBotsInput) -> StoreResult<()> {
        if input.bot_ids.is_empty() {
            return Err(StoreError::BadRequest("botIds must not be empty".into()));
        }
        validate_distinct_ids(&input.bot_ids)
            .map_err(|_| StoreError::BadRequest("botIds must be distinct".into()))?;
        self.ensure_actor_space(actor);
        let space_id = actor.space_id.as_str().to_owned();
        let mut inner = self.lock();
        if !inner.is_member(actor) {
            return not_found();
        }
        let current: Vec<String> = inner
            .bots_in_space(&space_id, false)
            .iter()
            .map(|r| r.bot.id.clone())
            .collect();
        if let Some(expected) = &input.expected_bot_ids
            && *expected != current
        {
            return Err(StoreError::Conflict(
                "The bot order changed. Refresh and try again.".into(),
            ));
        }
        let existing: std::collections::HashSet<&str> =
            current.iter().map(String::as_str).collect();
        if existing.len() != input.bot_ids.len()
            || input
                .bot_ids
                .iter()
                .any(|id| !existing.contains(id.as_str()))
        {
            return not_found();
        }
        for (position, bot_id) in input.bot_ids.iter().enumerate() {
            if let Some(record) = inner.bots.get_mut(bot_id) {
                record.position = position as i64;
            }
        }
        Ok(())
    }

    /// `bots.remove` (`bots.delete` alias): missing bot is NOT_FOUND
    /// (the route loads it first, bot-removal.ts). Groups left with
    /// fewer than two member bots are removed with the bot.
    pub fn remove_bot(
        &self,
        actor: &Actor,
        input: &RemoveBotInput,
    ) -> StoreResult<RemoveBotOutput> {
        let space_id = actor.space_id.as_str().to_owned();
        let mut inner = self.lock();
        if !inner.is_member(actor) {
            return not_found();
        }
        let record = get_bot_record(&inner, &space_id, &input.bot_id, true)?;
        if record.bot.owner_id.as_deref() != Some(actor.user_id.as_str()) {
            return Err(StoreError::Forbidden(SPACE_OWNER_REQUIRED));
        }
        let mut thread_ids = vec![record.bot.thread_id.clone()];
        inner.bots.remove(&input.bot_id);
        inner.member_threads.retain(|(bot_id, _), thread_id| {
            if bot_id != &input.bot_id {
                return true;
            }
            thread_ids.push(thread_id.clone());
            false
        });
        for thread_id in thread_ids {
            inner.threads.remove(&thread_id);
            inner.pins.remove(&thread_id);
            inner.reads.retain(|(id, _), _| id != &thread_id);
        }
        let mut removed_group_ids = Vec::new();
        let group_ids: Vec<String> = inner
            .groups
            .values()
            .filter(|g| g.space_id == space_id && g.member_bot_ids.contains(&input.bot_id))
            .map(|g| g.id.clone())
            .collect();
        for group_id in group_ids {
            let remove_group = if let Some(group) = inner.groups.get_mut(&group_id) {
                group.member_bot_ids.retain(|id| id != &input.bot_id);
                group.member_bot_ids.len() < 2
            } else {
                false
            };
            if remove_group {
                if let Some(group) = inner.groups.remove(&group_id) {
                    inner.threads.remove(&group.thread_id);
                    inner.pins.remove(&group.thread_id);
                    inner
                        .reads
                        .retain(|(thread_id, _), _| thread_id != &group.thread_id);
                }
                removed_group_ids.push(group_id);
            }
        }
        Ok(RemoveBotOutput {
            ok: true,
            removed_group_ids: Some(removed_group_ids),
            already_removed: None,
        })
    }

    // -- threads ----------------------------------------------------------

    /// Append a message under the store lock; seq is latest+1 (TS
    /// `nextMessageSeq`, messages here are contiguous from 0).
    fn append_message(
        inner: &mut Inner,
        thread_id: &str,
        role: MessageRole,
        text: String,
        bot_id: Option<String>,
        author: Option<MessageAuthor>,
    ) -> ThreadMessage {
        Self::append_message_blocks(
            inner,
            thread_id,
            role,
            vec![MessageBlock::Text {
                text,
                peer_inline: None,
            }],
            bot_id,
            author,
            None,
        )
    }

    fn append_message_blocks(
        inner: &mut Inner,
        thread_id: &str,
        role: MessageRole,
        blocks: Vec<MessageBlock>,
        bot_id: Option<String>,
        author: Option<MessageAuthor>,
        reply_quotes: Option<&Vec<rakazo_contracts::threads::ReplyQuote>>,
    ) -> ThreadMessage {
        let seq = inner
            .threads
            .get(thread_id)
            .and_then(|t| t.messages.last())
            .map(|m| m.seq + 1)
            .unwrap_or(0);
        let message = ThreadMessage {
            id: inner.next_id("msg"),
            thread_id: thread_id.to_owned(),
            seq,
            role,
            blocks,
            bot_id,
            author,
            reply_to_message_id: None,
            reply_quote: None,
            reply_quotes: reply_quotes.cloned(),
            reply_preview: None,
            run_id: None,
            call_id: None,
            created_at: now_iso(),
        };
        // H1: derive search tokens under the space key when configured.
        if let Some(ring) = inner.content_ring.clone() {
            let space_id = message
                .bot_id
                .as_deref()
                .and_then(|bot| inner.bots.get(bot))
                .map(|record| record.bot.space_id.clone())
                .or_else(|| {
                    inner
                        .groups
                        .values()
                        .find(|g| g.thread_id == thread_id)
                        .map(|g| g.space_id.clone())
                });
            if let Some(space_id) = space_id {
                let key = ring.current_for_space(&space_id).unwrap_or_else(|| {
                    let id = inner.next_id("key");
                    let (key, _, _) = ring.mint_space_key(&id, &space_id, 1);
                    key
                });
                if let Ok(blocks_value) = serde_json::to_value(&message.blocks) {
                    let quotes_value =
                        reply_quotes.and_then(|q| serde_json::to_value(q).ok());
                    let tokens = rakazo_auth::content_rows::message_search_tokens(
                        &key,
                        &blocks_value,
                        quotes_value.as_ref(),
                    );
                    inner
                        .search_tokens
                        .insert(message.id.clone(), tokens);
                }
            }
        }
        if let Some(thread) = inner.threads.get_mut(thread_id) {
        thread.messages.push(message.clone());
        }
        message
    }

    /// Test/scripted bot reply: appends a bot message and marks the chat
    /// unread for every space member (TS `markThreadUnreadForMembers`:
    /// existing rows only flip the flag; new rows start at `seq - 1`).
    pub fn seed_bot_message(
        &self,
        actor: &Actor,
        bot_id: &str,
        text: &str,
    ) -> StoreResult<ThreadMessage> {
        self.ensure_actor_space(actor);
        let mut inner = self.lock();
        let thread_id = Self::resolve_thread_id(&mut inner, actor, Some(bot_id), None, true)?;
        let message = Self::append_message(
            &mut inner,
            &thread_id,
            MessageRole::Bot,
            text.to_owned(),
            Some(bot_id.to_owned()),
            None,
        );
        let is_private = inner.bots[bot_id].bot.conversation_mode == ConversationMode::Private;
        let members = if is_private {
            vec![actor.user_id.as_str().to_owned()]
        } else {
            inner.spaces[actor.space_id.as_str()].members.clone()
        };
        for user_id in members {
            let entry = inner
                .reads
                .entry((thread_id.clone(), user_id.clone()))
                .or_insert(ReadState {
                    unread: true,
                    last_read_seq: message.seq - 1,
                });
            entry.unread = true;
        }
        if let Some(record) = inner.bots.get_mut(bot_id) {
            if !is_private {
                record.bot.preview = text.to_owned();
                record.bot.unread = true;
            }
            record.bot.updated_at = now_iso();
        }
        Ok(message)
    }

    fn thread_latest_seq(inner: &Inner, thread_id: &str) -> i64 {
        inner
            .threads
            .get(thread_id)
            .and_then(|t| t.messages.last())
            .map(|m| m.seq)
            .unwrap_or(0)
    }

    /// `threads.messages` page (TS `loadMessagePage`, page size 100):
    /// latest page ascending, `before` walks older, `around` windows on
    /// the target (peer-run filtering is a no-op here: in-memory rows
    /// carry no peer blocks). `olderCursor` is the first seq on the page
    /// when older rows exist.
    pub fn thread_messages(
        &self,
        actor: &Actor,
        input: &ThreadMessagesInput,
    ) -> StoreResult<rakazo_contracts::threads::ThreadMessagePage> {
        use rakazo_contracts::threads::ThreadMessagePage;
        self.ensure_actor_space(actor);
        let mut inner = self.lock();
        let thread_id = Self::resolve_thread_id(
            &mut inner,
            actor,
            input.target.bot_id.as_deref(),
            input.target.group_id.as_deref(),
            true,
        )?;
        let thread = inner.threads.get(&thread_id).ok_or(StoreError::NotFound)?;
        let page_size = THREAD_MESSAGE_PAGE_SIZE as i64;
        if let Some(around) = &input.around {
            let mut target_seq = around.seq;
            if target_seq.is_none()
                && let Some(message_id) = &around.message_id
            {
                target_seq = thread
                    .messages
                    .iter()
                    .find(|m| &m.id == message_id)
                    .map(|m| m.seq);
            }
            if let Some(target) = target_seq {
                let half = page_size / 2;
                let min_seq = (target - half).max(0);
                let max_seq = target.saturating_add(half);
                let rows: Vec<ThreadMessage> = thread
                    .messages
                    .iter()
                    .filter(|m| m.seq >= min_seq && m.seq <= max_seq)
                    .take(THREAD_MESSAGE_PAGE_SIZE)
                    .cloned()
                    .collect();
                let truncated = rows.len() >= THREAD_MESSAGE_PAGE_SIZE;
                let covered_through_seq = if truncated {
                    rows.last().map(|m| m.seq).unwrap_or(max_seq)
                } else {
                    max_seq
                };
                let older_cursor = rows.first().and_then(|first| {
                    thread
                        .messages
                        .iter()
                        .any(|m| m.seq < first.seq)
                        .then_some(first.seq)
                });
                return Ok(ThreadMessagePage {
                    thread_id: thread_id.clone(),
                    messages: rows,
                    older_cursor,
                    covered_through_seq: Some(covered_through_seq),
                });
            }
        }
        let before = input.before;
        let mut rows: Vec<&ThreadMessage> = thread
            .messages
            .iter()
            .filter(|m| before.is_none_or(|b| m.seq < b))
            .collect();
        let has_older_than_page = rows.len() > THREAD_MESSAGE_PAGE_SIZE;
        if rows.len() > THREAD_MESSAGE_PAGE_SIZE {
            let excess = rows.len() - THREAD_MESSAGE_PAGE_SIZE;
            rows.drain(..excess);
        }
        let page: Vec<ThreadMessage> = rows.into_iter().cloned().collect();
        let older_cursor = page
            .first()
            .and_then(|first| has_older_than_page.then_some(first.seq));
        Ok(ThreadMessagePage {
            thread_id,
            messages: page,
            older_cursor,
            covered_through_seq: None,
        })
    }

    /// `threads.send`: appends the user message, replays on `clientNonce`,
    /// moves the author's read cursor to the new seq (existing row only,
    /// TS `markThreadReadForAuthor`). No run is started — the worker owns
    /// runs; the returned `runId`/`taskId` are reserved ids for the
    /// accepted submission, mirroring the TS output shape.
    pub fn send_message(
        &self,
        actor: &Actor,
        input: &rakazo_contracts::threads::ThreadSendInput,
    ) -> StoreResult<ThreadSendOutput> {
        Ok(self.send_message_detailed(actor, input)?.0)
    }

    /// [`send_message`] plus the appended message (`None` on an
    /// idempotent `clientNonce` replay, when nothing was appended), so
    /// the live router can publish the TS `thread.message.created`
    /// event exactly: `routes/threads.ts` appends the event in the
    /// send transaction, payload `{messageId, role, blocks, author}`.
    /// Resolve send attachments in request order (TS
    /// `resolveSendAttachments` / `resolveGroupSendAttachments`):
    /// space-scoped, bot/group-owned, member visibility enforced; any
    /// unresolved id fails the whole send before anything is written.
    fn resolve_send_artifacts(
        inner: &Inner,
        actor: &Actor,
        input: &rakazo_contracts::threads::ThreadSendInput,
    ) -> StoreResult<Vec<rakazo_contracts::threads::SendArtifactRef>> {
        let max_count = std::env::var("MAX_ATTACHMENTS_PER_MESSAGE")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .filter(|n| *n > 0)
            .map(|n| n.min(rakazo_contracts::threads_attachments::ATTACHMENT_COUNT_CEILING))
            .unwrap_or(10);
        let ids = rakazo_contracts::threads::normalize_attachment_ids(
            input.artifact_ids.as_deref(),
            max_count,
        )
        .map_err(StoreError::BadRequest)?;
        let mut out = Vec::with_capacity(ids.len());
        for id in &ids {
            let artifact = inner
                .artifacts
                .get(id)
                .filter(|a| {
                    if a.space_id != actor.space_id.as_str() {
                        return false;
                    }
                    match (&input.target.bot_id, &input.target.group_id) {
                        (Some(bot_id), _) => {
                            if a.bot_id.as_deref() != Some(bot_id.as_str())
                                || a.group_id.is_some()
                            {
                                return false;
                            }
                            let member = inner
                                .bots
                                .get(bot_id)
                                .filter(|r| {
                                    r.bot.conversation_mode
                                        == rakazo_contracts::ids::ConversationMode::Private
                                })
                                .map(|_| actor.user_id.as_str());
                            match member {
                                Some(member) => {
                                    a.member_user_id.is_none()
                                        || a.member_user_id.as_deref() == Some(member)
                                }
                                None => a.member_user_id.is_none(),
                            }
                        }
                        (_, Some(group_id)) => {
                            if a.member_user_id.is_some() {
                                return false;
                            }
                            a.group_id.as_deref() == Some(group_id.as_str())
                                || (a.group_id.is_none()
                                    && a.bot_id.as_ref().is_some_and(|bot| {
                                        inner
                                            .groups
                                            .get(group_id)
                                            .is_some_and(|g| g.member_bot_ids.contains(bot))
                                    }))
                        }
                        _ => false,
                    }
                })
                .ok_or(StoreError::NotFound)?;
            out.push(rakazo_contracts::threads::SendArtifactRef {
                id: artifact.id.clone(),
                name: artifact.name.clone(),
                mime_type: artifact.mime_type.clone(),
                size: artifact.size,
            });
        }
        Ok(out)
    }

    /// Single-parent reply resolution (TS thread-target single-quote
    /// path): missing parent clears the id and stores the server-owned
    /// empty quote with null preview.
    #[allow(clippy::too_many_arguments)]
    fn resolve_single_reply(
        inner: &Inner,
        thread_id: &str,
        input: &rakazo_contracts::threads::ThreadSendInput,
        picked: Option<&Vec<rakazo_contracts::threads::ReplyQuote>>,
    ) -> (
        Option<String>,
        Option<String>,
        Option<Option<rakazo_contracts::threads::ReplyPreview>>,
    ) {
        use rakazo_contracts::threads::{
            derive_message_quote, message_reply_preview, QuoteTextFormat,
        };
        let requested_id: Option<String> = match picked {
            Some(quotes) => quotes
                .first()
                .map(|q| q.message_id.clone())
                .or_else(|| {
                    input
                        .reply_quotes
                        .as_ref()
                        .and_then(|q| q.first())
                        .map(|q| q.message_id.clone())
                }),
            None => input.reply_to_message_id.clone(),
        };
        let Some(parent_id) = requested_id else {
            return (None, None, None);
        };
        let parent = inner
            .threads
            .get(thread_id)
            .and_then(|t| t.messages.iter().find(|m| m.id == parent_id));
        let Some(parent) = parent else {
            return (None, Some(String::new()), Some(None));
        };
        let author = if parent.role == MessageRole::User {
            parent.author.clone()
        } else {
            None
        };
        let preview = message_reply_preview(
            &parent.blocks,
            parent.role,
            parent.bot_id.clone(),
            author,
        );
        let reply_quote = if let Some(quotes) = picked {
            quotes.first().map(|q| q.quote.clone())
        } else if let Some(requested) = input
            .reply_quote
            .as_deref()
            .map(str::trim)
            .filter(|q| !q.is_empty())
        {
            let format = if parent.role == MessageRole::User {
                QuoteTextFormat::PlainText
            } else {
                QuoteTextFormat::Markdown
            };
            derive_message_quote(&parent.blocks, requested, format)
        } else if preview.attachment.is_none()
            && !(input.from_page == Some(true) && preview.page == Some(true))
            && !preview.text.is_empty()
        {
            Some(preview.text.clone())
        } else {
            None
        };
        (Some(parent_id), reply_quote, Some(Some(preview)))
    }

    pub fn send_message_detailed(
        &self,
        actor: &Actor,
        input: &rakazo_contracts::threads::ThreadSendInput,
    ) -> StoreResult<(ThreadSendOutput, Option<ThreadMessage>)> {
        if let Some(problem) = thread_target_problem(&input.target.bot_id, &input.target.group_id) {
            return Err(StoreError::BadRequest(problem.into()));
        }
        if !send_has_content(input) {
            return Err(StoreError::BadRequest(
                "Provide text, at least one attachment, or a quote".into(),
            ));
        }
        if let Some(text) = &input.text {
            check_len("text", text, 0, 100_000)?;
        }
        self.ensure_actor_space(actor);
        let mut inner = self.lock();
        let thread_id = Self::resolve_thread_id(
            &mut inner,
            actor,
            input.target.bot_id.as_deref(),
            input.target.group_id.as_deref(),
            false,
        )?;
        if let Some(expected) = &input.expected_thread_id
            && *expected != thread_id
        {
            return Err(StoreError::ChatMoved);
        }
        if let Some(nonce) = &input.client_nonce
            && let Some(thread) = inner.threads.get(&thread_id)
            && let Some(replay) = thread.nonces.get(nonce)
        {
            return Ok((replay.clone(), None));
        }
        // H2: resolve attachments and quoted passages before writing.
        let artifacts = Self::resolve_send_artifacts(&inner, actor, input)?;
        let has_attachments = !artifacts.is_empty();
        let (resolved_text, picked_quotes) = match &input.reply_quotes {
            Some(requested) => {
                let rows: Vec<(String, MessageRole, Vec<MessageBlock>)> = inner
                    .threads
                    .get(&thread_id)
                    .map(|t| {
                        t.messages
                            .iter()
                            .map(|m| (m.id.clone(), m.role, m.blocks.clone()))
                            .collect()
                    })
                    .unwrap_or_default();
                let picked = rakazo_contracts::threads::pick_reply_quotes(
                    &rows,
                    requested,
                    input.text.as_deref(),
                    has_attachments,
                )
                .map_err(StoreError::BadRequest)?;
                (picked.text, Some(picked.quotes))
            }
            None => (input.text.clone().unwrap_or_default(), None),
        };
        let (reply_to, reply_quote, reply_preview) =
            Self::resolve_single_reply(&inner, &thread_id, input, picked_quotes.as_ref());
        let attachment_blocks = rakazo_contracts::threads::apply_image_handling(
            &artifacts.iter().map(rakazo_contracts::threads::attachment_block).collect::<Vec<_>>(),
            &artifacts,
            input.image_handling,
        );
        let blocks = rakazo_contracts::threads::build_user_message_blocks(
            Some(&resolved_text),
            attachment_blocks,
        );
        let prompt = rakazo_contracts::threads::build_send_prompt(
            Some(&resolved_text),
            &artifacts,
        );
        let author = MessageAuthor {
            id: actor.user_id.as_str().to_owned(),
            name: actor.email.clone(),
        };
        let mut message = Self::append_message_blocks(
            &mut inner,
            &thread_id,
            MessageRole::User,
            blocks,
            input.target.bot_id.clone(),
            Some(author),
            picked_quotes.as_ref(),
        );
        message.reply_to_message_id = reply_to;
        message.reply_quote = reply_quote;
        message.reply_quotes = picked_quotes
            .clone()
            .filter(|quotes| !quotes.is_empty());
        message.reply_preview = reply_preview;
        if let Some(thread) = inner.threads.get_mut(&thread_id)
            && let Some(stored) = thread.messages.last_mut()
        {
            stored.reply_to_message_id = message.reply_to_message_id.clone();
            stored.reply_quote = message.reply_quote.clone();
            stored.reply_quotes = message.reply_quotes.clone();
            stored.reply_preview = message.reply_preview.clone();
        }
        let text = resolved_text;
        let run_id = inner.next_id("run");
        if let Some(bot_id) = &input.target.bot_id {
            for existing in inner
                .runs
                .values_mut()
                .filter(|r| r.thread_id == thread_id && r.bot_id == *bot_id && r.status == "queued")
            {
                existing.status = "cancelled".to_string();
            }
            inner.runs.insert(
                run_id.clone(),
                MemoryRun {
                    run_id: run_id.clone(),
                    bot_id: bot_id.clone(),
                    thread_id: thread_id.clone(),
                    prompt: prompt.clone(),
                    status: "queued".to_string(),
                },
            );
        }
        let output = ThreadSendOutput {
            task_id: run_id.clone(),
            run_id,
            seq: message.seq,
            run_ids: None,
        };
        if let Some(nonce) = &input.client_nonce
            && let Some(thread) = inner.threads.get_mut(&thread_id)
        {
            thread.nonces.insert(nonce.clone(), output.clone());
        }
        let key = (thread_id.clone(), actor.user_id.as_str().to_owned());
        if let Some(read) = inner.reads.get_mut(&key) {
            read.unread = false;
            read.last_read_seq = read.last_read_seq.max(message.seq);
        }
        if let Some(bot_id) = &input.target.bot_id
            && let Some(record) = inner.bots.get_mut(bot_id)
        {
            if record.bot.conversation_mode == ConversationMode::Shared {
                if !text.is_empty() {
                    record.bot.preview = text;
                } else if let Some(first) = artifacts.first() {
                    record.bot.preview = first.name.clone();
                }
                record.bot.unread = false;
            }
            record.bot.updated_at = now_iso();
        }
        Ok((output, Some(message)))
    }

    /// The durable run record a bot-targeted send created (review
    /// C2), if the run id came from this store.
    pub fn memory_run(&self, run_id: &str) -> Option<MemoryRun> {
        self.lock().runs.get(run_id).cloned()
    }

    /// `threads.markRead`: advance capped at
    /// `min(displayedSeq, latestSeq)` (read-advance.ts). Returns the
    /// pre-visit cursor as `unreadAfterSeq` while the chat was unread.
    pub fn mark_read(&self, actor: &Actor, input: &MarkReadInput) -> StoreResult<MarkReadOutput> {
        self.ensure_actor_space(actor);
        let mut inner = self.lock();
        let thread_id = Self::resolve_thread_id(
            &mut inner,
            actor,
            input.target.bot_id.as_deref(),
            input.target.group_id.as_deref(),
            false,
        )?;
        let latest_seq = Self::thread_latest_seq(&inner, &thread_id);
        let key = (thread_id.clone(), actor.user_id.as_str().to_owned());
        let current = inner.reads.get(&key).copied();
        let advance = resolve_mark_read_advance(latest_seq, current.as_ref(), input.displayed_seq);
        if !advance.noop
            && let Some(read) = inner.reads.get_mut(&key)
        {
            read.last_read_seq = advance.seq;
            if advance.clear_unread {
                read.unread = false;
            }
        }
        let unread_now = inner.reads.get(&key).map(|r| r.unread).unwrap_or(false);
        if let Some(bot_id) = &input.target.bot_id
            && let Some(record) = inner.bots.get_mut(bot_id)
            && record.bot.conversation_mode == ConversationMode::Shared
        {
            record.bot.unread = unread_now;
        }
        Ok(MarkReadOutput {
            ok: true,
            unread_after_seq: advance.unread_after_seq,
        })
    }

    /// `threads.markUnread`: with `messageId`, the divider moves above
    /// that message (unknown message -> NOT_FOUND, thread-read-state.ts);
    /// without, the chat is marked unread without moving the cursor
    /// (new rows start caught up, thread-reads.ts `setThreadUnreadFor`).
    pub fn mark_unread(
        &self,
        actor: &Actor,
        input: &MarkUnreadInput,
    ) -> StoreResult<rakazo_contracts::threads_rpc::OkOutput> {
        self.ensure_actor_space(actor);
        let mut inner = self.lock();
        let thread_id = Self::resolve_thread_id(
            &mut inner,
            actor,
            input.target.bot_id.as_deref(),
            input.target.group_id.as_deref(),
            false,
        )?;
        let key = (thread_id.clone(), actor.user_id.as_str().to_owned());
        if let Some(message_id) = &input.message_id {
            let seq = inner
                .threads
                .get(&thread_id)
                .and_then(|t| t.messages.iter().find(|m| &m.id == message_id))
                .map(|m| m.seq)
                .ok_or(StoreError::NotFound)?;
            inner.reads.insert(
                key,
                ReadState {
                    unread: true,
                    last_read_seq: seq - 1,
                },
            );
        } else {
            let latest_seq = Self::thread_latest_seq(&inner, &thread_id);
            let entry = inner.reads.entry(key).or_insert(ReadState {
                unread: true,
                last_read_seq: latest_seq,
            });
            entry.unread = true;
        }
        if let Some(bot_id) = &input.target.bot_id
            && let Some(record) = inner.bots.get_mut(bot_id)
            && record.bot.conversation_mode == ConversationMode::Shared
        {
            record.bot.unread = true;
        }
        Ok(rakazo_contracts::threads_rpc::OkOutput { ok: true })
    }

    /// Current read state for tests/diagnostics (`None` = no row).
    pub fn read_state(&self, thread_id: &str, user_id: &str) -> Option<ReadState> {
        self.lock()
            .reads
            .get(&(thread_id.to_owned(), user_id.to_owned()))
            .copied()
    }
}

// -- Wave 9 bots2 seams -----------------------------------------------------

/// The memory store does not carry space-owner roles.
fn can_change_bot(actor: &Actor, bot: &Bot) -> bool {
    bot.conversation_mode == ConversationMode::Shared || is_bot_creator(actor, bot)
}

fn is_bot_creator(actor: &Actor, bot: &Bot) -> bool {
    bot.owner_id.as_deref() == Some(actor.user_id.as_str())
}

fn require_bot_creator(actor: &Actor, bot: &Bot, message: &'static str) -> StoreResult<()> {
    if !is_bot_creator(actor, bot) {
        return Err(StoreError::Forbidden(message));
    }
    Ok(())
}

fn require_bot_settings(
    inner: &Inner,
    actor: &Actor,
    bot_id: &str,
    archived: bool,
) -> StoreResult<()> {
    let bot = &member_bot_record(inner, actor, bot_id, archived)?.bot;
    if !can_change_bot(actor, bot) {
        return Err(StoreError::Forbidden(BOT_SETTINGS_FORBIDDEN));
    }
    Ok(())
}

fn member_bot_record<'a>(
    inner: &'a Inner,
    actor: &Actor,
    bot_id: &str,
    include_archived: bool,
) -> StoreResult<&'a BotRecord> {
    if !inner.is_member(actor) {
        return not_found();
    }
    get_bot_record(inner, actor.space_id.as_str(), bot_id, include_archived)
}

pub(crate) fn duplicate_input(source: &Bot) -> CreateBotInput {
    let name: String = source.name.trim().chars().take(75).collect();
    CreateBotInput {
        name: format!("{name} copy"),
        description: source.description.clone(),
        instructions: source.instructions.clone(),
        notify_on_finish: source.notify_on_finish,
        daily_check_ins: source.daily_check_ins,
        fleet_management: Some(source.fleet_management),
        color: Some(source.color.clone()),
        computer_mode: Some(source.computer_mode),
        conversation_mode: Some(source.conversation_mode),
        ..CreateBotInput::default()
    }
}

pub(crate) fn restore_instruction_version(
    bot: &mut Bot,
    input: &RestoreInstructionsInput,
    new_version: impl FnOnce() -> InstructionVersion,
) -> StoreResult<bool> {
    let history = bot.instruction_history.as_deref().unwrap_or_default();
    if bot.instructions != input.expected_instructions
        || (input.undo == Some(true)
            && history.last().map(|version| version.id.as_str()) != Some(input.version_id.as_str()))
    {
        return Err(StoreError::Conflict(
            "Instructions changed; review the current instructions first.".into(),
        ));
    }
    let restored = history
        .iter()
        .find(|version| version.id == input.version_id)
        .map(|version| &version.instructions)
        .filter(|text| text.chars().count() <= 20_000)
        .ok_or_else(|| {
            StoreError::Conflict("Instruction version is unavailable or too large.".into())
        })?;
    if *restored == bot.instructions {
        return Ok(false);
    }
    bot.instructions = restored.clone();
    let version = new_version();
    bot.updated_at = version.created_at.clone();
    let history = bot.instruction_history.get_or_insert_with(Vec::new);
    history.push(version);
    if history.len() > 20 {
        history.drain(..history.len() - 20);
    }
    Ok(true)
}

pub(crate) fn validate_import_group<'a>(name: &'a str, bot_ids: &[String]) -> StoreResult<&'a str> {
    let name = name.trim();
    if !(1..=GROUP_NAME_MAX_LENGTH).contains(&name.chars().count()) {
        return Err(StoreError::BadRequest(
            "Group name must be 1 to 80 characters".into(),
        ));
    }
    if validate_distinct_ids(bot_ids).is_err() {
        return Err(StoreError::BadRequest(
            "Group members must be distinct".into(),
        ));
    }
    if bot_ids.len() < GROUP_MEMBER_MIN {
        return Err(StoreError::BadRequest(
            "A group needs at least 2 imported bots.".into(),
        ));
    }
    if bot_ids.len() > GROUP_MEMBER_MAX {
        return Err(StoreError::BadRequest(format!(
            "A group can have at most {GROUP_MEMBER_MAX} bots."
        )));
    }
    Ok(name)
}

pub(crate) fn template_profile(
    name: String,
    description: String,
    instructions: String,
) -> BotTemplateContent {
    BotTemplateContent {
        name,
        summary: String::new(),
        sample: None,
        description,
        instructions,
        skills: Vec::new(),
        routines: Vec::new(),
        apps: Vec::new(),
    }
}

pub(crate) fn template_fingerprint(draft: &BotTemplateContent) -> String {
    fnv_hex(&serde_json::to_string(draft).expect("draft serializes"))
}

impl InMemoryStore {
    pub(crate) fn require_membership(&self, actor: &Actor) -> StoreResult<()> {
        self.ensure_actor_space(actor);
        if !self.lock().is_member(actor) {
            return not_found();
        }
        Ok(())
    }

    // -- configuration seams ------------------------------------------------

    pub fn set_inbound_email_domain(&self, domain: Option<&str>) {
        self.lock().inbound_email_domain = domain.map(str::to_owned);
    }

    pub fn inbound_email_domain(&self) -> Option<String> {
        self.lock().inbound_email_domain.clone()
    }

    pub fn set_published_inbound_origin(&self, origin: Option<&str>) {
        self.lock().published_inbound_origin = origin.map(str::to_owned);
    }

    pub fn published_inbound_origin(&self) -> Option<String> {
        self.lock().published_inbound_origin.clone()
    }

    pub fn seed_admin_emails(&self, emails: &[&str]) {
        let mut inner = self.lock();
        for email in emails {
            inner.admin_emails.insert(email.to_lowercase());
        }
    }

    /// TS `isAdmin`: the account's verified email is listed. The guard's
    /// actor email stands in for the verified address here.
    pub fn is_admin(&self, actor: &Actor) -> bool {
        self.lock()
            .admin_emails
            .contains(&actor.email.to_lowercase())
    }

    pub fn has_admins(&self) -> bool {
        !self.lock().admin_emails.is_empty()
    }

    pub fn seed_paired_device(&self, device_id: &str) {
        self.lock().paired_devices.insert(device_id.to_owned());
    }

    pub fn seed_browser_egress(&self, bot_id: &str, device_id: &str, hosts: &[&str]) {
        let mut inner = self.lock();
        if let Some(record) = inner.bots.get_mut(bot_id) {
            record.browser_egress = Some(BrowserEgressSettings {
                device_id: id_of(device_id),
                hosts: hosts.iter().map(|h| (*h).to_owned()).collect(),
            });
        }
    }

    // -- archive / restore ----------------------------------------------------

    /// `bots.listArchived`: archived bots of the actor's space, TS order,
    /// instruction history stripped (TS `ListedBot`).
    pub fn list_archived_bots(&self, actor: &Actor) -> Vec<Bot> {
        self.ensure_actor_space(actor);
        let mut inner = self.lock();
        if !inner.is_member(actor) {
            return Vec::new();
        }
        let mut rows: Vec<&BotRecord> = inner
            .bots
            .values()
            .filter(|r| r.bot.space_id == actor.space_id.as_str())
            .filter(|r| r.bot.archived_at.is_some())
            .collect();
        rows.sort_by(|a, b| {
            b.bot
                .pinned
                .cmp(&a.bot.pinned)
                .then(a.position.cmp(&b.position))
                .then(a.bot.created_at.cmp(&b.bot.created_at))
                .then(a.bot.id.cmp(&b.bot.id))
        });
        let ids: Vec<_> = rows.iter().map(|record| record.bot.id.clone()).collect();
        ids.into_iter()
            .filter_map(|id| Self::bot_for_actor(&mut inner, actor, &id, true).ok())
            .map(|mut bot| {
                bot.instruction_history = None;
                bot
            })
            .collect()
    }

    /// `bots.archive` state change (TS `archiveBot`): stamp `archivedAt`.
    /// Archiving an archived bot is a no-op.
    pub fn archive_bot(&self, actor: &Actor, bot_id: &str) -> StoreResult<()> {
        self.ensure_actor_space(actor);
        let mut inner = self.lock();
        require_bot_settings(&inner, actor, bot_id, true)?;
        let record = inner.bots.get_mut(bot_id).expect("bot present");
        if record.bot.archived_at.is_none() {
            let now = now_iso();
            record.bot.archived_at = Some(now.clone());
            record.bot.updated_at = now;
        }
        Ok(())
    }

    pub fn restore_bot(&self, actor: &Actor, bot_id: &str) -> StoreResult<()> {
        self.ensure_actor_space(actor);
        let mut inner = self.lock();
        require_bot_settings(&inner, actor, bot_id, true)?;
        let record = inner.bots.get_mut(bot_id).expect("bot present");
        if record.bot.archived_at.take().is_some() {
            record.bot.updated_at = now_iso();
        }
        Ok(())
    }

    pub fn duplicate_bot(&self, actor: &Actor, bot_id: &str) -> StoreResult<Bot> {
        self.ensure_actor_space(actor);
        let mut inner = self.lock();
        let source = Self::bot_for_actor(&mut inner, actor, bot_id, false)?;
        let mut duplicate = Self::create_bot_locked(&mut inner, actor, &duplicate_input(&source))?;
        duplicate.disabled_builtin_tools = source.disabled_builtin_tools;
        duplicate.reply_mode = source.reply_mode;
        duplicate.avatar_set = source.avatar_set;
        duplicate.avatar_set_pinned = source.avatar_set_pinned;
        let record = inner.bots.get_mut(&duplicate.id).expect("created bot");
        record.bot.disabled_builtin_tools = duplicate.disabled_builtin_tools.clone();
        record.bot.reply_mode = duplicate.reply_mode;
        record.bot.avatar_set = duplicate.avatar_set;
        record.bot.avatar_set_pinned = duplicate.avatar_set_pinned;
        Ok(duplicate)
    }

    // -- remove preview -----------------------------------------------------------

    /// `bots.removePreview` (TS `groupsRemovedByDeletingBot`): groups left
    /// with fewer than two *active* members once this bot is gone, name order.
    pub fn groups_removed_by_deleting_bot(
        &self,
        actor: &Actor,
        bot_id: &str,
    ) -> StoreResult<Vec<RemovePreviewEntry>> {
        self.ensure_actor_space(actor);
        let inner = self.lock();
        let record = member_bot_record(&inner, actor, bot_id, true)?;
        require_bot_creator(actor, &record.bot, SPACE_OWNER_REQUIRED)?;
        let mut groups: Vec<&GroupRecord> = inner
            .groups
            .values()
            .filter(|g| {
                g.space_id == actor.space_id.as_str()
                    && g.member_bot_ids.iter().any(|m| m == bot_id)
            })
            .collect();
        groups.sort_by(|a, b| a.name.cmp(&b.name).then(a.id.cmp(&b.id)));
        let mut out = Vec::new();
        for group in groups {
            let active_after = group
                .member_bot_ids
                .iter()
                .filter(|member_id| {
                    *member_id != bot_id
                        && inner.bots.get(member_id.as_str()).is_some_and(|r| {
                            r.bot.space_id == group.space_id && r.bot.archived_at.is_none()
                        })
                })
                .count();
            if active_after < GROUP_MEMBER_MIN {
                out.push(RemovePreviewEntry {
                    id: group.id.clone(),
                    name: group.name.clone(),
                });
            }
        }
        Ok(out)
    }

    // -- restore instructions -------------------------------------------------------

    /// `bots.restoreInstructions` (TS `writeBotInstructions` via
    /// bot-update.ts): expected-instructions lock, optional undo pin to
    /// the newest version, then the chosen version becomes current and
    /// the displaced text is kept as a new "Restore" history entry.
    /// History here appends (newest last), matching `update_bot`.
    pub fn restore_instructions(
        &self,
        actor: &Actor,
        input: &RestoreInstructionsInput,
    ) -> StoreResult<Bot> {
        self.ensure_actor_space(actor);
        let mut inner = self.lock();
        require_bot_settings(&inner, actor, &input.bot_id, false)?;
        let version_id = inner.next_id("instr");
        let record = inner.bots.get_mut(&input.bot_id).expect("bot present");
        restore_instruction_version(&mut record.bot, input, || InstructionVersion {
            id: version_id,
            instructions: input.expected_instructions.clone(),
            reason: "Restore".into(),
            created_at: now_iso(),
        })?;
        Self::bot_for_actor(&mut inner, actor, &input.bot_id, false)
    }

    pub fn set_computer(
        &self,
        actor: &Actor,
        bot_id: &str,
        mode: ComputerMode,
    ) -> StoreResult<Bot> {
        self.ensure_actor_space(actor);
        let mut inner = self.lock();
        require_bot_settings(&inner, actor, bot_id, false)?;
        let record = inner.bots.get_mut(bot_id).expect("bot present");
        if record.bot.computer_mode != mode {
            record.bot.computer_mode = mode;
            record.bot.updated_at = now_iso();
        }
        Self::bot_for_actor(&mut inner, actor, bot_id, false)
    }

    // -- browser egress ---------------------------------------------------------------

    /// `bots.browserEgress` read for the owner (handler gates ownership):
    /// available only when a setting exists for a paired device; the
    /// setting itself is handed back only while paired (TS bot-details.ts).
    pub fn browser_egress_for(
        &self,
        actor: &Actor,
        bot_id: &str,
    ) -> StoreResult<(bool, Option<BrowserEgressSettings>)> {
        self.ensure_actor_space(actor);
        let inner = self.lock();
        let record = member_bot_record(&inner, actor, bot_id, false)?;
        if !is_bot_creator(actor, &record.bot) {
            return Ok((false, None));
        }
        let Some(setting) = &record.browser_egress else {
            return Ok((false, None));
        };
        if inner.paired_devices.contains(setting.device_id.as_str()) {
            Ok((true, Some(setting.clone())))
        } else {
            Ok((false, None))
        }
    }

    /// `bots.clearBrowserEgress` state change: drop the saved setting.
    pub fn clear_browser_egress(&self, actor: &Actor, bot_id: &str) -> StoreResult<()> {
        self.ensure_actor_space(actor);
        let mut inner = self.lock();
        let record = member_bot_record(&inner, actor, bot_id, false)?;
        require_bot_creator(actor, &record.bot, BROWSER_ROUTING_FORBIDDEN)?;
        let record = inner.bots.get_mut(bot_id).expect("bot present");
        record.browser_egress = None;
        record.bot.updated_at = now_iso();
        Ok(())
    }

    // -- email ------------------------------------------------------------------------

    pub(crate) fn email_address(
        &self,
        actor: &Actor,
        bot_id: &str,
    ) -> StoreResult<Option<BotEmailAddress>> {
        self.ensure_actor_space(actor);
        let inner = self.lock();
        let record = member_bot_record(&inner, actor, bot_id, false)?;
        if !is_bot_creator(actor, &record.bot) {
            return Ok(None);
        }
        Ok(inner
            .inbound_email_domain
            .as_ref()
            .map(|domain| BotEmailAddress {
                domain: domain.clone(),
                address: record
                    .email_name
                    .as_ref()
                    .map(|name| format!("{name}@{domain}")),
            }))
    }

    /// `bots.emailAddresses`: the owner's non-archived bots' addresses in
    /// this space, name order; `None` when the server receives no mail.
    pub fn email_addresses_for(&self, actor: &Actor) -> StoreResult<Option<BotEmailAddresses>> {
        self.ensure_actor_space(actor);
        let inner = self.lock();
        if !inner.is_member(actor) {
            return not_found();
        }
        let Some(domain) = inner.inbound_email_domain.as_ref() else {
            return Ok(None);
        };
        let mut rows: Vec<&BotRecord> = inner
            .bots
            .values()
            .filter(|r| {
                r.bot.space_id == actor.space_id.as_str()
                    && r.bot.owner_id.as_deref() == Some(actor.user_id.as_str())
                    && r.bot.archived_at.is_none()
                    && r.email_name.is_some()
            })
            .collect();
        rows.sort_by(|a, b| a.email_name.cmp(&b.email_name));
        Ok(Some(BotEmailAddresses {
            domain: domain.clone(),
            addresses: rows
                .iter()
                .map(|r| rakazo_contracts::bots_email::BotEmailAddressEntry {
                    bot_id: r.bot.id.clone(),
                    bot_name: r.bot.name.clone(),
                    address: format!("{}@{domain}", r.email_name.clone().expect("checked")),
                })
                .collect(),
        }))
    }

    /// `bots.claimEmailAddress` (TS `claimBotEmailName`): global name
    /// uniqueness, never reissued; re-claiming the same name is a no-op.
    /// Returns the full address. Handler checks ownership first.
    pub fn claim_email_address(
        &self,
        actor: &Actor,
        bot_id: &str,
        raw_name: &str,
    ) -> StoreResult<String> {
        let name = parse_bot_email_name(raw_name)
            .map_err(|_| StoreError::BadRequest("That address isn't available".into()))?;
        self.ensure_actor_space(actor);
        let mut inner = self.lock();
        let record = member_bot_record(&inner, actor, bot_id, false)?;
        require_bot_creator(actor, &record.bot, "Forbidden")?;
        let domain = inner
            .inbound_email_domain
            .clone()
            .ok_or_else(|| StoreError::BadRequest("This server doesn't receive email.".into()))?;
        if let Some(existing) = &record.email_name {
            if existing != &name {
                return Err(StoreError::Conflict(
                    "This bot already has an address.".into(),
                ));
            }
        } else {
            if inner.email_names.contains_key(&name) {
                return Err(StoreError::Conflict(BOT_EMAIL_NAME_TAKEN.into()));
            }
            inner.email_names.insert(name.clone(), bot_id.to_owned());
            let record = inner.bots.get_mut(bot_id).expect("bot present");
            record.email_name = Some(name.clone());
            record.bot.updated_at = now_iso();
        }
        Ok(format!("{name}@{domain}"))
    }

    pub(crate) fn authorize_webhook_reveal(&self, actor: &Actor, bot_id: &str) -> StoreResult<()> {
        self.ensure_actor_space(actor);
        let inner = self.lock();
        let record = member_bot_record(&inner, actor, bot_id, false)?;
        require_bot_creator(actor, &record.bot, "Forbidden")
    }

    pub(crate) fn webhook_secret_of(
        &self,
        actor: &Actor,
        bot_id: &str,
    ) -> StoreResult<Option<String>> {
        self.ensure_actor_space(actor);
        let inner = self.lock();
        let record = member_bot_record(&inner, actor, bot_id, false)?;
        require_bot_creator(actor, &record.bot, "Forbidden")?;
        Ok(record.webhook_secret.clone())
    }

    pub(crate) fn ensure_webhook_secret(
        &self,
        actor: &Actor,
        bot_id: &str,
        secret: String,
    ) -> StoreResult<Option<String>> {
        self.ensure_actor_space(actor);
        let mut inner = self.lock();
        let record = member_bot_record(&inner, actor, bot_id, false)?;
        if record.webhook_secret.is_some() {
            return Ok(None);
        }
        require_bot_creator(actor, &record.bot, WEBHOOK_CREATE_FORBIDDEN)?;
        Self::save_webhook_secret(&mut inner, bot_id, &secret);
        Ok(Some(secret))
    }

    pub(crate) fn rotate_webhook_secret(
        &self,
        actor: &Actor,
        bot_id: &str,
        secret: String,
    ) -> StoreResult<String> {
        self.ensure_actor_space(actor);
        let mut inner = self.lock();
        let record = member_bot_record(&inner, actor, bot_id, false)?;
        require_bot_creator(actor, &record.bot, "Forbidden")?;
        Self::save_webhook_secret(&mut inner, bot_id, &secret);
        Ok(secret)
    }

    fn save_webhook_secret(inner: &mut Inner, bot_id: &str, secret: &str) {
        let record = inner.bots.get_mut(bot_id).expect("bot present");
        record.webhook_secret = Some(secret.to_owned());
        record.bot.webhook_configured = true;
        record.bot.updated_at = now_iso();
    }

    // -- agent imports -------------------------------------------------------------------

    pub fn import_record(&self, actor: &Actor, key: &str) -> Option<(String, String)> {
        let inner = self.lock();
        if !inner.is_member(actor) {
            return None;
        }
        inner
            .imports
            .get(&(
                actor.space_id.to_string(),
                actor.user_id.to_string(),
                key.to_owned(),
            ))
            .map(|record| (record.digest.clone(), record.bot_id.clone()))
    }

    pub fn import_bot(
        &self,
        actor: &Actor,
        key: Option<&str>,
        digest: &str,
        input: &CreateBotInput,
    ) -> StoreResult<Bot> {
        self.create_imported_bot(actor, key, digest, input, true)
            .map(|(bot, _)| bot)
    }

    fn create_imported_bot(
        &self,
        actor: &Actor,
        key: Option<&str>,
        digest: &str,
        input: &CreateBotInput,
        include_archived: bool,
    ) -> StoreResult<(Bot, bool)> {
        self.ensure_actor_space(actor);
        let mut inner = self.lock();
        if !inner.is_member(actor) {
            return not_found();
        }
        let key = key.map(|key| {
            (
                actor.space_id.to_string(),
                actor.user_id.to_string(),
                key.to_owned(),
            )
        });
        if let Some(key) = &key
            && let Some(existing) = inner.imports.get(key)
        {
            if include_archived && existing.digest != digest {
                return Err(StoreError::Conflict(IMPORT_REUSED_MESSAGE.into()));
            }
            let bot_id = existing.bot_id.clone();
            match Self::bot_for_actor(&mut inner, actor, &bot_id, include_archived) {
                Ok(bot) => return Ok((bot, false)),
                Err(StoreError::NotFound) => {}
                Err(other) => return Err(other),
            }
        }
        let bot = Self::create_bot_locked(&mut inner, actor, input)?;
        if let Some(key) = key {
            inner.imports.insert(
                key,
                ImportRecord {
                    digest: digest.to_owned(),
                    bot_id: bot.id.clone(),
                },
            );
        }
        Ok((bot, true))
    }

    /// Validated group create for `importGroups`: 2..=10 distinct active
    /// member bots of the actor's space (TS `createGroup` path).
    pub fn create_group_validated(
        &self,
        actor: &Actor,
        name: &str,
        bot_ids: &[String],
    ) -> StoreResult<Group> {
        let name = validate_import_group(name, bot_ids)?;
        self.ensure_actor_space(actor);
        let mut inner = self.lock();
        for bot_id in bot_ids {
            member_bot_record(&inner, actor, bot_id, false)?;
        }
        let thread_id = inner.next_id("thread");
        let now = now_iso();
        let group = GroupRecord {
            id: inner.next_id("group"),
            space_id: actor.space_id.as_str().to_owned(),
            name: name.to_owned(),
            pinned: false,
            section_id: None,
            archived_at: None,
            member_bot_ids: bot_ids.to_vec(),
            thread_id: thread_id.clone(),
            preview: String::new(),
            unread: false,
            created_at: now.clone(),
            updated_at: now,
        };
        let dto = inner.active_group_view(&group, actor.user_id.as_str());
        inner.threads.insert(
            thread_id,
            ThreadRecord {
                messages: Vec::new(),
                nonces: BTreeMap::new(),
            },
        );
        inner.groups.insert(group.id.clone(), group);
        Ok(dto)
    }

    /// Active groups of the actor's space (importGroups dedupe reads).
    pub fn list_groups_active(&self, actor: &Actor) -> Vec<Group> {
        self.ensure_actor_space(actor);
        let inner = self.lock();
        if !inner.is_member(actor) {
            return Vec::new();
        }
        let mut groups: Vec<&GroupRecord> = inner
            .groups
            .values()
            .filter(|g| g.space_id == actor.space_id.as_str() && inner.group_chat_open(g))
            .collect();
        groups.sort_by(|a, b| a.id.cmp(&b.id));
        groups
            .iter()
            .map(|g| inner.active_group_view(g, actor.user_id.as_str()))
            .collect()
    }

    // -- templates ------------------------------------------------------------------------

    /// The approved listing for a community template id, as the template
    /// people create bots from (TS `findApprovedBotTemplate`): the source
    /// bot must exist and not be archived.
    pub fn find_approved_template(&self, template_id: &str) -> Option<BotTemplate> {
        let inner = self.lock();
        let record = inner.template_shares.iter().find(|s| {
            s.template_id == template_id
                && s.status == BotTemplateShareStatus::Approved
                && s.version >= 1
        })?;
        let bot = inner.bots.get(&record.bot_id)?;
        if bot.bot.archived_at.is_some() {
            return None;
        }
        let content = &record.template;
        Some(BotTemplate {
            id: record.template_id.clone(),
            version: record.version,
            name: content.name.clone(),
            summary: content.summary.clone(),
            sample: content.sample.clone(),
            description: content.description.clone(),
            instructions: content.instructions.clone(),
            skills: content.skills.clone(),
            routines: content.routines.clone(),
            apps: content.apps.clone(),
        })
    }

    /// Every listed community template, newest approval first, capped at
    /// 100 (TS `approvedBotTemplates`; the `bots.templates` listing seam).
    pub fn list_approved_templates(&self) -> Vec<BotTemplate> {
        let inner = self.lock();
        let mut rows: Vec<&TemplateShareRecord> = inner
            .template_shares
            .iter()
            .filter(|s| s.status == BotTemplateShareStatus::Approved && s.version >= 1)
            .filter(|s| {
                inner
                    .bots
                    .get(&s.bot_id)
                    .is_some_and(|b| b.bot.archived_at.is_none())
            })
            .collect();
        rows.sort_by(|a, b| {
            let a_key = a.reviewed_at.as_deref().unwrap_or(&a.created_at);
            let b_key = b.reviewed_at.as_deref().unwrap_or(&b.created_at);
            b_key.cmp(a_key)
        });
        rows.truncate(100);
        rows.iter()
            .map(|s| BotTemplate {
                id: s.template_id.clone(),
                version: s.version,
                name: s.template.name.clone(),
                summary: s.template.summary.clone(),
                sample: s.template.sample.clone(),
                description: s.template.description.clone(),
                instructions: s.template.instructions.clone(),
                skills: s.template.skills.clone(),
                routines: s.template.routines.clone(),
                apps: s.template.apps.clone(),
            })
            .collect()
    }

    /// `createFromTemplate` write half: one bot per (user, template) —
    /// a replay returns the bot it made while that bot is not archived;
    /// an archived one makes way for a fresh bot (TS bot-templates.ts).
    /// Returns (bot, created).
    pub fn create_from_template_bot(
        &self,
        actor: &Actor,
        template: &BotTemplate,
        name: &str,
    ) -> StoreResult<(Bot, bool)> {
        let key = format!("template:{}", template.id);
        self.create_imported_bot(
            actor,
            Some(&key),
            &key,
            &CreateBotInput {
                name: name.to_owned(),
                description: template.description.clone(),
                instructions: template.instructions.clone(),
                ..CreateBotInput::default()
            },
            false,
        )
    }

    pub fn template_draft(
        &self,
        actor: &Actor,
        bot_id: &str,
        include_archived: bool,
    ) -> StoreResult<BotTemplateContent> {
        self.ensure_actor_space(actor);
        Self::template_draft_locked(&self.lock(), actor, bot_id, include_archived)
    }

    fn template_draft_locked(
        inner: &Inner,
        actor: &Actor,
        bot_id: &str,
        include_archived: bool,
    ) -> StoreResult<BotTemplateContent> {
        let record = member_bot_record(inner, actor, bot_id, include_archived)?;
        let bot = &record.bot;
        require_bot_creator(actor, bot, SHARE_ONLY_CREATOR)?;
        Ok(template_profile(
            bot.name.clone(),
            bot.description.clone(),
            bot.instructions.clone(),
        ))
    }

    /// `bots.templateSharing` read (handler gates ownership): fingerprint,
    /// the latest visible request (pending first, then newest decision),
    /// and whether any version is listed.
    pub fn template_sharing(&self, actor: &Actor, bot_id: &str) -> StoreResult<BotTemplateSharing> {
        self.ensure_actor_space(actor);
        let inner = self.lock();
        let draft = Self::template_draft_locked(&inner, actor, bot_id, true)?;
        let fingerprint = template_fingerprint(&draft);
        let mut rows: Vec<&TemplateShareRecord> = inner
            .template_shares
            .iter()
            .filter(|s| s.bot_id == bot_id)
            .collect();
        let listed = rows
            .iter()
            .any(|s| s.status == BotTemplateShareStatus::Approved);
        rows.sort_by(|a, b| {
            let waiting = (b.status == BotTemplateShareStatus::Pending)
                .cmp(&(a.status == BotTemplateShareStatus::Pending));
            waiting.then_with(|| {
                let a_key = a.reviewed_at.as_deref().unwrap_or(&a.created_at);
                let b_key = b.reviewed_at.as_deref().unwrap_or(&b.created_at);
                b_key.cmp(a_key)
            })
        });
        let latest = rows
            .iter()
            .filter(|s| {
                s.user_id == actor.user_id.as_str() || s.status == BotTemplateShareStatus::Approved
            })
            .map(|s| template_share_dto(s))
            .next();
        Ok(BotTemplateSharing {
            fingerprint,
            latest,
            listed,
        })
    }

    /// `bots.shareTemplate` write half (handler checks admins, ownership,
    /// fingerprint and empty name/instructions first): a new request
    /// replaces pending/rejected ones; a listed version keeps its id.
    pub fn share_template(
        &self,
        actor: &Actor,
        bot_id: &str,
        summary: &str,
    ) -> StoreResult<BotTemplateShare> {
        self.save_template_share(actor, bot_id, summary, None)
    }

    pub(crate) fn share_confirmed_template(
        &self,
        actor: &Actor,
        bot_id: &str,
        summary: &str,
        fingerprint: &str,
    ) -> StoreResult<BotTemplateShare> {
        self.save_template_share(actor, bot_id, summary, Some(fingerprint))
    }

    fn save_template_share(
        &self,
        actor: &Actor,
        bot_id: &str,
        summary: &str,
        fingerprint: Option<&str>,
    ) -> StoreResult<BotTemplateShare> {
        self.ensure_actor_space(actor);
        let mut inner = self.lock();
        let draft = Self::template_draft_locked(&inner, actor, bot_id, false)?;
        if fingerprint.is_some_and(|expected| template_fingerprint(&draft) != expected) {
            return Err(StoreError::Conflict(TEMPLATE_CHANGED.into()));
        }
        inner.template_shares.retain(|s| {
            !(s.bot_id == bot_id
                && matches!(
                    s.status,
                    BotTemplateShareStatus::Pending | BotTemplateShareStatus::Rejected
                ))
        });
        let template_id = inner
            .template_shares
            .iter()
            .find(|s| s.bot_id == bot_id && s.status == BotTemplateShareStatus::Approved)
            .map(|s| s.template_id.clone())
            .unwrap_or_else(|| {
                format!(
                    "shared-{}",
                    fnv_hex(&format!("{bot_id}:{}", inner.counter + 1))
                )
            });
        let mut template = draft;
        template.summary = summary.to_owned();
        let record = TemplateShareRecord {
            id: inner.next_id("share"),
            bot_id: bot_id.to_owned(),
            user_id: actor.user_id.as_str().to_owned(),
            template_id,
            version: 0,
            status: BotTemplateShareStatus::Pending,
            reason: None,
            template,
            created_at: now_iso(),
            reviewed_at: None,
        };
        let dto = template_share_dto(&record);
        inner.template_shares.push(record);
        Ok(dto)
    }

    /// `bots.unshareTemplate` write half: withdraw every request/listing.
    pub fn unshare_template(&self, actor: &Actor, bot_id: &str) -> StoreResult<()> {
        self.ensure_actor_space(actor);
        let mut inner = self.lock();
        let record = member_bot_record(&inner, actor, bot_id, true)?;
        require_bot_creator(actor, &record.bot, SHARE_ONLY_CREATOR)?;
        inner.template_shares.retain(|s| s.bot_id != bot_id);
        Ok(())
    }

    /// `bots.templateShares` read (handler gates admins): pending oldest
    /// first; reviewed newest decision first; capped at 200 (TS).
    pub fn list_template_shares(
        &self,
        actor: &Actor,
        status: BotTemplateShareStatus,
    ) -> StoreResult<Vec<BotTemplateShare>> {
        self.ensure_actor_space(actor);
        let inner = self.lock();
        if !inner.is_member(actor) {
            return not_found();
        }
        let mut rows: Vec<&TemplateShareRecord> = inner
            .template_shares
            .iter()
            .filter(|s| s.status == status)
            .collect();
        match status {
            BotTemplateShareStatus::Pending => {
                rows.sort_by(|a, b| a.created_at.cmp(&b.created_at).then(a.id.cmp(&b.id)));
            }
            _ => {
                rows.sort_by(|a, b| {
                    let a_key = a.reviewed_at.as_deref().unwrap_or(&a.created_at);
                    let b_key = b.reviewed_at.as_deref().unwrap_or(&b.created_at);
                    b_key.cmp(a_key).then(a.id.cmp(&b.id))
                });
            }
        }
        rows.truncate(200);
        Ok(rows.into_iter().map(template_share_dto).collect())
    }

    /// `bots.reviewTemplateShare` write half (handler gates admins):
    /// approve lists the next version and retires the previous listing;
    /// reject turns down a waiting request or takes a listing down.
    pub fn review_template_share(
        &self,
        input: &ReviewBotTemplateShareInput,
    ) -> StoreResult<BotTemplateShare> {
        Self::review_template_share_locked(&mut self.lock(), input)
    }

    pub(crate) fn review_template_share_as(
        &self,
        actor: &Actor,
        input: &ReviewBotTemplateShareInput,
    ) -> StoreResult<BotTemplateShare> {
        self.ensure_actor_space(actor);
        let mut inner = self.lock();
        if !inner.is_member(actor) {
            return not_found();
        }
        Self::review_template_share_locked(&mut inner, input)
    }

    fn review_template_share_locked(
        inner: &mut Inner,
        input: &ReviewBotTemplateShareInput,
    ) -> StoreResult<BotTemplateShare> {
        let (share_id, decision, reason) = match input {
            ReviewBotTemplateShareInput::Approve { id } => (id.clone(), true, None),
            ReviewBotTemplateShareInput::Reject { id, reason } => {
                (id.clone(), false, Some(reason.clone()))
            }
        };
        let Some(index) = inner.template_shares.iter().position(|s| s.id == share_id) else {
            return not_found();
        };
        let status = inner.template_shares[index].status;
        if status == BotTemplateShareStatus::Rejected
            || (decision && status != BotTemplateShareStatus::Pending)
        {
            return Err(StoreError::Conflict(
                "That request was already reviewed.".into(),
            ));
        }
        if decision {
            let share_user = inner.template_shares[index].user_id.clone();
            let share_bot = inner.template_shares[index].bot_id.clone();
            let owner = inner
                .bots
                .get(&share_bot)
                .and_then(|r| r.bot.owner_id.clone());
            if owner.as_deref() != Some(share_user.as_str()) {
                return Err(StoreError::Conflict(
                    "This bot changed hands since it was sent.".into(),
                ));
            }
            let template_id = inner.template_shares[index].template_id.clone();
            let listed_version = inner
                .template_shares
                .iter()
                .filter(|s| {
                    s.template_id == template_id && s.status == BotTemplateShareStatus::Approved
                })
                .map(|s| s.version)
                .max();
            inner.template_shares.retain(|s| {
                !(s.template_id == template_id && s.status == BotTemplateShareStatus::Approved)
            });
            let index = inner
                .template_shares
                .iter()
                .position(|s| s.id == share_id)
                .expect("share survives retire");
            let fresh_template_id = format!(
                "shared-{}",
                fnv_hex(&format!(
                    "{}:{}",
                    inner.template_shares[index].id,
                    inner.counter + 1
                ))
            );
            let record = &mut inner.template_shares[index];
            if listed_version.is_none() {
                record.template_id = fresh_template_id;
            }
            record.version = listed_version.unwrap_or(0) + 1;
            record.status = BotTemplateShareStatus::Approved;
            record.reason = None;
            record.reviewed_at = Some(now_iso());
            return Ok(template_share_dto(record));
        }
        let record = &mut inner.template_shares[index];
        record.status = BotTemplateShareStatus::Rejected;
        record.reason = reason;
        record.reviewed_at = Some(now_iso());
        Ok(template_share_dto(record))
    }
}

/// Registry-fill read seams (appended for `rpc_registry_fill`): the
/// `botSections.list` output and the whole-chat message list behind
/// `threads.exportMarkdown` (TS `listBotSections`, `loadAllMessages`).
impl InMemoryStore {
    /// `botSections.list`: the actor's space sections, position then
    /// createdAt order (TS `listBotSectionsForSpaces` orderBy).
    pub fn list_sections(&self, actor: &Actor) -> Vec<BotSection> {
        self.ensure_actor_space(actor);
        let inner = self.lock();
        let mut rows: Vec<BotSection> = inner
            .sections
            .iter()
            .filter(|((space_id, _), _)| space_id == actor.space_id.as_str())
            .map(|(_, section)| section.clone())
            .collect();
        rows.sort_by(|a, b| {
            a.position
                .cmp(&b.position)
                .then(a.created_at.cmp(&b.created_at))
                .then(a.id.cmp(&b.id))
        });
        rows
    }

    /// Whole-chat export read: `(display name, every message ascending)`
    /// for a bot/group target, archived targets included (TS
    /// `exportChat` over `resolveThreadTarget` with includeArchived).
    /// Chats past the TS export bound are refused as a bad request.
    pub fn export_thread_messages(
        &self,
        actor: &Actor,
        bot_id: Option<&str>,
        group_id: Option<&str>,
    ) -> StoreResult<(String, Vec<ThreadMessage>)> {
        self.ensure_actor_space(actor);
        let mut inner = self.lock();
        let thread_id = Self::resolve_thread_id(&mut inner, actor, bot_id, group_id, true)?;
        let name = if let Some(bot_id) = bot_id {
            get_bot_record(&inner, actor.space_id.as_str(), bot_id, true)?
                .bot
                .name
                .clone()
        } else {
            let group_id = group_id.ok_or(StoreError::NotFound)?;
            inner
                .groups
                .get(group_id)
                .filter(|g| g.space_id == actor.space_id.as_str())
                .map(|g| g.name.clone())
                .ok_or(StoreError::NotFound)?
        };
        let thread = inner.threads.get(&thread_id).ok_or(StoreError::NotFound)?;
        if thread.messages.len() > 20_000 {
            return Err(StoreError::BadRequest(
                "This chat is too long to export".into(),
            ));
        }
        Ok((name, thread.messages.clone()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(unread: bool, last: i64) -> ReadState {
        ReadState {
            unread,
            last_read_seq: last,
        }
    }

    #[test]
    fn advance_caps_at_displayed_seq_and_keeps_unread() {
        // latest 10, client displayed 4: cursor stops at 4, stays unread.
        let a = resolve_mark_read_advance(10, Some(&read(true, 1)), Some(4));
        assert_eq!(a.seq, 4);
        assert!(!a.clear_unread);
        assert!(!a.caught_up);
        assert_eq!(a.unread_after_seq, Some(1));
        assert!(!a.noop);
    }

    #[test]
    fn advance_caps_at_latest_seq_and_clears_unread() {
        // displayedSeq beyond latest is capped at latest, never past it.
        let a = resolve_mark_read_advance(10, Some(&read(true, 1)), Some(99));
        assert_eq!(a.seq, 10);
        assert!(a.clear_unread);
        assert!(a.caught_up);
        assert_eq!(a.unread_after_seq, Some(1));
    }

    #[test]
    fn advance_without_cap_reads_to_latest() {
        let a = resolve_mark_read_advance(10, Some(&read(true, 3)), None);
        assert_eq!(a.seq, 10);
        assert!(a.clear_unread);
    }

    #[test]
    fn advance_no_row_is_noop_null() {
        let a = resolve_mark_read_advance(10, None, Some(5));
        assert!(a.noop);
        assert_eq!(a.unread_after_seq, None);
    }

    #[test]
    fn advance_stale_cap_does_not_clear_manual_unread() {
        // Manual mark-unread leaves cursor at latest; a stale client
        // acknowledging an older frontier must not erase it.
        let a = resolve_mark_read_advance(10, Some(&read(true, 10)), Some(4));
        assert_eq!(a.seq, 10);
        assert!(!a.clear_unread);
        assert_eq!(a.unread_after_seq, None);
    }

    #[test]
    fn advance_never_moves_cursor_backwards() {
        let a = resolve_mark_read_advance(10, Some(&read(true, 8)), Some(2));
        assert_eq!(a.seq, 8);
        assert!(!a.clear_unread);
    }

    #[test]
    fn advance_already_current_is_noop() {
        let a = resolve_mark_read_advance(10, Some(&read(false, 10)), None);
        assert!(a.noop);
        assert_eq!(a.unread_after_seq, None);
    }
}
