use rakazo_contracts::{
    bots::Bot,
    ids::{Actor, ConversationMode, Id},
    routines::Routine,
};

use super::routine_not_found;
use crate::{rpc::RpcError, store::InMemoryStore};

#[derive(Clone, Copy)]
pub(super) enum Viewer<'a> {
    Fixture,
    Member(&'a InMemoryStore, &'a Actor),
}

impl<'a> Viewer<'a> {
    pub(super) fn with_bot<T>(
        self,
        bot_id: &Id,
        archived: bool,
        use_bot: impl FnOnce(Option<&Bot>) -> Result<T, RpcError>,
    ) -> Result<T, RpcError> {
        match self {
            Self::Fixture => use_bot(None),
            Self::Member(store, actor) => store
                .with_routine_bot(actor, bot_id.as_str(), archived, |bot| use_bot(Some(bot)))
                .map_err(|_| routine_not_found())?,
        }
    }

    pub(super) fn user_id(self) -> Option<&'a str> {
        match self {
            Self::Fixture => None,
            Self::Member(_, actor) => Some(actor.user_id.as_str()),
        }
    }
}

#[derive(Clone, Default)]
pub(super) enum Audience {
    #[default]
    Fixture,
    Space {
        space_id: Id,
        owner_id: Id,
        member_only: bool,
    },
}

impl Audience {
    pub(super) fn for_new_routine(viewer: Viewer<'_>, bot: Option<&Bot>) -> Self {
        match viewer {
            Viewer::Fixture => Self::Fixture,
            Viewer::Member(_, actor) => Self::Space {
                space_id: actor.space_id.clone(),
                owner_id: actor.user_id.clone(),
                member_only: bot
                    .is_some_and(|bot| bot.conversation_mode == ConversationMode::Private),
            },
        }
    }

    pub(super) fn owned_by(&self, viewer: Viewer<'_>) -> bool {
        match (self, viewer) {
            (Self::Fixture, Viewer::Fixture) => true,
            (Self::Space { owner_id, .. }, Viewer::Member(_, actor)) => *owner_id == actor.user_id,
            _ => false,
        }
    }

    pub(super) fn with_visible_bot<T>(
        &self,
        viewer: Viewer<'_>,
        bot_id: &Id,
        archived: bool,
        use_bot: impl FnOnce(Option<&Bot>) -> Result<T, RpcError>,
    ) -> Result<T, RpcError> {
        match (self, viewer) {
            (Self::Fixture, Viewer::Fixture) => use_bot(None),
            (
                Self::Space {
                    space_id,
                    owner_id,
                    member_only,
                },
                Viewer::Member(store, actor),
            ) if *space_id == actor.space_id => store
                .with_routine_bot(actor, bot_id.as_str(), archived, |bot| {
                    if actor.user_id == *owner_id
                        || (!member_only && bot.conversation_mode == ConversationMode::Shared)
                    {
                        use_bot(Some(bot))
                    } else {
                        Err(routine_not_found())
                    }
                })
                .map_err(|_| routine_not_found())?,
            _ => Err(routine_not_found()),
        }
    }

    pub(super) fn visible(&self, viewer: Viewer<'_>, bot_id: &Id) -> bool {
        self.with_visible_bot(viewer, bot_id, false, |_| Ok(()))
            .is_ok()
    }

    pub(super) fn for_run(&self, viewer: Viewer<'_>, bot: Option<&Bot>) -> Self {
        if bot.is_some_and(|bot| bot.conversation_mode == ConversationMode::Private) {
            Self::for_new_routine(viewer, bot)
        } else {
            self.clone()
        }
    }
}

pub(super) struct MemoryRoutine {
    pub(super) data: Routine,
    pub(super) audience: Audience,
}

impl MemoryRoutine {
    pub(super) fn visible(&self, viewer: Viewer<'_>) -> bool {
        self.audience.visible(viewer, &self.data.bot_id)
    }
}
