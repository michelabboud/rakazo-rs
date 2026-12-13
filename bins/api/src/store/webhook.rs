use super::*;

#[derive(Debug)]
pub(crate) enum WebhookReadError {
    Access(StoreError),
    Unreadable,
}

impl From<StoreError> for WebhookReadError {
    fn from(error: StoreError) -> Self {
        Self::Access(error)
    }
}

impl InMemoryStore {
    pub(crate) fn with_webhook_encryption_key(mut self, key: Option<String>) -> Self {
        self.webhook_encryption_key = key;
        self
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
    ) -> Result<Option<String>, WebhookReadError> {
        self.ensure_actor_space(actor);
        let inner = self.lock();
        let record = member_bot_record(&inner, actor, bot_id, false)?;
        require_bot_creator(actor, &record.bot, "Forbidden")?;
        let Some(stored) = &record.webhook_secret else {
            return Ok(None);
        };
        match &self.webhook_encryption_key {
            Some(key) => rakazo_auth::secret_seal::open_secret(key, bot_id, stored)
                .map(Some)
                .map_err(|_| WebhookReadError::Unreadable),
            None => Ok(Some(stored.clone())),
        }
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
        self.save_webhook_secret(&mut inner, bot_id, &secret);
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
        self.save_webhook_secret(&mut inner, bot_id, &secret);
        Ok(secret)
    }

    fn save_webhook_secret(&self, inner: &mut Inner, bot_id: &str, secret: &str) {
        let record = inner.bots.get_mut(bot_id).expect("bot present");
        record.webhook_secret = Some(match &self.webhook_encryption_key {
            Some(key) => rakazo_auth::secret_seal::seal_secret(key, bot_id, secret),
            None => secret.to_owned(),
        });
        record.bot.webhook_configured = true;
        record.bot.updated_at = now_iso();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn configured_memory_webhook_keys_are_sealed() {
        let store =
            InMemoryStore::new().with_webhook_encryption_key(Some("fixture material".into()));
        let owner = Actor {
            user_id: id_of("owner"),
            space_id: id_of("workspace"),
            email: "owner@example.test".into(),
            is_deployment_owner: false,
        };
        let bot = store
            .create_bot(
                &owner,
                &CreateBotInput {
                    name: "Webhook".into(),
                    ..Default::default()
                },
            )
            .unwrap();
        let secret = "fixture key";
        store
            .ensure_webhook_secret(&owner, &bot.id, secret.into())
            .unwrap();
        assert!(
            store.lock().bots[&bot.id]
                .webhook_secret
                .as_deref()
                .is_some_and(|stored| stored != secret)
        );
        assert!(store.webhook_secret_of(&owner, &bot.id).unwrap().as_deref() == Some(secret));
        store.lock().bots.get_mut(&bot.id).unwrap().webhook_secret = Some("damaged key".into());
        assert!(matches!(
            store.webhook_secret_of(&owner, &bot.id),
            Err(WebhookReadError::Unreadable)
        ));
    }
}
