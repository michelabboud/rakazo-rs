//! Sending bot mail (MSG-19): the per-account allowance
//! reservation, the shared send core (record before
//! sending, delete the row when delivery fails), the
//! delete core, address claiming and the tool reads.
//! TS sources: `bot-email-sends.ts`,
//! `bot-mail-provider.ts` (send core), `bot-email-address.ts`.

use std::collections::HashSet;

use chrono::{NaiveDateTime, Utc};
use rakazo_adapters::mailer::{SharedMailer, TransactionalEmail};
use rakazo_contracts::bots_email::normalize_bot_email_recipient;
use rakazo_core::bot_mail::{
    BOT_EMAIL_SEND_RECIPIENTS_MAX, effective_thread_id, mail_subject, make_outbound_message_id,
    make_reply_to_address, parent_message_id, reply_references, sender_header, text_within_limits,
};
use sqlx::{PgPool, Row as _};

use crate::bot_mail::{BotMailRepository, MessageRow, new_row_id, random_hex};
use crate::error::{DbError, Result};
use crate::system_tx::{Isolation, begin as system_begin, lock_name};

/// The inbound domain from the environment (TS
/// `inboundEmailFromEnv`): `INBOUND_EMAIL_DOMAIN`,
/// falling back to the memory store's seam name.
pub fn inbound_domain() -> Option<String> {
    std::env::var("INBOUND_EMAIL_DOMAIN")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .or_else(|| {
            std::env::var("RAKAZO_INBOUND_EMAIL_DOMAIN")
                .ok()
                .filter(|value| !value.trim().is_empty())
        })
        .map(|value| value.trim().to_lowercase())
}

/// Why a reservation refused (TS `reserveBotEmailSend`
/// string outcomes).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReserveOutcome {
    Reserved,
    Disabled,
    Unverified,
    Recipient,
    TooMany,
    Limit,
}

impl ReserveOutcome {
    /// The send-core refusal text for this outcome.
    pub fn message(self) -> &'static str {
        match self {
            ReserveOutcome::Limit => {
                "Your account has reached its email allowance for the last 24 hours. Try again later."
            }
            ReserveOutcome::TooMany => {
                "This email has more recipients than your account's allowance. Send to fewer recipients."
            }
            ReserveOutcome::Disabled => "Email sending is paused for this account.",
            ReserveOutcome::Unverified => "Verify your account email before sending.",
            ReserveOutcome::Recipient => "This recipient isn't approved for this account.",
            ReserveOutcome::Reserved => "",
        }
    }

    /// The send-core error code name.
    pub fn code(self) -> &'static str {
        match self {
            ReserveOutcome::Limit => "limit",
            ReserveOutcome::TooMany => "too_many",
            ReserveOutcome::Disabled => "disabled",
            ReserveOutcome::Unverified => "unverified",
            ReserveOutcome::Recipient => "recipient",
            ReserveOutcome::Reserved => "",
        }
    }
}

/// Reserves allowance for one send (TS
/// `reserveBotEmailSend`): advisory lock per account,
/// the user row locked, checks in order, stale rows
/// pruned, the sum checked, one reservation row. The
/// row stays even when sending fails.
pub async fn reserve_bot_email_send(
    pool: &PgPool,
    user_id: &str,
    bot_id: &str,
    recipients: &[String],
    verified_reply_sender: Option<&str>,
    now: NaiveDateTime,
) -> Result<ReserveOutcome> {
    if recipients.is_empty() || recipients.len() > BOT_EMAIL_SEND_RECIPIENTS_MAX {
        return Err(DbError::Message(
            "Reserve between one and ten recipients".to_owned(),
        ));
    }
    let since = now - chrono::Duration::hours(24);
    let mut tx = system_begin(
        pool,
        "an owner's email sends across their Spaces",
        Isolation::ReadCommitted,
    )
    .await?;
    lock_name(&mut tx, &format!("bot-email-send:{user_id}")).await?;
    let owner = sqlx::query(
        r#"SELECT email, "emailVerified", "deactivatedAt", "botEmailDailyLimit",
                  "botEmailRepliesEnabled", "botEmailAllowedRecipients"
           FROM "user" WHERE id = $1 FOR NO KEY UPDATE"#,
    )
    .bind(user_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(owner) = owner else {
        tx.commit().await?;
        return Ok(ReserveOutcome::Disabled);
    };
    let deactivated: Option<NaiveDateTime> = owner.try_get("deactivatedAt").unwrap_or_default();
    let daily_limit: i32 = owner.try_get("botEmailDailyLimit").unwrap_or_default();
    if deactivated.is_some() || daily_limit <= 0 {
        tx.commit().await?;
        return Ok(ReserveOutcome::Disabled);
    }
    if !owner.try_get::<bool, _>("emailVerified").unwrap_or(false) {
        tx.commit().await?;
        return Ok(ReserveOutcome::Unverified);
    }
    let mut addresses: Vec<String> = vec![owner.try_get::<String, _>("email").unwrap_or_default()];
    let allowed_list: Vec<String> = owner
        .try_get("botEmailAllowedRecipients")
        .unwrap_or_default();
    addresses.extend(allowed_list);
    if owner
        .try_get::<bool, _>("botEmailRepliesEnabled")
        .unwrap_or(false)
        && let Some(sender) = verified_reply_sender
    {
        addresses.push(sender.to_owned());
    }
    let allowed: HashSet<String> = addresses
        .iter()
        .filter_map(|address| normalize_bot_email_recipient(address))
        .collect();
    let refused = recipients.iter().any(|address| {
        normalize_bot_email_recipient(address)
            .is_none_or(|normalized| !allowed.contains(&normalized))
    });
    if refused {
        tx.commit().await?;
        return Ok(ReserveOutcome::Recipient);
    }
    if recipients.len() as i64 > daily_limit as i64 {
        tx.commit().await?;
        return Ok(ReserveOutcome::TooMany);
    }
    sqlx::query(r#"DELETE FROM bot_email_sends WHERE "userId" = $1 AND "sentAt" < $2"#)
        .bind(user_id)
        .bind(since)
        .execute(&mut *tx)
        .await?;
    let total: i64 = sqlx::query_scalar(
        r#"SELECT COALESCE(SUM("recipientCount"), 0)::bigint FROM bot_email_sends WHERE "userId" = $1"#,
    )
    .bind(user_id)
    .fetch_one(&mut *tx)
    .await?;
    if total + recipients.len() as i64 > daily_limit as i64 {
        tx.commit().await?;
        return Ok(ReserveOutcome::Limit);
    }
    sqlx::query(
        r#"INSERT INTO bot_email_sends (id, "userId", "botId", "sentAt", "recipientCount")
           VALUES ($1,$2,$3,$4,$5)"#,
    )
    .bind(format!("bsend_{}", random_hex(10)))
    .bind(user_id)
    .bind(bot_id)
    .bind(now)
    .bind(recipients.len() as i32)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(ReserveOutcome::Reserved)
}

/// Why a send refused (TS `SendBotEmailErrorCode`).
#[derive(Clone, Debug)]
pub struct SendRefusal {
    pub code: &'static str,
    pub message: String,
    pub existing_id: Option<String>,
}

impl SendRefusal {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            existing_id: None,
        }
    }
}

/// A recorded send (TS `MailSendResult`).
#[derive(Clone, Debug)]
pub struct SentMail {
    pub id: String,
    pub thread_id: String,
    pub message_id: String,
    pub from: String,
    pub to: Vec<String>,
    pub cc: Vec<String>,
}

/// The send core's inputs (TS `sendBotEmailCore` input).
#[derive(Clone)]
pub struct SendBotEmailInput {
    pub space_id: String,
    pub user_id: String,
    pub bot_id: String,
    pub bot_space_id: String,
    pub bot_user_id: String,
    pub bot_name: String,
    pub to: Vec<String>,
    pub cc: Vec<String>,
    pub subject: Option<String>,
    pub text: String,
    pub in_reply_to_message_id: Option<String>,
    pub idempotency_key: Option<String>,
    pub secrets: Vec<String>,
}

impl BotMailRepository {
    /// The bot's address name, if claimed (TS
    /// `botEmailAddress.findUnique` by bot).
    pub async fn address_name(&self, bot_id: &str) -> Result<Option<String>> {
        let name: Option<String> =
            sqlx::query_scalar(r#"SELECT name FROM bot_email_addresses WHERE "botId" = $1"#)
                .bind(bot_id)
                .fetch_optional(self.pool())
                .await?;
        Ok(name)
    }

    /// The recorded row under an idempotency key, if
    /// any (TS `botId_key` lookup).
    pub async fn find_by_key(&self, bot_id: &str, key: &str) -> Result<Option<String>> {
        let id: Option<String> = sqlx::query_scalar(
            r#"SELECT id FROM bot_email_messages WHERE "botId" = $1 AND key = $2"#,
        )
        .bind(bot_id)
        .bind(key)
        .fetch_optional(self.pool())
        .await?;
        Ok(id)
    }

    /// Deletes one recorded row (TS send-failure cleanup).
    pub async fn delete_row(&self, row_id: &str) -> Result<()> {
        sqlx::query(r#"DELETE FROM bot_email_messages WHERE id = $1"#)
            .bind(row_id)
            .execute(self.pool())
            .await?;
        Ok(())
    }

    /// The shared send core (TS `sendBotEmailCore`):
    /// checks in order, reserve, record, deliver; a
    /// delivery failure deletes the recorded row.
    pub async fn send_bot_email(
        &self,
        provider: Option<&SharedMailer>,
        domain: Option<&str>,
        input: &SendBotEmailInput,
    ) -> Result<std::result::Result<SentMail, SendRefusal>> {
        let (Some(provider), Some(domain)) = (provider, domain) else {
            return Ok(Err(SendRefusal::new(
                "not_configured",
                "This server can't send email.",
            )));
        };
        if input.bot_space_id != input.space_id || input.bot_user_id != input.user_id {
            return Ok(Err(SendRefusal::new(
                "forbidden",
                "Only the bot's owner can do that.",
            )));
        }
        if input.to.is_empty() {
            return Ok(Err(SendRefusal::new(
                "invalid_recipients",
                "Name at least one recipient.",
            )));
        }
        if input.to.len() + input.cc.len() > BOT_EMAIL_SEND_RECIPIENTS_MAX {
            return Ok(Err(SendRefusal::new(
                "too_many_recipients",
                format!("Send to at most {BOT_EMAIL_SEND_RECIPIENTS_MAX} people at once."),
            )));
        }
        for address in input.to.iter().chain(input.cc.iter()) {
            if normalize_bot_email_recipient(address).is_none() {
                let shown = address.clone();
                return Ok(Err(SendRefusal::new(
                    "invalid_recipients",
                    format!("Invalid recipient: {shown}"),
                )));
            }
        }
        if !text_within_limits(&input.text) {
            return Ok(Err(SendRefusal::new(
                "text_too_long",
                "The email body is empty or exceeds the maximum length.",
            )));
        }
        let Some(address_name) = self.address_name(&input.bot_id).await? else {
            return Ok(Err(SendRefusal::new(
                "no_address",
                "You don't have an email address yet.",
            )));
        };
        let address = format!("{address_name}@{domain}");
        let original = match &input.in_reply_to_message_id {
            Some(message_id) => match self
                .message_for_reply(&input.space_id, &input.bot_id, message_id)
                .await?
            {
                Some(original) => Some(original),
                None => {
                    return Ok(Err(SendRefusal::new(
                        "reply_not_found",
                        "No email with that id in your inbox.",
                    )));
                }
            },
            None => None,
        };
        let subject = mail_subject(
            input.subject.as_deref(),
            original.as_ref().map(|o| o.subject.as_str()),
            &input.secrets,
        );
        if subject.is_empty() {
            return Ok(Err(SendRefusal::new(
                "missing_subject",
                "Give the email a subject.",
            )));
        }
        let references = match &original {
            Some(original) => reply_references(
                original.message_id.as_deref(),
                &original.references.clone().unwrap_or_default(),
            ),
            None => Vec::new(),
        };
        let parent = original.as_ref().and_then(|original| {
            parent_message_id(
                original.message_id.as_deref(),
                &original.references.clone().unwrap_or_default(),
            )
        });
        let row_id = new_row_id();
        let key = match &input.idempotency_key {
            Some(idempotency) => format!("sent:{idempotency}"),
            None => format!("sent:mail:{row_id}"),
        };
        if input.idempotency_key.is_some()
            && let Some(existing_id) = self.find_by_key(&input.bot_id, &key).await?
        {
            return Ok(Err(SendRefusal {
                code: "interrupted",
                message: "An earlier attempt to send this email was interrupted and may or may not have gone out. Tell your owner instead of sending it again.".to_owned(),
                existing_id: Some(existing_id),
            }));
        }
        let now = Utc::now().naive_utc();
        let verified_reply_sender = original.as_ref().and_then(|original| {
            let recent = original.received_at >= now - chrono::Duration::days(30);
            let own_domain = original
                .from_address
                .rsplit('@')
                .next()
                .is_some_and(|d| d.to_lowercase() == domain.to_lowercase());
            if original.verified && !original.sent && recent && !own_domain {
                Some(original.from_address.clone())
            } else {
                None
            }
        });
        let mut recipients: Vec<String> = input.to.clone();
        recipients.extend(input.cc.iter().cloned());
        let reserved = reserve_bot_email_send(
            self.pool(),
            &input.bot_user_id,
            &input.bot_id,
            &recipients,
            verified_reply_sender.as_deref(),
            now,
        )
        .await?;
        if reserved != ReserveOutcome::Reserved {
            return Ok(Err(SendRefusal::new(reserved.code(), reserved.message())));
        }
        let thread_id = match &original {
            Some(original) => effective_thread_id(&original.id, original.thread_id.as_deref()),
            None => row_id.clone(),
        };
        let outbound_message_id = make_outbound_message_id(&row_id, domain);
        let reply_to = make_reply_to_address(&address_name, &thread_id, domain);
        self.record_sent(
            &row_id,
            &input.bot_space_id,
            &input.bot_id,
            &address,
            &input.bot_name,
            &input.to,
            &input.cc,
            &subject,
            &input.text,
            Some(&thread_id),
            &outbound_message_id,
            &references,
            &key,
        )
        .await?;
        let mut headers = std::collections::BTreeMap::new();
        headers.insert("Message-ID".to_owned(), outbound_message_id.clone());
        if let Some(parent) = &parent {
            headers.insert("In-Reply-To".to_owned(), parent.clone());
            headers.insert("References".to_owned(), references.join(" "));
        }
        let email = TransactionalEmail {
            to: input.to.clone(),
            from: Some(sender_header(&input.bot_name, &address)),
            cc: input.cc.clone(),
            reply_to: Some(reply_to),
            subject,
            text: input.text.clone(),
            html: None,
            headers,
        };
        if let Err(error) = provider.send(email).await {
            if let Err(delete_error) = self.delete_row(&row_id).await {
                tracing::warn!(error = %delete_error, "unsent bot email row not deleted");
            }
            return Ok(Err(SendRefusal::new(
                "send_failed",
                format!("Sending failed ({error}). It most likely did not go out."),
            )));
        }
        Ok(Ok(SentMail {
            id: row_id,
            thread_id,
            message_id: outbound_message_id,
            from: address,
            to: input.to.clone(),
            cc: input.cc.clone(),
        }))
    }

    /// Deletes received mail of this bot by id (TS
    /// `deleteBotEmailMessagesCore`); sent rows stay.
    pub async fn delete_received(&self, bot_id: &str, ids: &[String]) -> Result<i64> {
        let unique: Vec<String> = ids
            .iter()
            .cloned()
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        if unique.is_empty() {
            return Ok(0);
        }
        let done = sqlx::query(
            r#"DELETE FROM bot_email_messages
               WHERE id = ANY($1) AND "botId" = $2 AND NOT sent"#,
        )
        .bind(&unique)
        .bind(bot_id)
        .execute(self.pool())
        .await?;
        Ok(done.rows_affected() as i64)
    }

    /// One opened message of this bot by id (tool read).
    pub async fn message_by_id(
        &self,
        space_id: &str,
        bot_id: &str,
        message_id: &str,
    ) -> Result<Option<MessageRow>> {
        let row = sqlx::query(
            r#"SELECT id, "botId", "threadId", "messageId", "references",
                      "fromAddress", "fromName", "to", cc, subject, text, sent,
                      verified, "readAt", "archivedAt", "receivedAt", attachments
               FROM bot_email_messages
               WHERE id = $1 AND "botId" = $2"#,
        )
        .bind(message_id)
        .bind(bot_id)
        .fetch_optional(self.pool())
        .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let id: String = row.try_get("id").unwrap_or_default();
        let label_ids = self.labels_for_ids(std::slice::from_ref(&id)).await?;
        let mut message =
            MessageRow::from_row(&row, label_ids.get(&id).cloned().unwrap_or_default());
        self.open(&mut message, space_id)?;
        Ok(Some(message))
    }

    async fn labels_for_ids(
        &self,
        message_ids: &[String],
    ) -> Result<std::collections::HashMap<String, Vec<String>>> {
        use sqlx::Row as _;
        if message_ids.is_empty() {
            return Ok(std::collections::HashMap::new());
        }
        let rows = sqlx::query(
            r#"SELECT "messageId", "labelId" FROM bot_email_message_labels
               WHERE "messageId" = ANY($1)"#,
        )
        .bind(message_ids)
        .fetch_all(self.pool())
        .await?;
        let mut by_message: std::collections::HashMap<String, Vec<String>> =
            std::collections::HashMap::new();
        for row in &rows {
            if let (Ok(message), Ok(label)) = (
                row.try_get::<String, _>("messageId"),
                row.try_get::<String, _>("labelId"),
            ) {
                by_message.entry(message).or_default().push(label);
            }
        }
        Ok(by_message)
    }
}

/// One `read_email` list scan (TS `list()` in
/// run-tools-email): candidates newest- or oldest-first
/// by `since`, literal-checked when the plan requires.
#[derive(Clone, Debug, Default)]
pub struct MailScanFilter {
    pub since: Option<NaiveDateTime>,
    pub before: Option<NaiveDateTime>,
    pub sent: Option<bool>,
    pub checked_after: Option<NaiveDateTime>,
}

/// What one scan found: the matching rows (already
/// limited by the caller when the plan checks) and the
/// last candidate's time (the `checkedTo` advance).
pub struct MailScan {
    pub matches: Vec<MessageRow>,
    pub last_candidate_at: Option<NaiveDateTime>,
}

/// One `scan_mail` call (the scan inputs bundled).
pub struct MailScanRequest<'a> {
    pub space_id: &'a str,
    pub bot_id: &'a str,
    pub filter: &'a MailScanFilter,
    pub asc: bool,
    pub take: i64,
    pub plan: Option<&'a crate::bot_mail::SearchPlan>,
    pub query: Option<&'a str>,
}

impl BotMailRepository {
    /// Scans one bot's mail for `read_email` (TS
    /// `list()`): `take` bounds candidates when the
    /// plan checks, else rows.
    pub async fn scan_mail(&self, request: &MailScanRequest<'_>) -> Result<MailScan> {
        let (space_id, bot_id, filter, asc, take, plan, query) = (
            request.space_id,
            request.bot_id,
            request.filter,
            request.asc,
            request.take,
            request.plan,
            request.query,
        );
        let mut sql = String::from(
            r#"SELECT id, "botId", "threadId", "messageId", "references",
                      "fromAddress", "fromName", "to", cc, subject, text, sent,
                      verified, "readAt", "archivedAt", "receivedAt", attachments
               FROM bot_email_messages
               WHERE "spaceId" = $1 AND "botId" = $2"#,
        );
        let mut next = 3usize;
        if let Some(sent) = filter.sent {
            sql.push_str(&format!(" AND sent = ${next}"));
            next += 1;
            let _ = sent;
        }
        if filter.since.is_some() {
            sql.push_str(&format!(r#" AND "receivedAt" > ${next}"#));
            next += 1;
        }
        if filter.before.is_some() {
            sql.push_str(&format!(r#" AND "receivedAt" < ${next}"#));
            next += 1;
        }
        if filter.checked_after.is_some() {
            sql.push_str(&format!(r#" AND "receivedAt" > ${next}"#));
            next += 1;
        }
        let like_param = next;
        match plan {
            None | Some(crate::bot_mail::SearchPlan::PostCheckOnly) => {}
            Some(crate::bot_mail::SearchPlan::PlaintextOnly) => {
                sql.push_str(&format!(
                    r#" AND ("fromAddress" ILIKE ${like_param} ESCAPE '\' OR "fromName" ILIKE ${like_param} ESCAPE '\' OR subject ILIKE ${like_param} ESCAPE '\' OR text ILIKE ${like_param} ESCAPE '\')"#
                ));
                next += 1;
            }
            Some(crate::bot_mail::SearchPlan::TokenSets(sets)) => {
                let mut clause = String::new();
                let mut param = next + 1;
                for (index, _) in sets.iter().enumerate() {
                    if index > 0 {
                        clause.push_str(" OR ");
                    }
                    clause.push_str(&format!(r#""searchTokens" @> ${param}"#));
                    param += 1;
                }
                sql.push_str(&format!(
                    r#" AND (({clause}) OR "fromAddress" ILIKE ${like_param} ESCAPE '\' OR "fromName" ILIKE ${like_param} ESCAPE '\' OR subject ILIKE ${like_param} ESCAPE '\' OR text ILIKE ${like_param} ESCAPE '\')"#
                ));
                next = param;
            }
        }
        sql.push_str(&format!(
            r#" ORDER BY "receivedAt" {}, id {} LIMIT ${next}"#,
            if asc { "ASC" } else { "DESC" },
            if asc { "ASC" } else { "DESC" },
        ));
        let mut select = sqlx::query(sqlx::AssertSqlSafe(sql.as_str()))
            .bind(space_id)
            .bind(bot_id);
        if let Some(sent) = filter.sent {
            select = select.bind(sent);
        }
        if let Some(since) = filter.since {
            select = select.bind(since);
        }
        if let Some(before) = filter.before {
            select = select.bind(before);
        }
        if let Some(checked) = filter.checked_after {
            select = select.bind(checked);
        }
        if let Some(query) = query
            && matches!(
                plan,
                Some(crate::bot_mail::SearchPlan::PlaintextOnly)
                    | Some(crate::bot_mail::SearchPlan::TokenSets(_))
            )
        {
            let like = format!(
                "%{}%",
                rakazo_core::search_match::escape_search_wildcards(query)
            );
            select = select.bind(like);
        }
        if let Some(crate::bot_mail::SearchPlan::TokenSets(sets)) = plan {
            for set in sets {
                select = select.bind(set);
            }
        }
        let rows = select.bind(take).fetch_all(self.pool()).await?;
        let check = matches!(
            plan,
            Some(crate::bot_mail::SearchPlan::PostCheckOnly)
                | Some(crate::bot_mail::SearchPlan::TokenSets(_))
        );
        let mut matches = Vec::with_capacity(rows.len());
        let mut last_candidate_at = None;
        for row in &rows {
            let mut message = MessageRow::from_row(row, Vec::new());
            last_candidate_at = Some(message.received_at);
            if !check {
                matches.push(message);
                continue;
            }
            self.open(&mut message, space_id)?;
            if rakazo_core::search_match::matches_search_query(
                query.unwrap_or_default(),
                &[
                    &message.from_address,
                    &message.from_name,
                    &message.subject,
                    &message.text,
                ],
            ) {
                matches.push(message);
            }
        }
        Ok(MailScan {
            matches,
            last_candidate_at,
        })
    }
}

/// How `claim_bot_email_name` ended (TS return).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClaimOutcome {
    Claimed,
    Taken,
    HasAnother(Option<String>),
}

/// Gives a bot its permanent name (TS
/// `claimBotEmailName`): the same name again is fine,
/// a name is never reissued.
pub async fn claim_bot_email_name(pool: &PgPool, bot_id: &str, name: &str) -> Result<ClaimOutcome> {
    let existing: Option<String> =
        sqlx::query_scalar(r#"SELECT name FROM bot_email_addresses WHERE "botId" = $1"#)
            .bind(bot_id)
            .fetch_optional(pool)
            .await?;
    if let Some(existing) = existing {
        return Ok(if existing == name {
            ClaimOutcome::Claimed
        } else {
            ClaimOutcome::HasAnother(Some(existing))
        });
    }
    let inserted = sqlx::query(
        r#"INSERT INTO bot_email_addresses (name, "botId") VALUES ($1, $2)
           ON CONFLICT (name) DO NOTHING"#,
    )
    .bind(name)
    .bind(bot_id)
    .execute(pool)
    .await?;
    if inserted.rows_affected() == 1 {
        return Ok(ClaimOutcome::Claimed);
    }
    let current: Option<String> =
        sqlx::query_scalar(r#"SELECT name FROM bot_email_addresses WHERE "botId" = $1"#)
            .bind(bot_id)
            .fetch_optional(pool)
            .await?;
    Ok(match current {
        Some(current) if current == name => ClaimOutcome::Claimed,
        Some(current) => ClaimOutcome::HasAnother(Some(current)),
        None => ClaimOutcome::Taken,
    })
}
