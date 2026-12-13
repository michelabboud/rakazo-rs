use std::collections::BTreeMap;

use rakazo_contracts::{
    bots::Bot,
    ids::{Actor, ConversationMode},
    spaces::{GROUP_MEMBER_MIN, Group},
    threads_message_blocks::MessageBlock,
};

use super::{
    BotRecord, GroupRecord, InMemoryStore, Inner, StoreError, StoreResult, ThreadRecord,
    get_bot_record, member_bot_record,
};

pub(super) enum ChatTarget<'a> {
    Bot(&'a BotRecord),
    Group(&'a GroupRecord),
}

impl Inner {
    pub(super) fn is_member(&self, actor: &Actor) -> bool {
        self.spaces
            .get(actor.space_id.as_str())
            .is_some_and(|space| {
                space
                    .members
                    .iter()
                    .any(|member| member == actor.user_id.as_str())
            })
    }

    pub(super) fn member_thread(&mut self, bot_id: &str, user_id: &str) -> String {
        let key = (bot_id.to_owned(), user_id.to_owned());
        if let Some(id) = self.member_threads.get(&key) {
            return id.clone();
        }
        let id = self.next_id("thread");
        self.threads.insert(
            id.clone(),
            ThreadRecord {
                messages: Vec::new(),
                nonces: BTreeMap::new(),
            },
        );
        self.member_threads.insert(key, id.clone());
        id
    }

    pub(super) fn bot_view(&self, record: &BotRecord, user_id: &str) -> Bot {
        let mut bot = record.bot.clone();
        if bot.conversation_mode == ConversationMode::Private {
            bot.thread_id = self
                .member_threads
                .get(&(bot.id.clone(), user_id.to_owned()))
                .cloned()
                .unwrap_or_default();
            bot.preview = self
                .threads
                .get(&bot.thread_id)
                .and_then(|thread| thread.messages.last())
                .and_then(|message| {
                    message.blocks.iter().find_map(|block| match block {
                        MessageBlock::Text { text, .. } => Some(text.clone()),
                        _ => None,
                    })
                })
                .unwrap_or_default();
            bot.snoozed_until = None;
        }
        bot.unread = self
            .reads
            .get(&(bot.thread_id.clone(), user_id.to_owned()))
            .is_some_and(|read| read.unread);
        bot
    }

    fn active_group_bot(&self, group: &GroupRecord, bot_id: &str) -> bool {
        self.bots.get(bot_id).is_some_and(|record| {
            record.bot.space_id == group.space_id && record.bot.archived_at.is_none()
        })
    }

    pub(super) fn group_chat_open(&self, group: &GroupRecord) -> bool {
        group.archived_at.is_none()
            && group
                .member_bot_ids
                .iter()
                .filter(|id| self.active_group_bot(group, id))
                .count()
                >= GROUP_MEMBER_MIN
    }

    pub(super) fn active_group_view(&self, group: &GroupRecord, user_id: &str) -> Group {
        let mut view = self.full_group_dto(group);
        view.members
            .retain(|member| self.active_group_bot(group, member.bot_id.as_str()));
        view.unread = self
            .reads
            .get(&(group.thread_id.clone(), user_id.to_owned()))
            .is_some_and(|read| read.unread);
        view
    }

    pub(super) fn visible_thread_target<'a>(
        &'a self,
        actor: &Actor,
        thread_id: &str,
    ) -> Option<ChatTarget<'a>> {
        let space_id = actor.space_id.as_str();
        let user_id = actor.user_id.as_str();
        if let Some(bot) = self.bots.values().find(|record| {
            let bot = &record.bot;
            bot.space_id == space_id
                && bot.archived_at.is_none()
                && match bot.conversation_mode {
                    ConversationMode::Shared => bot.thread_id == thread_id,
                    ConversationMode::Private => self
                        .member_threads
                        .get(&(bot.id.clone(), user_id.to_owned()))
                        .is_some_and(|id| id == thread_id),
                }
        }) {
            return Some(ChatTarget::Bot(bot));
        }
        self.groups
            .values()
            .find(|group| {
                group.space_id == space_id
                    && group.thread_id == thread_id
                    && self.group_chat_open(group)
            })
            .map(ChatTarget::Group)
    }
}

impl InMemoryStore {
    /// Hold membership and parent bot state through the scope-dependent operation.
    pub(crate) fn with_routine_bot<T>(
        &self,
        actor: &Actor,
        bot_id: &str,
        archived: bool,
        use_bot: impl FnOnce(&Bot) -> T,
    ) -> StoreResult<T> {
        let inner = self.lock();
        if !inner.is_member(actor) {
            return Err(StoreError::NotFound);
        }
        let record = get_bot_record(&inner, actor.space_id.as_str(), bot_id, archived)?;
        Ok(use_bot(&record.bot))
    }

    pub(super) fn bot_for_actor(
        inner: &mut Inner,
        actor: &Actor,
        bot_id: &str,
        archived: bool,
    ) -> StoreResult<Bot> {
        let record = member_bot_record(inner, actor, bot_id, archived)?;
        let user_id = actor.user_id.as_str();
        if record.bot.conversation_mode == ConversationMode::Private {
            inner.member_thread(bot_id, user_id);
        }
        Ok(inner.bot_view(&inner.bots[bot_id], user_id))
    }

    /// Store-backed `resolveThreadTarget` for the subscribe stream:
    /// `(thread_id, bot_id, space_id)` for a bot / group / direct
    /// thread target, `None` for an unknown target (404 in TS).
    pub fn resolve_subscribe_thread(
        &self,
        actor: &Actor,
        bot_id: Option<&str>,
        group_id: Option<&str>,
        thread_id: Option<&str>,
    ) -> Option<(String, String, String)> {
        let mut inner = self.lock();
        if !inner.is_member(actor) {
            return None;
        }
        let (thread_id, bot_id) = if bot_id.is_some() || group_id.is_some() {
            let thread =
                Self::resolve_thread_id(&mut inner, actor, bot_id, group_id, false).ok()?;
            let bot = bot_id.unwrap_or(&thread).to_owned();
            (thread, bot)
        } else {
            let thread = thread_id?;
            let bot = match inner.visible_thread_target(actor, thread)? {
                ChatTarget::Bot(record) => &record.bot.id,
                ChatTarget::Group(_) => thread,
            };
            (thread.to_owned(), bot.to_owned())
        };
        Some((thread_id, bot_id, actor.space_id.as_str().to_owned()))
    }

    /// Resolve a thread target inside the actor's space (TS
    /// `resolveThreadTarget`): bot target -> the bot's own thread,
    /// group target -> the group's thread. Returns the thread id.
    pub(super) fn resolve_thread_id(
        inner: &mut Inner,
        actor: &Actor,
        bot_id: Option<&str>,
        group_id: Option<&str>,
        include_archived: bool,
    ) -> StoreResult<String> {
        if !inner.is_member(actor) {
            return Err(StoreError::NotFound);
        }
        if let Some(bot_id) = bot_id {
            let record = get_bot_record(inner, actor.space_id.as_str(), bot_id, include_archived)?;
            return Ok(match record.bot.conversation_mode {
                ConversationMode::Shared => record.bot.thread_id.clone(),
                ConversationMode::Private => inner.member_thread(bot_id, actor.user_id.as_str()),
            });
        }
        let group = inner
            .groups
            .get(group_id.ok_or(StoreError::NotFound)?)
            .filter(|group| {
                group.space_id == actor.space_id.as_str() && inner.group_chat_open(group)
            })
            .ok_or(StoreError::NotFound)?;
        Ok(group.thread_id.clone())
    }

    pub(crate) fn thread_pins(
        &self,
        actor: &Actor,
        target: &rakazo_contracts::threads::ThreadTarget,
    ) -> StoreResult<Vec<rakazo_contracts::threads::PinnedMessage>> {
        let mut inner = self.lock();
        let thread_id = Self::resolve_thread_id(
            &mut inner,
            actor,
            target.bot_id.as_deref(),
            target.group_id.as_deref(),
            true,
        )?;
        let thread = inner.threads.get(&thread_id).ok_or(StoreError::NotFound)?;
        Ok(inner
            .pins
            .get(&thread_id)
            .into_iter()
            .flatten()
            .rev()
            .filter_map(|id| {
                thread
                    .messages
                    .iter()
                    .find(|message| message.id == *id)
                    .and_then(|message| crate::rpc_threads2::pin_preview(message, 0))
            })
            .collect())
    }

    pub(crate) fn thread_set_pin(
        &self,
        actor: &Actor,
        input: &rakazo_contracts::threads_rpc::SetPinInput,
    ) -> StoreResult<rakazo_contracts::threads_rpc::OkOutput> {
        let mut inner = self.lock();
        let thread_id = Self::resolve_thread_id(
            &mut inner,
            actor,
            input.target.bot_id.as_deref(),
            input.target.group_id.as_deref(),
            false,
        )?;
        if input.pinned {
            let message = inner
                .threads
                .get(&thread_id)
                .and_then(|thread| {
                    thread
                        .messages
                        .iter()
                        .find(|message| message.id == input.message_id)
                })
                .and_then(|message| crate::rpc_threads2::pin_preview(message, 0));
            if message.is_none() {
                return Err(StoreError::NotFound);
            }
            let pins = inner.pins.entry(thread_id).or_default();
            if !pins.contains(&input.message_id) {
                if pins.len() >= crate::rpc_threads2::MAX_PINS {
                    return Err(StoreError::Conflict(
                        "Unpin a message before adding another.".into(),
                    ));
                }
                pins.push(input.message_id.clone());
            }
        } else if let Some(pins) = inner.pins.get_mut(&thread_id) {
            pins.retain(|id| id != &input.message_id);
        }
        Ok(rakazo_contracts::threads_rpc::OkOutput { ok: true })
    }
}
