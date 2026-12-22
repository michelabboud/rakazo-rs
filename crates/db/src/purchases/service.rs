//! The purchase tools' service (BIL-17 B/C/V/S):
//! validate, count, ask the wallet, record the row,
//! answer the view, and save statuses the bot saw.
//! No transaction is open while the wallet is asked.

use std::sync::Arc;

use chrono::{DateTime, Utc};
use serde_json::{Value, json};

use rakazo_core::billing::{over_limit_text, unchecked_text};
use rakazo_core::payment_wallet::{
    PurchaseCredential, PurchaseCredentialKind, PurchaseRequest, PurchaseSnapshot,
    WalletCredential, WalletError, WalletProvider,
};

use crate::billing::spending::{
    PaymentInput, RefusalKind, record_payment, release_payment, release_unpaid,
};
use crate::payment_wallets::WalletActor;
use crate::secrets::saved_in;

use super::rows::{
    PurchaseInsert, find_bot_purchase, insert_purchase, load_by_operation_key,
    record_seen_status_row,
};
use super::{
    CREATE_TIMEOUT_MS, DISCONNECTED_TEXT, FETCH_TIMEOUT_MS, NOT_CONFIGURED, PENDING_STATUSES,
    PURCHASE_POLL_MS, PurchaseAnswer, PurchaseError, PurchaseRow, PurchaseRun, PurchaseService,
    Result, purchase_view,
};

/// The parsed `request_purchase` input (B1).
#[derive(Clone, Debug, PartialEq)]
pub struct PurchaseRequestInput {
    pub merchant_name: String,
    pub merchant_url: String,
    pub merchant_account_id: Option<String>,
    pub amount: i64,
    pub currency: String,
    pub reason: String,
}

fn zod_type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn string_field(
    object: &serde_json::Map<String, Value>,
    field: &str,
    issues: &mut Vec<String>,
) -> Option<String> {
    match object.get(field) {
        None => {
            issues.push(format!("{field}: Required"));
            None
        }
        Some(Value::String(text)) => Some(text.trim().to_owned()),
        Some(other) => {
            issues.push(format!(
                "{field}: Expected string, received {}",
                zod_type_name(other)
            ));
            None
        }
    }
}

fn valid_https_page_url(text: &str) -> std::result::Result<(), &'static str> {
    let url = text.trim();
    if url.chars().count() > 2048 {
        return Err("String must contain at most 2048 character(s)");
    }
    let Some(rest) = url.strip_prefix("https://") else {
        return if url.contains("://") {
            Err("Use the HTTPS page the purchase is made on")
        } else {
            Err("Invalid url")
        };
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    if authority.is_empty() || authority.contains('@') || url.chars().any(char::is_whitespace) {
        return Err("Use the HTTPS page the purchase is made on");
    }
    Ok(())
}

/// The host of a validated merchant URL (the spending
/// count's `site`).
pub fn url_host(url: &str) -> String {
    let rest = url
        .trim()
        .strip_prefix("https://")
        .unwrap_or(url.trim());
    rest.split(['/', '?', '#']).next().unwrap_or(rest).to_owned()
}

/// Validate `request_purchase` input (B1), returning
/// the joined `path: message; …` text on failure.
pub fn parse_purchase_request(args: &Value) -> std::result::Result<PurchaseRequestInput, String> {
    let Some(object) = args.as_object() else {
        return Err(format!("Expected object, received {}", zod_type_name(args)));
    };
    let mut issues: Vec<String> = Vec::new();

    let merchant_name = string_field(object, "merchantName", &mut issues).and_then(|text| {
        if text.is_empty() {
            issues.push("merchantName: String must contain at least 1 character(s)".to_owned());
            None
        } else if text.chars().count() > 200 {
            issues.push("merchantName: String must contain at most 200 character(s)".to_owned());
            None
        } else {
            Some(text)
        }
    });

    let merchant_url = string_field(object, "merchantUrl", &mut issues).and_then(|text| {
        match valid_https_page_url(&text) {
            Ok(()) => Some(text),
            Err(message) => {
                issues.push(format!("merchantUrl: {message}"));
                None
            }
        }
    });

    let merchant_account_id = match object.get("merchantAccountId") {
        None => None,
        Some(Value::String(text)) => {
            let trimmed = text.trim();
            let ok = !trimmed.is_empty()
                && trimmed.len() <= 128
                && trimmed
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_');
            if ok {
                Some(trimmed.to_owned())
            } else {
                issues.push(
                    "merchantAccountId: Use the merchantAccountId the page snapshot shows"
                        .to_owned(),
                );
                None
            }
        }
        Some(other) => {
            issues.push(format!(
                "merchantAccountId: Expected string, received {}",
                zod_type_name(other)
            ));
            None
        }
    };

    let amount = match object.get("amount") {
        None => {
            issues.push("amount: Required".to_owned());
            None
        }
        Some(Value::Number(number)) => {
            let value = number.as_f64().unwrap_or(f64::NAN);
            if value.fract() != 0.0 {
                issues.push("amount: Expected integer, received float".to_owned());
                None
            } else if value <= 0.0 {
                issues.push("amount: Number must be greater than 0".to_owned());
                None
            } else if value > 100_000_000.0 {
                issues.push(
                    "amount: Number must be less than or equal to 100000000".to_owned(),
                );
                None
            } else {
                Some(value as i64)
            }
        }
        Some(other) => {
            issues.push(format!(
                "amount: Expected number, received {}",
                zod_type_name(other)
            ));
            None
        }
    };

    let currency = string_field(object, "currency", &mut issues).and_then(|text| {
        let ok = text.len() == 3 && text.chars().all(|c| c.is_ascii_alphabetic());
        if ok {
            Some(text.to_lowercase())
        } else {
            issues.push("currency: Use a three-letter currency code".to_owned());
            None
        }
    });

    let reason = string_field(object, "reason", &mut issues).and_then(|text| {
        let len = text.chars().count();
        if len < 100 {
            issues.push(
                "reason: String must contain at least 100 character(s)".to_owned(),
            );
            None
        } else if len > 1000 {
            issues.push("reason: String must contain at most 1000 character(s)".to_owned());
            None
        } else {
            Some(text)
        }
    });

    let known = ["merchantName", "merchantUrl", "merchantAccountId", "amount", "currency", "reason"];
    let unknown: Vec<String> = object
        .keys()
        .filter(|key| !known.contains(&key.as_str()))
        .cloned()
        .collect();
    if !unknown.is_empty() {
        let quoted: Vec<String> = unknown.iter().map(|k| format!("'{k}'")).collect();
        issues.push(format!(
            "Unrecognized key(s) in object: {}",
            quoted.join(", ")
        ));
    }

    if !issues.is_empty() {
        return Err(issues.join("; "));
    }
    Ok(PurchaseRequestInput {
        merchant_name: merchant_name.unwrap(),
        merchant_url: merchant_url.unwrap(),
        merchant_account_id,
        amount: amount.unwrap(),
        currency: currency.unwrap(),
        reason: reason.unwrap(),
    })
}

/// Map a wallet failure the TS way (providerError):
/// disconnected and rejected become answers, anything
/// else is an error of the tool.
pub(crate) fn answer_provider_error(
    error: crate::payment_wallets::WalletServiceError,
) -> std::result::Result<PurchaseAnswer, PurchaseError> {
    use crate::payment_wallets::WalletServiceError as ServiceError;
    match error {
        ServiceError::Disconnected => Ok(PurchaseAnswer::ErrorText(DISCONNECTED_TEXT.to_owned())),
        ServiceError::Rejected(message) => Ok(PurchaseAnswer::ErrorText(message)),
        ServiceError::ProviderFailed(kind) => Err(PurchaseError::ProviderFailed(kind)),
        ServiceError::SecretUnavailable => Err(PurchaseError::SecretUnavailable),
        ServiceError::Db(error) => Err(PurchaseError::Db(error)),
        ServiceError::NoProvider => Ok(PurchaseAnswer::ErrorText(NOT_CONFIGURED.to_owned())),
    }
}

/// Enqueue the next poll; a queue failure only logs
/// (the sweep repairs it).
pub async fn enqueue_purchase_poll(
    service: &PurchaseService,
    purchase_id: &str,
    available_at: Option<DateTime<Utc>>,
) {
    let job = crate::queue::Job {
        name: "purchase.poll".to_owned(),
        payload: json!({ "purchaseId": purchase_id }),
        queue_name: None,
        available_at,
        max_attempts: None,
        replace_key: Some(format!("purchase.poll:{purchase_id}")),
    };
    if let Err(error) = service.queue.enqueue(&job).await {
        tracing::warn!("purchase poll deferred to reconciliation: {error}");
    }
}

fn owned_replay(
    row: &PurchaseRow,
    run: &PurchaseRun,
) -> std::result::Result<PurchaseRow, PurchaseError> {
    if row.space_id != run.space_id || row.user_id != run.user_id {
        return Err(PurchaseError::Internal(
            "Purchase operation scope changed".to_owned(),
        ));
    }
    Ok(row.clone())
}

fn wallet_supports(provider: &dyn WalletProvider, kind: PurchaseCredentialKind) -> bool {
    provider.credentials().contains(&kind)
}

async fn with_timeout<T>(
    future: rakazo_core::payment_wallet::WalletFuture<'_, T>,
    timeout_ms: u64,
) -> std::result::Result<T, WalletError> {
    crate::payment_wallets::with_provider_timeout(future, timeout_ms).await
}

impl PurchaseService {
    /// Load a purchase's live status from the wallet.
    pub async fn fetch_purchase(
        &self,
        provider: &Arc<dyn WalletProvider>,
        row: &PurchaseRow,
    ) -> std::result::Result<PurchaseSnapshot, crate::payment_wallets::WalletServiceError> {
        use crate::payment_wallets::PaymentWalletService;
        let wallet = PaymentWalletService::new(
            self.pool.clone(),
            self.secrets.clone(),
            Some(provider.clone()),
        );
        let remote_id = row.remote_id.clone();
        wallet
            .with_wallet_credential(
                &WalletActor {
                    user_id: row.user_id.clone(),
                    space_id: row.space_id.clone(),
                },
                |credential| async move {
                    with_wallet_timeout(provider.get_purchase(&credential, &remote_id)).await
                },
            )
            .await
    }

    /// Ask the wallet to create a purchase (C1-C6).
    /// `payment_challenge`/`request_ciphertext` ride
    /// along for the paid-request tool (BIL-18).
    #[allow(clippy::too_many_arguments)]
    pub async fn create_purchase(
        &self,
        run: &PurchaseRun,
        operation_key: &str,
        credential: PurchaseCredential,
        amount: i64,
        currency: &str,
        reason: &str,
        merchant_name: &str,
        merchant_url: &str,
        payment_challenge: Option<String>,
        request_ciphertext: Option<String>,
    ) -> Result<PurchaseAnswer> {
        let Some(provider) = self.provider.clone() else {
            return Ok(PurchaseAnswer::ErrorText(NOT_CONFIGURED.to_owned()));
        };
        if let Some(existing) = load_by_operation_key(&self.pool, operation_key).await? {
            let row = owned_replay(&existing, run)?;
            return Ok(PurchaseAnswer::View(purchase_view(&row, None)));
        }
        // Counted against the spending limit before
        // the wallet owner is asked, so two requests
        // waiting at once cannot both fit.
        let refusal = record_payment(
            &self.pool,
            &PaymentInput {
                operation_key: operation_key.to_owned(),
                user_id: run.user_id.clone(),
                space_id: run.space_id.clone(),
                bot_id: run.bot_id.clone(),
                thread_id: run.thread_id.clone(),
                site: url_host(merchant_url),
                amount: Some(amount),
                currency: Some(currency.to_owned()),
            },
            None,
        )
        .await?;
        if let Some(refusal) = refusal {
            let text = match refusal.kind {
                RefusalKind::Unchecked => unchecked_text(refusal.limit.currency),
                RefusalKind::OverLimit => over_limit_text(
                    refusal.limit.amount,
                    refusal.limit.period,
                    refusal.limit.currency,
                    refusal.spent,
                ),
            };
            return Ok(PurchaseAnswer::ErrorText(text));
        }
        let request = PurchaseRequest {
            credential: credential.clone(),
            amount,
            currency: currency.to_owned(),
            reason: reason.to_owned(),
            idempotency_key: operation_key.to_owned(),
        };
        let wallet = crate::payment_wallets::PaymentWalletService::new(
            self.pool.clone(),
            self.secrets.clone(),
            Some(provider.clone()),
        );
        let provider_for_call = provider.clone();
        let snapshot = wallet
            .with_wallet_credential(
                &WalletActor {
                    user_id: run.user_id.clone(),
                    space_id: run.space_id.clone(),
                },
                |wallet_credential: WalletCredential| async move {
                    with_timeout(
                        provider_for_call.create_purchase(&wallet_credential, &request),
                        CREATE_TIMEOUT_MS,
                    )
                    .await
                },
            )
            .await;
        let snapshot = match snapshot {
            Ok(snapshot) => snapshot,
            Err(error) => {
                // Only a wallet that turned the request
                // down is known to hold nothing for it;
                // after any other failure the purchase
                // may exist, so it keeps counting.
                if matches!(
                    error,
                    crate::payment_wallets::WalletServiceError::Disconnected
                        | crate::payment_wallets::WalletServiceError::Rejected(_)
                ) {
                    release_payment(&self.pool, operation_key).await?;
                }
                return answer_provider_error(error);
            }
        };
        release_unpaid(&self.pool, operation_key, snapshot.status.as_str()).await?;
        let pending = PENDING_STATUSES.contains(&snapshot.status.as_str());
        let thread_generation: i32 = sqlx::query_scalar(
            r#"SELECT "historyCompactionGeneration" FROM threads WHERE id = $1"#,
        )
        .bind(&run.thread_id)
        .fetch_one(&self.pool)
        .await?;
        let next_poll_at = pending.then(|| Utc::now() + chrono::Duration::milliseconds(PURCHASE_POLL_MS));
        let purchase_id = rakazo_auth::generate_session_token()
            .map_err(|_| PurchaseError::SecretUnavailable)?;
        let saved = {
            let mut tx = self.pool.begin().await?;
            insert_purchase(
                &mut tx,
                &PurchaseInsert {
                    id: &purchase_id,
                    operation_key,
                    space_id: &run.space_id,
                    user_id: &run.user_id,
                    bot_id: &run.bot_id,
                    thread_id: &run.thread_id,
                    thread_generation,
                    provider: provider.id(),
                    remote_id: &snapshot.id,
                    credential_type: credential.kind().as_str(),
                    merchant_name,
                    merchant_url,
                    merchant_account_id: match &credential {
                        PurchaseCredential::PayToken {
                            merchant_account_id,
                        } => Some(merchant_account_id.as_str()),
                        _ => None,
                    },
                    payment_challenge: payment_challenge.as_deref(),
                    request_ciphertext: request_ciphertext.as_deref(),
                    amount,
                    currency,
                    status: snapshot.status.as_str(),
                    approval_url: snapshot.approval_url.as_deref(),
                    next_poll_at,
                    woken_status: snapshot.status.as_str(),
                },
            )
            .await?;
            let row = super::rows::load_by_operation_key_tx(&mut tx, operation_key)
                .await?
                .ok_or_else(|| PurchaseError::Internal("purchase row missing".to_owned()))?;
            if let (Some(want), Some(have)) = (&request_ciphertext, &row.request_ciphertext)
                && want == have
            {
                saved_in(&mut tx, &self.secrets, want).await?;
            }
            tx.commit().await?;
            row
        };
        let row = owned_replay(&saved, run)?;
        if row.next_poll_at.is_some() {
            enqueue_purchase_poll(self, &row.id, row.next_poll_at).await;
        }
        Ok(PurchaseAnswer::View(purchase_view(&row, snapshot.card.as_ref())))
    }

    /// `request_purchase` (B1-B3, C1-C6).
    pub async fn request_purchase(
        &self,
        run: &PurchaseRun,
        operation_key: &str,
        args: &Value,
    ) -> Result<PurchaseAnswer> {
        let Some(provider) = self.provider.clone() else {
            return Ok(PurchaseAnswer::ErrorText(NOT_CONFIGURED.to_owned()));
        };
        let parsed = match parse_purchase_request(args) {
            Ok(parsed) => parsed,
            Err(text) => return Ok(PurchaseAnswer::ErrorText(text)),
        };
        let credential = match &parsed.merchant_account_id {
            Some(account) => PurchaseCredential::PayToken {
                merchant_account_id: account.clone(),
            },
            None => PurchaseCredential::Card {
                merchant_name: parsed.merchant_name.clone(),
                merchant_url: parsed.merchant_url.clone(),
            },
        };
        if !wallet_supports(&*provider, credential.kind()) {
            return Ok(PurchaseAnswer::ErrorText(
                "The user's wallet can't pay with a pay token. Use the card instead.".to_owned(),
            ));
        }
        self.create_purchase(
            run,
            operation_key,
            credential,
            parsed.amount,
            &parsed.currency,
            &parsed.reason,
            &parsed.merchant_name,
            &parsed.merchant_url,
            None,
            None,
        )
        .await
    }

    /// `purchase_status` (S1/S2).
    pub async fn purchase_status(
        &self,
        run: &PurchaseRun,
        args: &Value,
    ) -> Result<PurchaseAnswer> {
        let Some(provider) = self.provider.clone() else {
            return Ok(PurchaseAnswer::ErrorText(NOT_CONFIGURED.to_owned()));
        };
        let id = args
            .as_object()
            .and_then(|o| o.get("id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|t| !t.is_empty() && t.chars().count() <= 100);
        let Some(id) = id else {
            return Ok(PurchaseAnswer::ErrorText(
                "A purchase id is required.".to_owned(),
            ));
        };
        let row = find_bot_purchase(&self.pool, &run.space_id, &run.user_id, &run.bot_id, id)
            .await?;
        let Some(row) = row else {
            return Ok(PurchaseAnswer::ErrorText("Unknown purchase.".to_owned()));
        };
        if !row.is_pending() && row.status != "approved" {
            return Ok(PurchaseAnswer::View(purchase_view(&row, None)));
        }
        let snapshot = match self.fetch_purchase(&provider, &row).await {
            Ok(snapshot) => snapshot,
            Err(error) => return answer_provider_error(error),
        };
        let saved = self.record_seen_status(&row, &snapshot).await?;
        Ok(PurchaseAnswer::View(purchase_view(
            &saved,
            snapshot.card.as_ref(),
        )))
    }

    /// Save a status the bot just saw (S3). It already
    /// knows it, so the poller does not wake it for
    /// the same status.
    pub async fn record_seen_status(
        &self,
        row: &PurchaseRow,
        snapshot: &PurchaseSnapshot,
    ) -> Result<PurchaseRow> {
        if snapshot.status.as_str() == row.status {
            return Ok(row.clone());
        }
        let Some(allowed_prior) = allowed_prior_statuses(snapshot.status.as_str()) else {
            return Ok(row.clone());
        };
        let pending = PENDING_STATUSES.contains(&snapshot.status.as_str());
        let approval_url = snapshot.approval_url.clone().or_else(|| row.approval_url.clone());
        let next_poll_at = if pending {
            Some(row.next_poll_at.unwrap_or_else(Utc::now))
        } else {
            None
        };
        let written = record_seen_status_row(
            &self.pool,
            &row.id,
            allowed_prior,
            snapshot.status.as_str(),
            approval_url.as_deref(),
            next_poll_at,
        )
        .await?;
        if !written {
            let current = load_by_operation_key(&self.pool, &row.operation_key).await?;
            return Ok(current.unwrap_or_else(|| row.clone()));
        }
        release_unpaid(&self.pool, &row.operation_key, snapshot.status.as_str()).await?;
        if next_poll_at.is_some() {
            enqueue_purchase_poll(self, &row.id, next_poll_at).await;
        }
        let mut updated = row.clone();
        updated.status = snapshot.status.as_str().to_owned();
        updated.approval_url = approval_url;
        updated.woken_status = Some(snapshot.status.as_str().to_owned());
        updated.next_poll_at = next_poll_at;
        Ok(updated)
    }
}

async fn with_wallet_timeout<T>(
    future: rakazo_core::payment_wallet::WalletFuture<'_, T>,
) -> std::result::Result<T, WalletError> {
    with_timeout(future, FETCH_TIMEOUT_MS).await
}

/// Allowed prior statuses per new status (S3's
/// monotonic transitions).
pub fn allowed_prior_statuses(status: &str) -> Option<&'static [&'static str]> {
    match status {
        "needs_action" => Some(&["pending_approval", "approved"]),
        "approved" => Some(&["pending_approval", "needs_action"]),
        "completed" | "expired" | "canceled" | "failed" => {
            Some(&["pending_approval", "needs_action", "approved"])
        }
        "denied" => Some(&["pending_approval", "needs_action"]),
        _ => None,
    }
}
