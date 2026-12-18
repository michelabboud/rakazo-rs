//! Which records can hold a secret reference, and
//! whether one still does (S10, S11). The held check is
//! the only cross-space read here; it answers yes or no,
//! never a value.

use sqlx::PgPool;

use crate::error::DbError;
use crate::system_tx::{self, Isolation};

/// TS `ATTEMPT_MS`: one direct delete attempt's budget.
pub const ATTEMPT_MS: i64 = 10_000;
/// TS `BACKUP_MS`: a dropped entry's backup runs this far
/// after the drop.
pub const BACKUP_MS: i64 = ATTEMPT_MS + 5_000;
/// TS `STORE_WRITE_MS`: how long a store write may take.
pub const STORE_WRITE_MS: i64 = 30_000;
/// TS `SAVE_MARGIN_MS`: after the write's own deadline,
/// the saving row has this long to land.
pub const SAVE_MARGIN_MS: i64 = 5 * 60_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CleanupKind {
    SecretRow,
    SecretTables,
    StoreWrite,
    MessagingInstallation,
    DeploymentComputerProvider,
    DeploymentModel,
    PurchaseRequest,
    PurchaseCard,
    PurchaseToken,
    PaymentWallet,
}

impl CleanupKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::SecretRow => "secret_row",
            Self::SecretTables => "secret_tables",
            Self::StoreWrite => "store_write",
            Self::MessagingInstallation => "messaging_installation",
            Self::DeploymentComputerProvider => "deployment_computer_provider",
            Self::DeploymentModel => "deployment_model",
            Self::PurchaseRequest => "purchase_request",
            Self::PurchaseCard => "purchase_card",
            Self::PurchaseToken => "purchase_token",
            Self::PaymentWallet => "payment_wallet",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        Some(match text {
            "secret_row" => Self::SecretRow,
            "secret_tables" => Self::SecretTables,
            "store_write" => Self::StoreWrite,
            "messaging_installation" => Self::MessagingInstallation,
            "deployment_computer_provider" => Self::DeploymentComputerProvider,
            "deployment_model" => Self::DeploymentModel,
            "purchase_request" => Self::PurchaseRequest,
            "purchase_card" => Self::PurchaseCard,
            "purchase_token" => Self::PurchaseToken,
            "payment_wallet" => Self::PaymentWallet,
            _ => return None,
        })
    }
}

/// One droppable entry: the kind of record that held it,
/// that record's id, and the reference to drop. The
/// reference is a secret: never logged.
#[derive(Clone, Debug)]
pub struct Cleanup {
    pub kind: CleanupKind,
    pub record_id: String,
    pub reference: String,
}

const PURCHASE_REQUEST_RECORD: &str = "purchase-request:";
const PURCHASE_CARD_RECORD: &str = "purchase-card:";
const PURCHASE_TOKEN_RECORD: &str = "purchase-token:";
const PAYMENT_WALLET_RECORD: &str = "payment-wallet:";

fn strip_record_prefix<'a>(record_id: &'a str, prefix: &str) -> &'a str {
    record_id.strip_prefix(prefix).unwrap_or(record_id)
}

/// The eleven columns a reference can be saved in
/// (`secret-holder-columns.json` `checked` list; table and
/// column names are constants here, never from a payload).
const HOLDER_COLUMNS: [(&str, &str); 11] = [
    ("bot_secrets", "ciphertext"),
    ("deployment_settings", "\"computerProviderCipher\""),
    ("deployment_settings", "\"deploymentModelCredentialCipher\""),
    ("integration_provider_configs", "ciphertext"),
    ("messaging_installations", "ciphertext"),
    ("payment_wallets", "ciphertext"),
    ("purchases", "\"cardCiphertext\""),
    ("purchases", "\"requestCiphertext\""),
    ("purchases", "\"tokenCiphertext\""),
    ("secrets", "ciphertext"),
    ("vault_credentials", "ciphertext"),
];

async fn held_reference(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    cleanup: &Cleanup,
) -> Result<Option<String>, DbError> {
    let reference = &cleanup.reference;
    let held = match cleanup.kind {
        CleanupKind::SecretRow => {
            let found: Option<String> = sqlx::query_scalar(
                "SELECT ciphertext FROM secrets WHERE id = $1",
            )
            .bind(&cleanup.record_id)
            .fetch_optional(&mut **tx)
            .await?;
            found
        }
        CleanupKind::SecretTables => {
            let held: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM secrets WHERE ciphertext = $1)
                    OR EXISTS (SELECT 1 FROM bot_secrets WHERE ciphertext = $1)
                    OR EXISTS (SELECT 1 FROM vault_credentials WHERE ciphertext = $1)
                    OR EXISTS (SELECT 1 FROM integration_provider_configs WHERE ciphertext = $1)",
            )
            .bind(reference)
            .fetch_one(&mut **tx)
            .await?;
            held.then(|| reference.clone())
        }
        CleanupKind::StoreWrite => {
            // One query over the fixed column list.
            let mut sql = String::from("SELECT ");
            for (index, (table, column)) in HOLDER_COLUMNS.iter().enumerate() {
                if index > 0 {
                    sql.push_str(" OR ");
                }
                sql.push_str(&format!(
                    "EXISTS (SELECT 1 FROM \"{table}\" WHERE {column} = $1)"
                ));
            }
            sql.push_str(" AS held");
            let held: bool = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
                .bind(reference)
                .fetch_one(&mut **tx)
                .await?;
            held.then(|| reference.clone())
        }
        CleanupKind::MessagingInstallation => {
            let found: Option<String> = sqlx::query_scalar(
                "SELECT ciphertext FROM messaging_installations WHERE id = $1",
            )
            .bind(&cleanup.record_id)
            .fetch_optional(&mut **tx)
            .await?;
            found
        }
        CleanupKind::DeploymentComputerProvider => {
            column_by_id(tx, "deployment_settings", "\"computerProviderCipher\"", "default")
                .await?
        }
        CleanupKind::DeploymentModel => column_by_id(
            tx,
            "deployment_settings",
            "\"deploymentModelCredentialCipher\"",
            "default",
        )
        .await?,
        CleanupKind::PurchaseRequest => {
            let key = strip_record_prefix(&cleanup.record_id, PURCHASE_REQUEST_RECORD);
            let found: Option<String> = sqlx::query_scalar(
                "SELECT \"requestCiphertext\" FROM purchases WHERE \"operationKey\" = $1",
            )
            .bind(key)
            .fetch_optional(&mut **tx)
            .await?;
            found
        }
        CleanupKind::PurchaseCard => {
            let id = strip_record_prefix(&cleanup.record_id, PURCHASE_CARD_RECORD);
            let found: Option<String> =
                sqlx::query_scalar("SELECT \"cardCiphertext\" FROM purchases WHERE id = $1")
                    .bind(id)
                    .fetch_optional(&mut **tx)
                    .await?;
            found
        }
        CleanupKind::PurchaseToken => {
            let id = strip_record_prefix(&cleanup.record_id, PURCHASE_TOKEN_RECORD);
            let found: Option<String> =
                sqlx::query_scalar("SELECT \"tokenCiphertext\" FROM purchases WHERE id = $1")
                    .bind(id)
                    .fetch_optional(&mut **tx)
                    .await?;
            found
        }
        CleanupKind::PaymentWallet => {
            let user_id = strip_record_prefix(&cleanup.record_id, PAYMENT_WALLET_RECORD);
            let found: Option<String> = sqlx::query_scalar(
                "SELECT ciphertext FROM payment_wallets WHERE \"userId\" = $1",
            )
            .bind(user_id)
            .fetch_optional(&mut **tx)
            .await?;
            found
        }
    };
    Ok(held)
}

async fn column_by_id(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    table: &str,
    column: &str,
    id: &str,
) -> Result<Option<String>, DbError> {
    let sql = format!("SELECT {column} FROM \"{table}\" WHERE id = $1");
    let found: Option<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?;
    Ok(found)
}

/// S10/S11: whether a record still holds the reference,
/// read as the system so every space's rows count.
pub async fn is_held(pool: &PgPool, cleanup: &Cleanup) -> Result<bool, DbError> {
    let mut tx = system_tx::begin(
        pool,
        "check that nothing refers to a secret before deleting it",
        Isolation::ReadCommitted,
    )
    .await?;
    let held = held_reference(&mut tx, cleanup).await?;
    tx.rollback().await?;
    Ok(held.as_deref() == Some(cleanup.reference.as_str()))
}
