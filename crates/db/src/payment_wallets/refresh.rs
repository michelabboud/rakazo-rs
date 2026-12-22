//! Loading the credential for a purchase, refreshing
//! it under the wallet lock when due (BIL-16
//! W13/W14). Providers rotate refresh credentials,
//! so a credential another process already refreshed
//! is adopted instead of spent twice. The provider
//! call runs while the lock is held, on its own
//! connection, with no other database work from this
//! pool inside it.

use std::future::Future;
use std::sync::Arc;

use rakazo_core::payment_wallet::{WalletCredential, WalletError};

use crate::secrets::{clean_up_unsaved, finish, record_in, saved_in};

use super::rows::{WalletRow, load_wallet_tx, store_credential_tx};
use super::{
    PaymentWalletService, REFRESH_LOCK_WAIT_MS, REFRESH_REQUEST_TIMEOUT_MS, REFRESH_SKEW_MS,
    Result, WalletActor, WalletMaterial, WalletServiceError, lock_wallet, read_material,
    store_material, wallet_cleanup, with_provider_timeout,
};

fn refresh_due(refresh_at: Option<chrono::DateTime<chrono::Utc>>) -> bool {
    refresh_at.is_some_and(|at| {
        at.timestamp_millis() - REFRESH_SKEW_MS <= chrono::Utc::now().timestamp_millis()
    })
}

enum Refreshed {
    Ready {
        credential: WalletCredential,
        row: WalletRow,
        replaced: Option<String>,
    },
    Revoked(WalletRow),
    Gone,
}

impl PaymentWalletService {
    /// Load the person's credential, refreshing it
    /// under the lock when due, and run `work` with
    /// it (W13). A `Disconnected` from `work` removes
    /// the row while it still holds this value.
    pub async fn with_wallet_credential<T, F, Fut>(
        &self,
        actor: &WalletActor,
        work: F,
    ) -> Result<T>
    where
        F: FnOnce(WalletCredential) -> Fut,
        Fut: Future<Output = std::result::Result<T, WalletError>>,
    {
        let Some(provider) = self.provider.clone() else {
            return Err(WalletServiceError::Disconnected);
        };
        let row = self
            .current_wallet(&actor.user_id)
            .await?
            .filter(|row| row.status == "connected")
            .ok_or(WalletServiceError::Disconnected)?;
        let (credential, held_row) = if refresh_due(row.refresh_at) {
            let held = row.clone();
            self.refresh_credential(actor, &provider, &held).await?
        } else {
            let material = read_material(self, &row.user_id, &row.ciphertext).await?;
            let Some(WalletMaterial::Secret { secret }) = material else {
                self.remove_wallet(&row).await?;
                return Err(WalletServiceError::Disconnected);
            };
            (
                WalletCredential {
                    secret,
                    refresh_at: row.refresh_at,
                },
                row,
            )
        };
        match work(credential).await {
            Ok(value) => Ok(value),
            Err(WalletError::Disconnected) => {
                self.remove_wallet(&held_row).await?;
                Err(WalletServiceError::Disconnected)
            }
            Err(error) => Err(WalletServiceError::from(error)),
        }
    }

    /// Refresh under the person's lock (W14). The
    /// provider call happens inside the transaction;
    /// it must not touch this pool.
    async fn refresh_credential(
        &self,
        actor: &WalletActor,
        provider: &Arc<dyn rakazo_core::payment_wallet::WalletProvider>,
        held: &WalletRow,
    ) -> Result<(WalletCredential, WalletRow)> {
        let mut written: Option<String> = None;
        let result = self.refresh_in_lock(actor, provider, held, &mut written).await;
        let result = match result {
            Ok(result) => result,
            Err(error) => {
                if let Some(written) = &written {
                    let unsaved = wallet_cleanup(&actor.user_id, written);
                    clean_up_unsaved(&self.pool, &self.secrets, &unsaved).await;
                }
                return Err(error);
            }
        };
        match result {
            Refreshed::Gone => Err(WalletServiceError::Disconnected),
            Refreshed::Revoked(row) => {
                self.remove_wallet(&row).await?;
                Err(WalletServiceError::Disconnected)
            }
            Refreshed::Ready {
                credential,
                row,
                replaced,
            } => {
                if let Some(replaced) = &replaced {
                    let dropped = wallet_cleanup(&actor.user_id, replaced);
                    finish(&self.pool, &self.secrets, &dropped).await;
                }
                Ok((credential, row))
            }
        }
    }

    async fn refresh_in_lock(
        &self,
        actor: &WalletActor,
        provider: &Arc<dyn rakazo_core::payment_wallet::WalletProvider>,
        held: &WalletRow,
        written: &mut Option<String>,
    ) -> Result<Refreshed> {
        let mut tx = self.pool.begin().await?;
        sqlx::query("SELECT set_config('lock_timeout', $1, true)")
            .bind(format!("{REFRESH_LOCK_WAIT_MS}ms"))
            .execute(&mut *tx)
            .await?;
        lock_wallet(&mut tx, &actor.user_id).await?;
        let Some(row) = load_wallet_tx(&mut tx, &actor.user_id).await? else {
            return Ok(Refreshed::Gone);
        };
        if row.status != "connected" || row.provider != provider.id() {
            return Ok(Refreshed::Gone);
        }
        let material = read_material(self, &row.user_id, &row.ciphertext).await?;
        let Some(WalletMaterial::Secret { secret }) = material else {
            return Ok(Refreshed::Revoked(row));
        };
        let credential = WalletCredential {
            secret,
            refresh_at: row.refresh_at,
        };
        if row.ciphertext != held.ciphertext || !refresh_due(row.refresh_at) {
            // Another process refreshed already, or
            // the credential is no longer due: use it
            // without a provider call.
            return Ok(Refreshed::Ready {
                credential,
                row,
                replaced: None,
            });
        }
        let next = with_provider_timeout(
            provider.refresh(&credential),
            REFRESH_REQUEST_TIMEOUT_MS,
        )
        .await;
        let next = match next {
            Ok(next) => next,
            Err(WalletError::Disconnected) => return Ok(Refreshed::Revoked(row)),
            Err(error) => return Err(WalletServiceError::from(error)),
        };
        let sealed = store_material(
            self,
            &actor.user_id,
            &WalletMaterial::Secret {
                secret: next.secret.clone(),
            },
        )
        .await?;
        *written = Some(sealed.clone());
        store_credential_tx(&mut tx, &row.id, &sealed, next.refresh_at).await?;
        saved_in(&mut tx, &self.secrets, &sealed).await?;
        let replaced = wallet_cleanup(&actor.user_id, &row.ciphertext);
        record_in(&mut tx, &self.secrets, &replaced).await?;
        let mut updated = row.clone();
        updated.ciphertext = sealed;
        updated.refresh_at = next.refresh_at;
        tx.commit().await?;
        Ok(Refreshed::Ready {
            credential: next,
            row: updated,
            replaced: Some(row.ciphertext.clone()),
        })
    }
}
