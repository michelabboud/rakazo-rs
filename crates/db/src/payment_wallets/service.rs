//! Status, connect and disconnect (BIL-16 W1-W12):
//! advancing a pending sign-in one claim at a time,
//! replacing any wallet under the person's lock, and
//! revoking the replaced credential afterwards.
//! Provider calls run outside transactions (refresh
//! is the one exception, in `refresh.rs`).

use std::sync::Arc;

use chrono::{DateTime, Utc};
use sqlx::{Postgres, Transaction};

use rakazo_contracts::billing::PaymentWalletStatus;
use rakazo_contracts::ids::IsoDate;
use rakazo_core::payment_wallet::{ConnectResult, WalletCredential, WalletError};

use crate::secrets::{clean_up_unsaved, finish, record_in, saved_in};

use super::rows::{
    WalletRow, WalletWrite, claim_poll, load_wallet, load_wallet_tx, mark_connected_tx,
    release_poll, upsert_wallet_tx,
};
use super::{
    PaymentWalletService, PROVIDER_TIMEOUT_MS, Result, SLOW_DOWN_STEP_MS, WalletActor,
    WalletMaterial, WalletServiceError, connected_event_for, connected_metadata, lock_wallet,
    read_material, status_of, store_material, valid_verification_url, wallet_cleanup,
    warn_kind, with_provider_timeout,
};

impl PaymentWalletService {
    /// The user's row for the configured provider; a
    /// row of another provider counts as none (W5).
    pub(crate) async fn current_wallet(&self, user_id: &str) -> Result<Option<WalletRow>> {
        let Some(provider) = &self.provider else {
            return Ok(None);
        };
        let row = load_wallet(&self.pool, user_id).await?;
        Ok(row.filter(|row| row.provider == provider.id()))
    }

    /// Delete the row only while it still holds the
    /// sealed value that was read (W15).
    pub(crate) async fn remove_wallet(&self, row: &WalletRow) -> Result<()> {
        let dropped = wallet_cleanup(&row.user_id, &row.ciphertext);
        let mut tx = self.pool.begin().await?;
        let deleted = sqlx::query(
            r#"DELETE FROM payment_wallets WHERE id = $1 AND ciphertext = $2"#,
        )
        .bind(&row.id)
        .bind(&row.ciphertext)
        .execute(&mut *tx)
        .await?;
        if deleted.rows_affected() > 0 {
            record_in(&mut tx, &self.secrets, &dropped).await?;
        }
        let removed = deleted.rows_affected() > 0;
        tx.commit().await?;
        if removed {
            finish(&self.pool, &self.secrets, &dropped).await;
        }
        Ok(())
    }

    /// Revoke a connected row's credential with the
    /// provider; failures only log (W4).
    async fn revoke_best_effort(&self, actor: &WalletActor, row: &WalletRow) {
        let Some(provider) = &self.provider else { return };
        if row.status != "connected" || row.provider != provider.id() {
            return;
        }
        let material = match read_material(self, &row.user_id, &row.ciphertext).await {
            Ok(material) => material,
            Err(_) => {
                warn_kind(
                    "Payment wallet revoke failed",
                    &WalletError::Failed("unavailable"),
                );
                return;
            }
        };
        let Some(WalletMaterial::Secret { secret }) = material else {
            return;
        };
        let credential = WalletCredential {
            secret,
            refresh_at: row.refresh_at,
        };
        if let Err(error) =
            with_provider_timeout(provider.disconnect(&credential), PROVIDER_TIMEOUT_MS).await
        {
            warn_kind("Payment wallet revoke failed", &error);
        }
        let _ = actor;
    }

    /// Open the replacement transaction: lock, read
    /// the previous row. Commit through
    /// [`finish_replace`].
    async fn begin_replace(
        &self,
        actor: &WalletActor,
    ) -> Result<(Transaction<'_, Postgres>, Option<WalletRow>)> {
        let mut tx = self.pool.begin().await?;
        lock_wallet(&mut tx, &actor.user_id).await?;
        let previous = load_wallet_tx(&mut tx, &actor.user_id).await?;
        Ok((tx, previous))
    }

    /// Record the replaced value in the transaction,
    /// commit, then revoke and forget it (W4).
    async fn finish_replace(
        &self,
        actor: &WalletActor,
        mut tx: Transaction<'_, Postgres>,
        previous: Option<WalletRow>,
    ) -> Result<()> {
        let previous_for_cleanup = previous.clone();
        if let Some(previous) = &previous {
            let dropped = wallet_cleanup(&actor.user_id, &previous.ciphertext);
            record_in(&mut tx, &self.secrets, &dropped).await?;
        }
        tx.commit().await?;
        if let Some(previous) = &previous_for_cleanup {
            self.revoke_best_effort(actor, previous).await;
            let dropped = wallet_cleanup(&actor.user_id, &previous.ciphertext);
            finish(&self.pool, &self.secrets, &dropped).await;
        }
        Ok(())
    }

    /// Wallet status for Settings; advances a pending
    /// sign-in when its next check is due (W5-W11).
    pub async fn status(&self, actor: &WalletActor) -> Result<PaymentWalletStatus> {
        let Some(provider) = self.provider.clone() else {
            return Ok(PaymentWalletStatus::Disconnected);
        };
        let Some(row) = self.current_wallet(&actor.user_id).await? else {
            return Ok(PaymentWalletStatus::Disconnected);
        };
        if row.status != "connecting" {
            return Ok(status_of(Some(&row)));
        }
        let now = Utc::now();
        let url_ok = row
            .verification_url
            .as_deref()
            .is_some_and(valid_verification_url);
        if row.expires_at.is_none_or(|at| at <= now) || !url_ok {
            self.remove_wallet(&row).await?;
            return Ok(PaymentWalletStatus::Disconnected);
        }
        if row.next_poll_at.is_some_and(|at| at > now) {
            return Ok(status_of(Some(&row)));
        }
        let material = read_material(self, &row.user_id, &row.ciphertext).await?;
        let Some(WalletMaterial::State { state, interval_ms: stored_interval }) = material else {
            self.remove_wallet(&row).await?;
            return Ok(PaymentWalletStatus::Disconnected);
        };
        // Claim this check so concurrent readers do
        // not poll the provider twice.
        if !claim_poll(&self.pool, &row, now).await? {
            let current = self.current_wallet(&actor.user_id).await?;
            return Ok(status_of(current.as_ref()));
        }
        let interval_ms = row.poll_interval_ms.unwrap_or(stored_interval).max(1000);
        let result =
            with_provider_timeout(provider.poll_connect(&state), PROVIDER_TIMEOUT_MS).await;
        let result = match result {
            Ok(result) => result,
            Err(error) => {
                warn_kind("Payment wallet sign-in check failed", &error);
                release_poll(&self.pool, &row, interval_ms).await?;
                return Ok(status_of(Some(&row)));
            }
        };
        match result {
            ConnectResult::Pending { slow_down } => {
                let next_interval = if slow_down {
                    interval_ms + SLOW_DOWN_STEP_MS
                } else {
                    interval_ms
                };
                release_poll(&self.pool, &row, next_interval).await?;
                Ok(status_of(Some(&row)))
            }
            ConnectResult::Denied | ConnectResult::Expired => {
                self.remove_wallet(&row).await?;
                Ok(PaymentWalletStatus::Disconnected)
            }
            ConnectResult::Connected { credential } => {
                self.finish_sign_in(actor, &provider, &row, credential, now)
                    .await
            }
        }
    }

    /// W10/W11: seal the credential, store it under
    /// the lock where the sign-in value still stands;
    /// otherwise forget and revoke it.
    async fn finish_sign_in(
        &self,
        actor: &WalletActor,
        provider: &Arc<dyn rakazo_core::payment_wallet::WalletProvider>,
        row: &WalletRow,
        credential: WalletCredential,
        _now: DateTime<Utc>,
    ) -> Result<PaymentWalletStatus> {
        let ciphertext = store_material(
            self,
            &actor.user_id,
            &WalletMaterial::Secret {
                secret: credential.secret.clone(),
            },
        )
        .await?;
        let connected_at = Utc::now();
        let sign_in = wallet_cleanup(&actor.user_id, &row.ciphertext);
        let mut failure: Option<WalletServiceError> = None;
        let mut stored = false;
        {
            let mut tx = match self.pool.begin().await {
                Ok(tx) => tx,
                Err(error) => {
                    failure = Some(error.into());
                    return self.sign_in_failed(
                        actor, provider, &ciphertext, credential, failure,
                    )
                    .await;
                }
            };
            let attempt = async {
                lock_wallet(&mut tx, &actor.user_id).await?;
                let updated = mark_connected_tx(
                    &mut tx,
                    row,
                    &ciphertext,
                    credential.refresh_at,
                    connected_at,
                )
                .await?;
                if updated {
                    saved_in(&mut tx, &self.secrets, &ciphertext).await?;
                    record_in(&mut tx, &self.secrets, &sign_in).await?;
                }
                Ok::<bool, WalletServiceError>(updated)
            }
            .await;
            match attempt {
                Ok(updated) => {
                    stored = updated;
                    if stored {
                        tx.commit().await?;
                    } else {
                        tx.rollback().await?;
                    }
                }
                Err(error) => {
                    failure = Some(error);
                    let _ = tx.rollback().await;
                }
            }
        }
        if !stored {
            return self
                .sign_in_failed(actor, provider, &ciphertext, credential, failure)
                .await;
        }
        finish(&self.pool, &self.secrets, &sign_in).await;
        let metadata = connected_metadata();
        let caller = crate::security_events::Caller::default();
        let event = connected_event_for(actor, &caller, &metadata);
        crate::security_events::record(&self.pool, &event).await;
        Ok(PaymentWalletStatus::Connected {
            connected_at: IsoDate::new(
                connected_at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            )
            .unwrap_or_else(|_| IsoDate::new("1970-01-01T00:00:00.000Z").unwrap()),
        })
    }

    async fn sign_in_failed(
        &self,
        actor: &WalletActor,
        provider: &Arc<dyn rakazo_core::payment_wallet::WalletProvider>,
        ciphertext: &str,
        credential: WalletCredential,
        failure: Option<WalletServiceError>,
    ) -> Result<PaymentWalletStatus> {
        let unsaved = wallet_cleanup(&actor.user_id, ciphertext);
        clean_up_unsaved(&self.pool, &self.secrets, &unsaved).await;
        if let Err(error) =
            with_provider_timeout(provider.disconnect(&credential), PROVIDER_TIMEOUT_MS).await
        {
            warn_kind("Payment wallet revoke failed", &error);
        }
        if let Some(failure) = failure {
            return Err(failure);
        }
        let current = self.current_wallet(&actor.user_id).await?;
        Ok(status_of(current.as_ref()))
    }

    /// Start a sign-in the person finishes with the
    /// provider, replacing any wallet already
    /// connected (W2/W3).
    pub async fn connect(&self, actor: &WalletActor) -> Result<PaymentWalletStatus> {
        let Some(provider) = self.provider.clone() else {
            return Err(WalletServiceError::NoProvider);
        };
        let start = with_provider_timeout(
            provider.begin_connect("Rakazo"),
            PROVIDER_TIMEOUT_MS,
        )
        .await
        .map_err(WalletServiceError::from)?;
        if !valid_verification_url(&start.verification_url) {
            return Err(WalletServiceError::Rejected(
                "Could not open wallet sign-in.".to_owned(),
            ));
        }
        let ciphertext = store_material(
            self,
            &actor.user_id,
            &WalletMaterial::State {
                state: start.state.clone(),
                interval_ms: start.interval_ms,
            },
        )
        .await?;
        let id = rakazo_auth::generate_session_token()
            .map_err(|_| WalletServiceError::SecretUnavailable)?;
        let next_poll_at =
            Utc::now() + chrono::Duration::milliseconds(start.interval_ms.max(1000));
        let replaced = async {
            let (mut tx, previous) = self.begin_replace(actor).await?;
            upsert_wallet_tx(
                &mut tx,
                &WalletWrite {
                    id: &id,
                    user_id: &actor.user_id,
                    provider: provider.id(),
                    status: "connecting",
                    ciphertext: &ciphertext,
                    verification_url: Some(&start.verification_url),
                    user_code: Some(&start.user_code),
                    expires_at: Some(start.expires_at),
                    next_poll_at: Some(next_poll_at),
                    poll_interval_ms: Some(start.interval_ms),
                    refresh_at: None,
                    connected_at: None,
                },
            )
            .await?;
            saved_in(&mut tx, &self.secrets, &ciphertext).await?;
            self.finish_replace(actor, tx, previous).await
        }
        .await;
        if let Err(error) = replaced {
            let unsaved = wallet_cleanup(&actor.user_id, &ciphertext);
            clean_up_unsaved(&self.pool, &self.secrets, &unsaved).await;
            return Err(error);
        }
        Ok(PaymentWalletStatus::Connecting {
            verification_url: start.verification_url.clone(),
            user_code: start.user_code.clone(),
            expires_at: IsoDate::new(
                start
                    .expires_at
                    .to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            )
            .unwrap_or_else(|_| IsoDate::new("1970-01-01T00:00:00.000Z").unwrap()),
        })
    }

    /// Revoke the wallet with the provider when it
    /// can and forget it either way (W12).
    pub async fn disconnect(&self, actor: &WalletActor) -> Result<PaymentWalletStatus> {
        let (mut tx, previous) = self.begin_replace(actor).await?;
        sqlx::query(r#"DELETE FROM payment_wallets WHERE "userId" = $1"#)
            .bind(&actor.user_id)
            .execute(&mut *tx)
            .await?;
        self.finish_replace(actor, tx, previous).await?;
        Ok(PaymentWalletStatus::Disconnected)
    }
}
