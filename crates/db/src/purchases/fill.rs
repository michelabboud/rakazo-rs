//! The values `browser_act` types (BIL-17 F1-F5):
//! the card fields and the pay token of an approved
//! purchase, revealed for that call only and sealed
//! once for later runs' redactions. The page browser
//! that calls these lands in the tools area; until
//! then they have no caller.

use serde_json::json;

use rakazo_core::payment_wallet::PurchaseCredentialKind;

use crate::secrets::{
    CleanupKind, clean_up_unsaved, saved_in,
};

use super::redactions::{card_redaction_forms, purchase_card_record_id, purchase_token_record_id};
use super::rows::find_bot_purchase;
use super::service::url_host;
use super::{
    FETCH_TIMEOUT_MS, NOT_APPROVED, NOT_CONFIGURED, PurchaseAnswer, PurchaseRow, PurchaseRun,
    PurchaseService, Result,
};

/// The origin a fill is scoped to.
fn origin_of(merchant_url: &str) -> String {
    format!("https://{}", url_host(merchant_url))
}

/// Seal a purchase secret once, only while its
/// column is NULL; a losing concurrent copy is
/// cleaned up (F5).
pub(crate) async fn seal_once(
    service: &PurchaseService,
    row: &PurchaseRow,
    column_is_card: bool,
    plaintext: &str,
) -> Result<()> {
    let existing = if column_is_card {
        &row.card_ciphertext
    } else {
        &row.token_ciphertext
    };
    if existing.is_some() {
        return Ok(());
    }
    let record_id = if column_is_card {
        purchase_card_record_id(&row.id)
    } else {
        purchase_token_record_id(&row.id)
    };
    let stored = service
        .secrets
        .put(
            &service.pool,
            plaintext,
            crate::secrets::PutOptions {
                record_id: Some(record_id.clone()),
                ephemeral: false,
            },
        )
        .await
        .map_err(|_| super::PurchaseError::SecretUnavailable)?;
    let sql = if column_is_card {
        r#"UPDATE purchases SET "cardCiphertext" = $2, "updatedAt" = clock_timestamp()
           WHERE id = $1 AND "cardCiphertext" IS NULL"#
    } else {
        r#"UPDATE purchases SET "tokenCiphertext" = $2, "updatedAt" = clock_timestamp()
           WHERE id = $1 AND "tokenCiphertext" IS NULL"#
    };
    let saved = async {
        let mut tx = service.pool.begin().await?;
        let updated = sqlx::query(sql)
            .bind(&row.id)
            .bind(&stored.reference)
            .execute(&mut *tx)
            .await?;
        let stored_any = updated.rows_affected() > 0;
        if stored_any {
            saved_in(&mut tx, &service.secrets, &stored.reference).await?;
        }
        tx.commit().await?;
        Ok::<bool, super::PurchaseError>(stored_any)
    }
    .await;
    if !matches!(saved, Ok(true)) {
        clean_up_unsaved(
            &service.pool,
            &service.secrets,
            &crate::secrets::Cleanup {
                kind: if column_is_card {
                    CleanupKind::PurchaseCard
                } else {
                    CleanupKind::PurchaseToken
                },
                record_id,
                reference: stored.reference,
            },
        )
        .await;
    }
    Ok(())
}

impl PurchaseService {
    /// `card_fill` for one card field (F1-F3).
    pub async fn card_fill(
        &self,
        run: &PurchaseRun,
        purchase_id: &str,
        field: &str,
    ) -> Result<PurchaseAnswer> {
        let Some(provider) = self.provider.clone() else {
            return Ok(PurchaseAnswer::ErrorText(NOT_CONFIGURED.to_owned()));
        };
        let row = find_bot_purchase(
            &self.pool,
            &run.space_id,
            &run.user_id,
            &run.bot_id,
            purchase_id,
        )
        .await?;
        let Some(row) = row else {
            return Ok(PurchaseAnswer::ErrorText("Unknown purchase.".to_owned()));
        };
        if row.status != "approved" {
            return Ok(PurchaseAnswer::ErrorText(NOT_APPROVED.to_owned()));
        }
        if row.credential_kind() != PurchaseCredentialKind::Card {
            return Ok(PurchaseAnswer::ErrorText(
                "This purchase pays without a card. Check purchase_status.".to_owned(),
            ));
        }
        let origin = origin_of(&row.merchant_url);
        if field == "expiry" || field == "postal_code" {
            let snapshot = match self.fetch_purchase(&provider, &row).await {
                Ok(snapshot) => snapshot,
                Err(error) => return super::service::answer_provider_error(error),
            };
            let card = snapshot.card.as_ref().filter(|_| snapshot.status.as_str() == "approved");
            let Some(card) = card else {
                return Ok(PurchaseAnswer::ErrorText(NOT_APPROVED.to_owned()));
            };
            let text = if field == "expiry" {
                format!("{:02}/{:02}", card.exp_month, card.exp_year.rem_euclid(100))
            } else {
                card.billing_address
                    .as_ref()
                    .and_then(|a| a.postal_code.clone())
                    .map(|p| p.trim().to_owned())
                    .unwrap_or_default()
            };
            if text.is_empty() {
                return Ok(PurchaseAnswer::ErrorText(
                    "This card has no billing postal code.".to_owned(),
                ));
            }
            return Ok(PurchaseAnswer::View(
                json!({ "text": text, "origin": origin, "redactions": [] }),
            ));
        }
        let remote_id = row.remote_id.clone();
        let wallet = crate::payment_wallets::PaymentWalletService::new(
            self.pool.clone(),
            self.secrets.clone(),
            Some(provider.clone()),
        );
        let secret = wallet
            .with_wallet_credential(
                &crate::payment_wallets::WalletActor {
                    user_id: row.user_id.clone(),
                    space_id: row.space_id.clone(),
                },
                |credential| async move {
                    crate::payment_wallets::with_provider_timeout(
                        provider.reveal_card(&credential, &remote_id),
                        FETCH_TIMEOUT_MS,
                    )
                    .await
                },
            )
            .await;
        let secret = match secret {
            Ok(secret) => secret,
            Err(error) => return super::service::answer_provider_error(error),
        };
        let text = if field == "number" {
            Some(secret.number.clone())
        } else {
            secret.cvc.clone()
        };
        let Some(text) = text.filter(|t| !t.is_empty()) else {
            return Ok(PurchaseAnswer::ErrorText(
                "This card has no security code.".to_owned(),
            ));
        };
        seal_once(self, &row, true, &secret.number).await?;
        Ok(PurchaseAnswer::View(json!({
            "text": text,
            "origin": origin,
            "redactions": card_redaction_forms(&secret.number),
        })))
    }

    /// `pay_token_fill` for an approved pay token
    /// purchase (F4).
    pub async fn pay_token_fill(
        &self,
        run: &PurchaseRun,
        purchase_id: &str,
    ) -> Result<PurchaseAnswer> {
        let Some(provider) = self.provider.clone() else {
            return Ok(PurchaseAnswer::ErrorText(NOT_CONFIGURED.to_owned()));
        };
        let row = find_bot_purchase(
            &self.pool,
            &run.space_id,
            &run.user_id,
            &run.bot_id,
            purchase_id,
        )
        .await?;
        let Some(row) = row else {
            return Ok(PurchaseAnswer::ErrorText("Unknown purchase.".to_owned()));
        };
        if row.credential_kind() != PurchaseCredentialKind::PayToken
            || row.merchant_account_id.is_none()
        {
            return Ok(PurchaseAnswer::ErrorText(
                "This purchase has no pay token. Check purchase_status.".to_owned(),
            ));
        }
        if row.status != "approved" {
            return Ok(PurchaseAnswer::ErrorText(NOT_APPROVED.to_owned()));
        }
        let remote_id = row.remote_id.clone();
        let wallet = crate::payment_wallets::PaymentWalletService::new(
            self.pool.clone(),
            self.secrets.clone(),
            Some(provider.clone()),
        );
        // Fetched right before use: the token is
        // short-lived.
        let token = wallet
            .with_wallet_credential(
                &crate::payment_wallets::WalletActor {
                    user_id: row.user_id.clone(),
                    space_id: row.space_id.clone(),
                },
                |credential| async move {
                    crate::payment_wallets::with_provider_timeout(
                        provider.reveal_pay_token(&credential, &remote_id),
                        FETCH_TIMEOUT_MS,
                    )
                    .await
                },
            )
            .await;
        let token = match token {
            Ok(token) => token,
            Err(error) => return super::service::answer_provider_error(error),
        };
        seal_once(
            self,
            &row,
            false,
            &serde_json::json!([token]).to_string(),
        )
        .await?;
        Ok(PurchaseAnswer::View(json!({
            "text": token,
            "origin": origin_of(&row.merchant_url),
            "merchantAccountId": row.merchant_account_id.clone().unwrap_or_default(),
            "redactions": [token],
        })))
    }
}

