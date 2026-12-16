use super::*;

const ADDRESS_FOR_BOT: &str = r#"SELECT e.name FROM bot_email_addresses e
    JOIN bots b ON b.id = e."botId"
    WHERE b.id = $1 AND b."spaceId" = $2 AND b."userId" = $3 AND b."archivedAt" IS NULL"#;

impl PgBots2Store {
    pub async fn browser_egress_for_pg(
        &self,
        actor: &Actor,
        bot_id: &str,
    ) -> Result<(bool, Option<BrowserEgressSettings>), Bots2Err> {
        let mut tx = self.member_transaction(actor).await?;
        let bot = Self::bot_target(&mut tx, actor, bot_id, false, TargetLock::Share).await?;
        if !bot.try_get::<bool, _>("is_creator")? {
            return Ok((false, None));
        }
        let Some(value) = bot.try_get::<Option<Value>, _>("egress")? else {
            return Ok((false, None));
        };
        // The TypeScript clear operation can leave a consent revision without a route.
        if value.is_null()
            || value.as_object().is_some_and(|object| {
                object.len() == 1 && object.get("revision").is_some_and(Value::is_string)
            })
        {
            return Ok((false, None));
        }
        let setting: BrowserEgressSettings = serde_json::from_value(value)
            .map_err(|_| Bots2Err::Db("stored browser routing is invalid".into()))?;
        let paired: bool = sqlx::query_scalar(
            r#"SELECT EXISTS (SELECT 1 FROM user_devices WHERE id = $1
                 AND "userId" = $2 AND "revokedAt" IS NULL AND kind = 'computer')"#,
        )
        .bind(setting.device_id.as_str())
        .bind(actor.user_id.as_str())
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok((paired, paired.then_some(setting)))
    }

    pub async fn clear_browser_egress_pg(
        &self,
        actor: &Actor,
        bot_id: &str,
    ) -> Result<(), Bots2Err> {
        let mut tx = self.member_transaction(actor).await?;
        let bot = Self::bot_target(&mut tx, actor, bot_id, false, TargetLock::Update).await?;
        require_creator(&bot, BROWSER_ROUTING_FORBIDDEN)?;
        sqlx::query(
            r#"UPDATE bots SET "browserEgress" = jsonb_build_object('revision', gen_random_uuid()),
                   "updatedAt" = $3 WHERE id = $1 AND "spaceId" = $2"#,
        )
        .bind(bot_id)
        .bind(actor.space_id.as_str())
        .bind(Utc::now())
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    pub(in crate::rpc_bots2) async fn email_address_pg(
        &self,
        actor: &Actor,
        bot_id: &str,
    ) -> Result<Option<BotEmailAddress>, Bots2Err> {
        let mut tx = self.member_transaction(actor).await?;
        let bot = Self::bot_target(&mut tx, actor, bot_id, false, TargetLock::Share).await?;
        if !bot.try_get::<bool, _>("is_creator")? {
            return Ok(None);
        }
        let Some(domain) = self.inbound_email_domain.as_ref() else {
            return Ok(None);
        };
        let name: Option<String> = sqlx::query_scalar(ADDRESS_FOR_BOT)
            .bind(bot_id)
            .bind(actor.space_id.as_str())
            .bind(actor.user_id.as_str())
            .fetch_optional(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(Some(BotEmailAddress {
            domain: domain.clone(),
            address: name.map(|name| format!("{name}@{domain}")),
        }))
    }

    pub async fn email_addresses_for_pg(
        &self,
        actor: &Actor,
    ) -> Result<Option<BotEmailAddresses>, Bots2Err> {
        let mut tx = self.member_transaction(actor).await?;
        let Some(domain) = self.inbound_email_domain.as_ref() else {
            return Ok(None);
        };
        let rows = sqlx::query_as::<_, (String, String, String)>(
            r#"SELECT e.name, b.id, b.name FROM bot_email_addresses e
               JOIN bots b ON b.id = e."botId"
               WHERE b."spaceId" = $1 AND b."userId" = $2 AND b."archivedAt" IS NULL
               ORDER BY e.name"#,
        )
        .bind(actor.space_id.as_str())
        .bind(actor.user_id.as_str())
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        let addresses = rows
            .into_iter()
            .map(
                |(name, bot_id, bot_name)| rakazo_contracts::bots_email::BotEmailAddressEntry {
                    bot_id,
                    bot_name,
                    address: format!("{name}@{domain}"),
                },
            )
            .collect();
        Ok(Some(BotEmailAddresses {
            domain: domain.clone(),
            addresses,
        }))
    }

    pub async fn claim_email_address_pg(
        &self,
        actor: &Actor,
        bot_id: &str,
        raw_name: &str,
    ) -> Result<String, Bots2Err> {
        let name = parse_bot_email_name(raw_name)
            .map_err(|_| StoreError::BadRequest("That address isn't available".into()))?;
        let mut tx = self.member_transaction(actor).await?;
        let bot = Self::bot_target(&mut tx, actor, bot_id, false, TargetLock::Update).await?;
        require_creator(&bot, "Forbidden")?;
        let domain = self
            .inbound_email_domain
            .as_ref()
            .ok_or_else(|| StoreError::BadRequest(EMAIL_NOT_RECEIVED.into()))?;
        let existing: Option<String> = sqlx::query_scalar(ADDRESS_FOR_BOT)
            .bind(bot_id)
            .bind(actor.space_id.as_str())
            .bind(actor.user_id.as_str())
            .fetch_optional(&mut *tx)
            .await?;
        if let Some(existing) = existing {
            if existing != name {
                return Err(StoreError::Conflict("This bot already has an address.".into()).into());
            }
        } else {
            let inserted = sqlx::query(
                r#"INSERT INTO bot_email_addresses (name, "botId") VALUES ($1, $2)
                   ON CONFLICT (name) DO NOTHING"#,
            )
            .bind(&name)
            .bind(bot_id)
            .execute(&mut *tx)
            .await?;
            if inserted.rows_affected() == 0 {
                return Err(StoreError::Conflict(BOT_EMAIL_NAME_TAKEN.into()).into());
            }
            sqlx::query(r#"UPDATE bots SET "updatedAt" = $3 WHERE id = $1 AND "spaceId" = $2"#)
                .bind(bot_id)
                .bind(actor.space_id.as_str())
                .bind(Utc::now())
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(format!("{name}@{domain}"))
    }

    pub(in crate::rpc_bots2) async fn authorize_webhook_reveal(
        &self,
        actor: &Actor,
        bot_id: &str,
    ) -> Result<(), Bots2Err> {
        let mut tx = self.workspace_transaction(actor).await?;
        let bot = Self::bot_target(&mut tx, actor, bot_id, false, TargetLock::None).await?;
        require_creator(&bot, "Forbidden")?;
        tx.commit().await?;
        Ok(())
    }

    pub(in crate::rpc_bots2) async fn reveal_webhook_secret(
        &self,
        actor: &Actor,
        bot_id: &str,
    ) -> Result<String, RpcError> {
        self.load_and_audit_webhook(actor, bot_id)
            .await
            .map_err(|err| match err {
                Bots2Err::Store(StoreError::NotFound) => not_found_message("Resource not found"),
                other => bots2_error(other),
            })?
            .ok_or_else(|| not_found_message("Webhook key not found"))
    }

    async fn load_and_audit_webhook(
        &self,
        actor: &Actor,
        bot_id: &str,
    ) -> Result<Option<String>, Bots2Err> {
        let mut tx = self.member_transaction(actor).await?;
        let bot = Self::bot_target(&mut tx, actor, bot_id, false, TargetLock::Share).await?;
        require_creator(&bot, "Forbidden")?;
        let Some(secret_id) = bot.try_get::<Option<String>, _>("secret_id")? else {
            return Ok(None);
        };
        let stored: Option<String> = sqlx::query_scalar(
            r#"SELECT ciphertext FROM secrets WHERE id = $1 AND "userId" = $2
                         AND "spaceId" = $3 AND kind = 'webhook'"#,
        )
        .bind(&secret_id)
        .bind(actor.user_id.as_str())
        .bind(actor.space_id.as_str())
        .fetch_optional(&mut *tx)
        .await?;
        let Some(stored) = stored else {
            return Ok(None);
        };
        // The bot remains locked, so rotation cannot change the key during reveal.
        let secret = open_webhook_secret(self.encryption_key.as_deref(), &secret_id, stored)?;
        self.record_webhook_event(&mut tx, actor, bot_id, WebhookEvent::Revealed)
            .await?;
        tx.commit().await?;
        Ok(Some(secret))
    }

    async fn record_webhook_event(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        actor: &Actor,
        bot_id: &str,
        event: WebhookEvent,
    ) -> Result<(), Bots2Err> {
        // These tables only admit system writes under the runtime role.
        self.set_system_context(
            tx,
            "append webhook credential events",
            &["security_events", "audit_events"],
        )
        .await?;
        let metadata = event.metadata(bot_id);
        sqlx::query(
            r#"INSERT INTO security_events (id, type, "userId", "spaceId", metadata)
               VALUES ($1, $2, $3, $4, $5)"#,
        )
        .bind(crate::store_pg::unique_id("security"))
        .bind(event.event_type())
        .bind(actor.user_id.as_str())
        .bind(actor.space_id.as_str())
        .bind(&metadata)
        .execute(&mut **tx)
        .await?;
        let audit = sqlx::query(
            r#"INSERT INTO audit_events (id, "organizationId", "spaceId", "spaceName",
                   "actorType", "actorId", "actorLabel", action, "targetType", outcome, metadata)
               SELECT $1, s."organizationId", s.id, LEFT(s.name, 200),
                   'user', $2, LEFT(u.email, 200), $3, 'webhook', 'success', $4
               FROM spaces s LEFT JOIN "user" u ON u.id = $2 WHERE s.id = $5"#,
        )
        .bind(crate::store_pg::unique_id("audit"))
        .bind(actor.user_id.as_str())
        .bind(event.event_type())
        .bind(&metadata)
        .bind(actor.space_id.as_str())
        .execute(&mut **tx)
        .await?;
        if audit.rows_affected() != 1 {
            return Err(Bots2Err::Db("webhook audit space is unavailable".into()));
        }
        Ok(())
    }

    async fn store_webhook_secret(
        &self,
        actor: &Actor,
        bot_id: &str,
        replace: bool,
    ) -> Result<Option<String>, Bots2Err> {
        let mut tx = self.member_transaction(actor).await?;
        let bot = Self::bot_target(&mut tx, actor, bot_id, false, TargetLock::Update).await?;
        let existing: Option<String> = bot.try_get("secret_id")?;
        if existing.is_some() && !replace {
            tx.commit().await?;
            return Ok(None);
        }
        require_creator(
            &bot,
            if replace {
                "Forbidden"
            } else {
                WEBHOOK_CREATE_FORBIDDEN
            },
        )?;
        let secret = new_webhook_secret()?;
        let secret_id = self.new_id("secret");
        let ciphertext = match &self.encryption_key {
            Some(key) => rakazo_auth::secret_seal::seal_secret(key, &secret_id, &secret),
            None => secret.clone(),
        };
        let now = Utc::now();
        sqlx::query(
            r#"INSERT INTO secrets (id, "userId", "spaceId", kind, ciphertext, "createdAt")
               VALUES ($1, $2, $3, 'webhook', $4, $5)"#,
        )
        .bind(&secret_id)
        .bind(actor.user_id.as_str())
        .bind(actor.space_id.as_str())
        .bind(&ciphertext)
        .bind(now)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            r#"UPDATE bots SET "webhookSecretId" = $3, "updatedAt" = $4
               WHERE id = $1 AND "spaceId" = $2"#,
        )
        .bind(bot_id)
        .bind(actor.space_id.as_str())
        .bind(secret_id)
        .bind(now)
        .execute(&mut *tx)
        .await?;
        if let Some(old) = existing {
            sqlx::query(
                r#"DELETE FROM secrets WHERE id = $1 AND "spaceId" = $2
                   AND "userId" = $3 AND kind = 'webhook'"#,
            )
            .bind(old)
            .bind(actor.space_id.as_str())
            .bind(actor.user_id.as_str())
            .execute(&mut *tx)
            .await?;
        }
        // Creation records here (TS handler event); rotation does not:
        // bots.rotateWebhookSecret is in the audited table and the
        // call-events middleware writes its one row (ACC-1 trap).
        if !replace {
            self.record_webhook_event(&mut tx, actor, bot_id, WebhookEvent::Created)
                .await?;
        }
        tx.commit().await?;
        Ok(Some(secret))
    }

    pub async fn ensure_webhook_secret_pg(
        &self,
        actor: &Actor,
        bot_id: &str,
    ) -> Result<Option<String>, Bots2Err> {
        self.store_webhook_secret(actor, bot_id, false).await
    }

    pub async fn rotate_webhook_secret_pg(
        &self,
        actor: &Actor,
        bot_id: &str,
    ) -> Result<String, Bots2Err> {
        self.store_webhook_secret(actor, bot_id, true)
            .await?
            .ok_or_else(|| Bots2Err::Db("webhook rotation did not save a key".into()))
    }
}

fn open_webhook_secret(
    key: Option<&str>,
    secret_id: &str,
    stored: String,
) -> Result<String, Bots2Err> {
    // Recognize the plaintext formats written by either server in development.
    let plaintext = stored
        .strip_prefix("whsec_")
        .is_some_and(|suffix| !suffix.is_empty())
        || base64::Engine::decode(&base64::engine::general_purpose::URL_SAFE_NO_PAD, &stored)
            .is_ok_and(|buffer| buffer.len() == rakazo_auth::sessions::SESSION_TOKEN_BYTES);
    if plaintext {
        return Ok(stored);
    }
    let key = key.ok_or_else(|| Bots2Err::Db("webhook key encryption is unavailable".into()))?;
    rakazo_auth::secret_seal::open_secret(key, secret_id, &stored)
        .map_err(|_| Bots2Err::Db("stored webhook key could not be opened".into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opens_known_plaintext_formats_and_requires_encryption_for_sealed_keys() {
        let legacy = "whsec_fixture";
        assert!(
            open_webhook_secret(Some("fixture"), "key", legacy.into())
                .is_ok_and(|key| key == legacy)
        );
        let current = rakazo_auth::generate_session_token().unwrap();
        assert!(open_webhook_secret(None, "key", current.clone()).is_ok_and(|key| key == current));
        assert!(matches!(
            open_webhook_secret(None, "key", "v2:fixture".into()),
            Err(Bots2Err::Db(_)),
        ));
    }
}
