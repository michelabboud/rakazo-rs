use rakazo_contracts::{
    bots::BOT_NAME_MAX_LENGTH, bots_avatar::DEFAULT_NEW_BOT_AVATAR_SET, ids::ThinkingLevel,
    models::canonical_pi_provider_id,
};

use super::*;

const COPY_NAME_SUFFIX: &str = " copy";

#[derive(Clone, Copy)]
pub(crate) enum BotNameSource {
    Request,
    Copy,
}

impl BotNameSource {
    pub(crate) fn min_len(self) -> usize {
        match self {
            Self::Request => 1,
            Self::Copy => 0,
        }
    }
}

pub(crate) fn duplicate_input(source: &Bot) -> CreateBotInput {
    let label = rakazo_auth::display_name(Some(trim_import_field(&source.name)), "");
    let mut remaining = BOT_NAME_MAX_LENGTH - COPY_NAME_SUFFIX.len();
    let name: String = label
        .chars()
        .take_while(|c| {
            let Some(left) = remaining.checked_sub(c.len_utf16()) else {
                return false;
            };
            remaining = left;
            true
        })
        .collect();
    CreateBotInput {
        name: if name.is_empty() {
            name
        } else {
            format!("{name}{COPY_NAME_SUFFIX}")
        },
        description: source.description.clone(),
        instructions: source.instructions.clone(),
        notify_on_finish: source.notify_on_finish,
        daily_check_ins: Some(source.daily_check_ins.unwrap_or(true)),
        color: Some(source.color.clone()),
        computer_mode: Some(source.computer_mode),
        conversation_mode: Some(source.conversation_mode),
        ..CreateBotInput::default()
    }
}

#[derive(Default)]
pub(crate) struct DuplicateModelPin<'a> {
    pub provider: Option<&'a str>,
    pub model: Option<&'a str>,
    pub credential: Option<&'a str>,
    pub thinking: Option<ThinkingLevel>,
}

impl<'a> DuplicateModelPin<'a> {
    pub(crate) fn from_source(source: &'a Bot, locked: bool) -> Self {
        let allowlist = std::env::var("RAKAZO_MODEL_PROVIDER_ALLOWLIST").ok();
        Self::with_policy(source, locked, allowlist.as_deref())
    }

    fn with_policy(source: &'a Bot, locked: bool, allowlist: Option<&str>) -> Self {
        if locked {
            return Self::default();
        }
        let provider = source
            .model_provider
            .as_deref()
            .filter(|provider| !provider.is_empty() && provider_allowed(allowlist, provider));
        let model = provider.and(source.model_id.as_deref());
        // The id is a preference. Credential resolution still uses the runner's own account.
        let credential = model
            .filter(|model| !model.is_empty())
            .and(
                source
                    .model_credential_id
                    .as_ref()
                    .and_then(|id| id.as_deref()),
            )
            .filter(|id| !id.is_empty());
        Self {
            provider,
            model,
            credential,
            thinking: source.thinking_level,
        }
    }
}

fn provider_allowed(allowlist: Option<&str>, provider: &str) -> bool {
    let Some(raw) = allowlist else {
        return true;
    };
    let mut entries = raw
        .split(',')
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .peekable();
    entries.peek().is_none()
        || entries.any(|entry| {
            canonical_pi_provider_id(&entry.to_lowercase()) == canonical_pi_provider_id(provider)
        })
}

impl InMemoryStore {
    pub(crate) fn space_policy(&self, space_id: &str) -> SpacePolicy {
        self.lock()
            .policies
            .get(space_id)
            .cloned()
            .unwrap_or_else(SpacePolicy::no_policy)
    }

    pub(crate) fn set_space_policy(&self, space_id: &str, policy: SpacePolicy) {
        self.lock().policies.insert(space_id.to_owned(), policy);
    }

    pub fn duplicate_bot(&self, actor: &Actor, bot_id: &str) -> StoreResult<Bot> {
        self.ensure_actor_space(actor);
        let mut inner = self.lock();
        let source = Self::bot_for_actor(&mut inner, actor, bot_id, false)?;
        let locked = inner
            .policies
            .get(actor.space_id.as_str())
            .is_some_and(|p| p.model.is_some());
        let pin = DuplicateModelPin::from_source(&source, locked);
        let mut duplicate = Self::create_bot_locked(
            &mut inner,
            actor,
            &duplicate_input(&source),
            BotNameSource::Copy,
        )?;
        duplicate.reply_mode = source.reply_mode;
        duplicate.avatar_set = Some(source.avatar_set.unwrap_or(DEFAULT_NEW_BOT_AVATAR_SET));
        duplicate.avatar_set_pinned = Some(source.avatar_set_pinned.unwrap_or(false));
        duplicate.model_provider = pin.provider.map(str::to_owned);
        duplicate.model_id = pin.model.map(str::to_owned);
        duplicate.model_credential_id = pin.credential.map(|id| Some(id.to_owned()));
        duplicate.thinking_level = pin.thinking;
        duplicate.disabled_builtin_tools = source.disabled_builtin_tools;
        inner.bots.get_mut(&duplicate.id).expect("created bot").bot = duplicate.clone();

        let old_key = assignment_key(actor, bot_id);
        if let Some(assignments) = inner.mcp_assignments.get(&old_key).cloned() {
            let now = now_iso();
            let rows = assignments
                .into_iter()
                .map(|assignment| BotMcpServer {
                    id: id_of(&inner.next_id("mcp_assignment")),
                    bot_id: id_of(&duplicate.id),
                    created_at: now.clone(),
                    updated_at: now.clone(),
                    ..assignment
                })
                .collect();
            inner
                .mcp_assignments
                .insert(assignment_key(actor, &duplicate.id), rows);
        }
        Ok(duplicate)
    }

    pub(crate) fn replace_bot_mcp_assignments(
        &self,
        actor: &Actor,
        bot_id: &str,
        rows: Vec<BotMcpServer>,
    ) -> StoreResult<()> {
        let mut inner = self.lock();
        member_bot_record(&inner, actor, bot_id, false)?;
        inner
            .mcp_assignments
            .insert(assignment_key(actor, bot_id), rows);
        Ok(())
    }

    pub(crate) fn bot_mcp_assignments(
        &self,
        actor: &Actor,
        bot_id: Option<&str>,
    ) -> StoreResult<Vec<BotMcpServer>> {
        let inner = self.lock();
        if let Some(bot_id) = bot_id {
            member_bot_record(&inner, actor, bot_id, true)?;
            return Ok(inner
                .mcp_assignments
                .get(&assignment_key(actor, bot_id))
                .cloned()
                .unwrap_or_default());
        }
        if !inner.is_member(actor) {
            return not_found();
        }
        let mut rows: Vec<_> = inner
            .bots_in_space(actor.space_id.as_str(), false)
            .into_iter()
            .filter_map(|record| {
                inner
                    .mcp_assignments
                    .get(&assignment_key(actor, &record.bot.id))
            })
            .flatten()
            .cloned()
            .collect();
        rows.sort_by(|a, b| {
            a.created_at
                .cmp(&b.created_at)
                .then_with(|| a.id.cmp(&b.id))
        });
        Ok(rows)
    }
}

fn assignment_key(actor: &Actor, bot_id: &str) -> (String, String, String) {
    (
        actor.space_id.to_string(),
        actor.user_id.to_string(),
        bot_id.to_owned(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duplicate_pin_respects_allowlist_and_locked_model() {
        let store = InMemoryStore::new();
        let actor = Actor {
            space_id: id_of("space"),
            user_id: id_of("user"),
            email: "member@example.test".into(),
            is_deployment_owner: false,
        };
        let mut source = store
            .create_bot(
                &actor,
                &CreateBotInput {
                    name: "Fixture".into(),
                    ..Default::default()
                },
            )
            .unwrap();
        source.model_provider = Some("azure-openai-responses".into());
        source.model_id = Some("fixture-model".into());
        source.model_credential_id = Some(Some("fixture-credential".into()));
        source.thinking_level = Some(ThinkingLevel::High);

        let allowed = DuplicateModelPin::with_policy(&source, false, Some(" AZURE, openai "));
        assert_eq!(allowed.provider, Some("azure-openai-responses"));
        assert_eq!(allowed.model, Some("fixture-model"));
        assert_eq!(allowed.credential, Some("fixture-credential"));
        assert_eq!(allowed.thinking, source.thinking_level);

        let filtered = DuplicateModelPin::with_policy(&source, false, Some("openai"));
        assert!(
            filtered.provider.is_none()
                && filtered.model.is_none()
                && filtered.credential.is_none()
        );
        assert_eq!(filtered.thinking, source.thinking_level);

        let locked = DuplicateModelPin::with_policy(&source, true, None);
        assert!(
            locked.provider.is_none()
                && locked.model.is_none()
                && locked.credential.is_none()
                && locked.thinking.is_none()
        );

        source.model_id = None;
        let unpinned = DuplicateModelPin::with_policy(&source, false, None);
        assert!(unpinned.credential.is_none());
    }
}
