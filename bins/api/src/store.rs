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
//! - `Bot.unread`/`preview` are single-valued here, not per-viewer rows;
//!   they mirror the acting user's read state after read/unread calls.
//! - Avatar-set resolution against the owner's default set (bot-details /
//!   create) is skipped: created bots carry `avatarSet: null`.

use std::{collections::BTreeMap, sync::Mutex};

use chrono::Utc;
use rakazo_contracts::{
    bots::{
        Bot, BotSection, ComputerMode, CreateBotInput, InstructionVersion, ReorderBotsInput,
        UpdateBotInput, validate_distinct_ids, validate_reserved_bot_id,
        validate_update_model_pair,
    },
    bots_avatar::{BotAvatarSet, validate_bot_avatar_value},
    bots_rpc::{RemoveBotInput, RemoveBotOutput},
    ids::{Actor, Id},
    spaces::{
        CreateSpaceInput, Group, GroupMember, Space, SpaceBot, SpaceGroup, SpaceIdInput,
        SpaceNavigation, SpaceNavigationCurrent,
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
}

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
}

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

#[derive(Default)]
struct Inner {
    spaces: BTreeMap<String, SpaceRecord>,
    space_order: Vec<String>,
    bots: BTreeMap<String, BotRecord>,
    groups: BTreeMap<String, GroupRecord>,
    /// (spaceId, sectionId) -> section (`botSections` rows).
    sections: BTreeMap<(String, String), BotSection>,
    threads: BTreeMap<String, ThreadRecord>,
    /// (threadId, userId) -> read state.
    reads: BTreeMap<(String, String), ReadState>,
    counter: u64,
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

    fn space_dto(&self, space: &SpaceRecord) -> Space {
        let bots: Vec<SpaceBot> = self
            .bots_in_space(&space.id, false)
            .iter()
            .map(|r| space_bot_dto(&r.bot))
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
        let spaces: Vec<Space> = mine.iter().map(|s| inner.space_dto(s)).collect();
        let current_space = inner
            .spaces
            .get(actor.space_id.as_str())
            .expect("actor space ensured");
        let current_bots: Vec<serde_json::Value> = inner
            .bots_in_space(current_space.id.as_str(), false)
            .iter()
            .map(|r| serde_json::to_value(space_bot_dto(&r.bot)).expect("SpaceBot serializes"))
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
                    .filter(|g| g.space_id == current_space.id && g.archived_at.is_none())
                    .map(|g| inner.full_group_dto(g))
                    .collect(),
                external_conversations: Vec::new(),
                bot_sections: inner.space_dto(current_space).bot_sections,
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
        Ok(inner.space_dto(space))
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
        let dto = inner.space_dto(&record);
        insert_space(&mut inner, record);
        Ok(dto)
    }

    // -- bots -------------------------------------------------------------

    /// `bots.list`: non-archived bots of the actor's space, TS order.
    pub fn list_bots(&self, actor: &Actor) -> Vec<Bot> {
        self.ensure_actor_space(actor);
        let inner = self.lock();
        inner
            .bots_in_space(actor.space_id.as_str(), false)
            .iter()
            .map(|r| r.bot.clone())
            .collect()
    }

    /// `bots.get` / resolver reads: one bot in the actor's space.
    /// Archived bots are hidden (TS `getBot` without `includeArchived`).
    pub fn get_bot(&self, actor: &Actor, bot_id: &str) -> StoreResult<Bot> {
        self.ensure_actor_space(actor);
        let inner = self.lock();
        get_bot_record(&inner, actor.space_id.as_str(), bot_id, false).map(|r| r.bot.clone())
    }

    fn get_bot_including_archived(&self, actor: &Actor, bot_id: &str) -> StoreResult<Bot> {
        let inner = self.lock();
        get_bot_record(&inner, actor.space_id.as_str(), bot_id, true).map(|r| r.bot.clone())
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
        self.ensure_actor_space(actor);
        let space_id = actor.space_id.as_str().to_owned();
        let spawn_key = input.spawn_key.clone().or_else(|| input.id.clone());
        let mut inner = self.lock();
        if let Some(key) = &spawn_key
            && let Some(existing) = inner
                .bots
                .values()
                .find(|r| r.bot.space_id == space_id && r.bot.spawn_key.as_ref() == Some(key))
        {
            return Ok(existing.bot.clone());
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
            },
        );
        Ok(bot)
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
        Ok(record.bot.clone())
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
        let _ = self.get_bot_including_archived(actor, &input.bot_id)?;
        let space_id = actor.space_id.as_str().to_owned();
        let mut inner = self.lock();
        let record = inner
            .bots
            .remove(&input.bot_id)
            .filter(|r| r.bot.space_id == space_id)
            .ok_or(StoreError::NotFound)?;
        inner.threads.remove(&record.bot.thread_id);
        inner
            .reads
            .retain(|(thread_id, _), _| thread_id != &record.bot.thread_id);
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

    /// Resolve a thread target inside the actor's space (TS
    /// `resolveThreadTarget`): bot target -> the bot's own thread,
    /// group target -> the group's thread. Returns the thread id.
    fn resolve_thread_id(
        inner: &Inner,
        actor: &Actor,
        bot_id: Option<&str>,
        group_id: Option<&str>,
        include_archived: bool,
    ) -> StoreResult<String> {
        if let Some(bot_id) = bot_id {
            let record = get_bot_record(inner, actor.space_id.as_str(), bot_id, include_archived)?;
            return Ok(record.bot.thread_id.clone());
        }
        let group_id = group_id.ok_or(StoreError::NotFound)?;
        let group = inner
            .groups
            .get(group_id)
            .filter(|g| g.space_id == actor.space_id.as_str())
            .filter(|g| include_archived || g.archived_at.is_none())
            .ok_or(StoreError::NotFound)?;
        Ok(group.thread_id.clone())
    }

    /// Append a message under the store lock; seq is latest+1 (TS
    /// `nextMessageSeq`, messages here are contiguous from 1).
    fn append_message(
        inner: &mut Inner,
        thread_id: &str,
        role: MessageRole,
        text: String,
        bot_id: Option<String>,
        author: Option<MessageAuthor>,
    ) -> ThreadMessage {
        let seq = inner
            .threads
            .get(thread_id)
            .and_then(|t| t.messages.last())
            .map(|m| m.seq + 1)
            .unwrap_or(1);
        let message = ThreadMessage {
            id: inner.next_id("msg"),
            thread_id: thread_id.to_owned(),
            seq,
            role,
            blocks: vec![MessageBlock::Text {
                text,
                peer_inline: None,
            }],
            bot_id,
            author,
            reply_to_message_id: None,
            reply_quote: None,
            reply_quotes: None,
            reply_preview: None,
            run_id: None,
            call_id: None,
            created_at: now_iso(),
        };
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
        let thread_id = Self::resolve_thread_id(&inner, actor, Some(bot_id), None, true)?;
        let message = Self::append_message(
            &mut inner,
            &thread_id,
            MessageRole::Bot,
            text.to_owned(),
            Some(bot_id.to_owned()),
            None,
        );
        let members: Vec<String> = inner
            .spaces
            .get(actor.space_id.as_str())
            .map(|s| s.members.clone())
            .unwrap_or_default();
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
            record.bot.preview = text.to_owned();
            record.bot.unread = true;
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
        let inner = self.lock();
        let thread_id = Self::resolve_thread_id(
            &inner,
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
                let max_seq = target + half;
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
            &inner,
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
            return Ok(replay.clone());
        }
        let text = input.text.clone().unwrap_or_default();
        let author = MessageAuthor {
            id: actor.user_id.as_str().to_owned(),
            name: actor.email.clone(),
        };
        let mut message = Self::append_message(
            &mut inner,
            &thread_id,
            MessageRole::User,
            text.clone(),
            input.target.bot_id.clone(),
            Some(author),
        );
        message.reply_to_message_id = input.reply_to_message_id.clone();
        message.reply_quote = input.reply_quote.clone();
        if let Some(thread) = inner.threads.get_mut(&thread_id)
            && let Some(stored) = thread.messages.last_mut()
        {
            stored.reply_to_message_id = message.reply_to_message_id.clone();
            stored.reply_quote = message.reply_quote.clone();
        }
        let run_id = inner.next_id("run");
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
            if !text.is_empty() {
                record.bot.preview = text;
            }
            record.bot.unread = false;
            record.bot.updated_at = now_iso();
        }
        Ok(output)
    }

    /// `threads.markRead`: advance capped at
    /// `min(displayedSeq, latestSeq)` (read-advance.ts). Returns the
    /// pre-visit cursor as `unreadAfterSeq` while the chat was unread.
    pub fn mark_read(&self, actor: &Actor, input: &MarkReadInput) -> StoreResult<MarkReadOutput> {
        self.ensure_actor_space(actor);
        let mut inner = self.lock();
        let thread_id = Self::resolve_thread_id(
            &inner,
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
            &inner,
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
