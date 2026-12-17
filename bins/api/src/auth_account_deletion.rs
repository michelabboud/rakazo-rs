//! Account-deletion routes (ACC-25 run 2, R1–R11): the
//! emailed deletion code, the guarded `delete-user`, and
//! the GET callback that always refuses. TS sources:
//! `packages/auth/src/account-security.ts` (the request
//! endpoint and the before-hook), `packages/auth/src/
//! index.ts` (`deleteUser` wiring), `packages/auth/src/
//! email.tsx` (`accountDeletionEmail`).
//!
//! The work itself is `crate::account_deletion`; the
//! routes reach it through [`DeletesAccount`] so tests
//! inject the production adapter over fake seams. In
//! memory mode no deleter is installed and the routes
//! answer 404, as the fallthrough did before.

use std::path::PathBuf;
use std::sync::Arc;

use axum::{
    Json,
    extract::State,
    http::{HeaderMap, HeaderValue, header},
    response::{IntoResponse, Response},
};
use rakazo_adapters::TransactionalEmail;
use serde_json::Value;
use sqlx::PgPool;

use super::{
    AuthError, AuthResult, AuthState, AuthStore, check_session_password, clear_cookie_value,
    now_ms, require_session,
};
use crate::account_deletion::{
    AccountDeletion, AccountDeletionDeps, BillingCancel, DeleteAccountFailure, DeletedBy,
    LocalFiles, PgBillingCancel, StandingCalendarConnections,
};
use crate::artifact_storage::LocalArtifactStorage;
use crate::billing_pg::BillingPg;
use crate::rpc_computer2::ComputerSupervisor;

/// R2: a deletion token lives ten minutes.
const DELETION_TOKEN_EXPIRES_MS: i64 = 10 * 60_000;

/// The deletion the routes hand their work to: content
/// (C1–C13) then identity (H1–H4), as the operator
/// command runs it with `DeletedBy::Operator`.
#[async_trait::async_trait]
pub trait DeletesAccount: Send + Sync {
    async fn delete(
        &self,
        user_id: &str,
        by: DeletedBy,
    ) -> Result<(), DeleteAccountFailure>;
}

/// The production deleter: the app's supervisor and
/// billing service over the standing calendar seam, as
/// the admin command builds them (MTG-8 has not landed).
pub struct PgAccountDeleter {
    pool: PgPool,
    supervisor: Arc<dyn ComputerSupervisor>,
    data_dir: Option<PathBuf>,
    billing: Option<BillingPg>,
}

impl PgAccountDeleter {
    pub fn production(
        pool: PgPool,
        supervisor: Arc<dyn ComputerSupervisor>,
        billing: Option<BillingPg>,
    ) -> Self {
        Self {
            pool,
            supervisor,
            data_dir: Some(crate::bot_teardown::data_dir()),
            billing,
        }
    }
}

#[async_trait::async_trait]
impl DeletesAccount for PgAccountDeleter {
    async fn delete(
        &self,
        user_id: &str,
        by: DeletedBy,
    ) -> Result<(), DeleteAccountFailure> {
        let calendars = StandingCalendarConnections {
            pool: self.pool.clone(),
        };
        let files = LocalFiles(LocalArtifactStorage::from_env());
        let billing_seam = self.billing.as_ref().map(PgBillingCancel);
        let billing: Option<&dyn BillingCancel> =
            billing_seam.as_ref().map(|seam| seam as &dyn BillingCancel);
        let service = AccountDeletion::new(AccountDeletionDeps {
            pool: &self.pool,
            supervisor: &*self.supervisor,
            data_dir: self.data_dir.as_deref(),
            calendars: &calendars,
            billing,
            files: &files,
        });
        service.delete(user_id, by).await
    }
}

fn deleter(state: &AuthState) -> AuthResult<Arc<dyn DeletesAccount>> {
    state
        .account_deletion
        .clone()
        .ok_or_else(AuthError::route_not_found)
}

/// TS `accountDeletionEmail` (email.tsx, en copy), like
/// `identity_code_email`.
fn account_deletion_email(email: &str, code: &str) -> TransactionalEmail {
    let mut message = TransactionalEmail::new(
        email,
        "Confirm Rakazo account deletion",
        format!(
            "Enter this code in Rakazo to delete your account:\n\n{code}\n\nThis code expires in ten minutes. If you did not request deletion, ignore this email."
        ),
    );
    message.html = Some(format!(
        "<p>Enter this code in Rakazo to delete your account:</p><p><strong>{}</strong></p><p>This code expires in ten minutes. If you did not request deletion, ignore this email.</p>",
        super::escape_html(code)
    ));
    message
}

/// R2: sixteen random bytes as thirty-two lower-case
/// hex characters (TS `randomBytes(16).toString("hex")`).
fn deletion_token() -> AuthResult<String> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(|error| AuthError::internal(error.to_string()))?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

/// R6: the token is consumed whatever happens next, and
/// must belong to this person and still be live.
async fn consume_deletion_token(
    store: &AuthStore,
    token: &str,
    user_id: &str,
) -> AuthResult<()> {
    let stored = store
        .consume_verification(&format!("delete-account-{token}"))
        .await?;
    match stored {
        Some(row) if row.value == user_id && row.expires_at_ms > now_ms() => Ok(()),
        _ => Err(AuthError::invalid_deletion_token()),
    }
}

/// R9: C1/C4 refusals answer 409 with their texts; every
/// other failure is a plain 500, as in the other routes.
fn deletion_failure(failure: DeleteAccountFailure) -> AuthError {
    let message = failure.to_string();
    match failure {
        DeleteAccountFailure::InProgress
        | DeleteAccountFailure::OwnedOrganizationHasMembers => {
            AuthError::new("CONFLICT", message, 409)
        }
        _ => AuthError::internal(message),
    }
}

/// `POST /request-account-deletion` (account-security.ts:
/// 54-86): passwordless accounts with mail delivery take
/// an emailed ten-minute code; several may be open.
pub(super) async fn request_account_deletion(
    State(state): State<AuthState>,
    headers: HeaderMap,
) -> Result<Response, AuthError> {
    let _deleter = deleter(&state)?;
    let (user, _session) = require_session(&state.store, &headers).await?;
    if !state.store.email_enabled() || user.password_hash.is_some() {
        return Err(AuthError::email_deletion_unavailable());
    }
    let delivery = state.mail.reserve_identity()?;
    let token = deletion_token()?;
    let now = now_ms();
    state
        .store
        .create_verification(
            &format!("delete-account-{token}"),
            &user.id,
            now + DELETION_TOKEN_EXPIRES_MS,
            now,
        )
        .await?;
    delivery
        .deliver(account_deletion_email(&user.email, &token))
        .await?;
    Ok(Json(super::SuccessResponse { success: true }).into_response())
}

/// `POST /delete-user` (account-security.ts hooks +
/// index.ts `deleteUser`): the password of a password
/// account (the shared confirm-identity check, R5/R11),
/// then an emailed token if one is present (R6), else
/// the fresh provider proof (R7). The work runs in its
/// own task so a closed connection cannot strand it.
pub(super) async fn delete_user(
    State(state): State<AuthState>,
    headers: HeaderMap,
    body: Option<Json<Value>>,
) -> Result<Response, AuthError> {
    let deleter = deleter(&state)?;
    let (user, session) = require_session(&state.store, &headers).await?;
    let body = body.map(|Json(value)| value).unwrap_or(Value::Null);
    let text = |key: &str| {
        body.get(key)
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
    };
    let now = now_ms();
    if let Some(hash) = &user.password_hash {
        let password = text("password").ok_or_else(AuthError::invalid_password)?;
        check_session_password(&state.store, &user.id, hash, password, now).await?;
        if let Some(token) = text("token") {
            consume_deletion_token(&state.store, token, &user.id).await?;
        }
    } else if let Some(token) = text("token") {
        consume_deletion_token(&state.store, token, &user.id).await?;
    } else if !state.store.fresh_oidc_auth(&session.id, &user.id, now).await? {
        return Err(AuthError::reauthentication_required());
    }
    let user_id = user.id.clone();
    let joined = tokio::spawn(async move {
        deleter.delete(&user_id, DeletedBy::SelfService).await
    })
    .await;
    match joined {
        Ok(Ok(())) => {
            let mut response = Json(serde_json::json!({
                "success": true,
                "message": "User deleted",
            }))
            .into_response();
            if let Ok(value) = HeaderValue::from_str(&clear_cookie_value(&state.store)) {
                response.headers_mut().insert(header::SET_COOKIE, value);
            }
            Ok(response)
        }
        Ok(Err(failure)) => Err(deletion_failure(failure)),
        Err(error) => Err(AuthError::internal(error.to_string())),
    }
}

/// `GET /delete-user/callback` (R8): deletion codes are
/// submitted through the CSRF-protected POST endpoint,
/// never a navigable GET; the token stays unused.
pub(super) async fn delete_user_callback(
    State(state): State<AuthState>,
) -> Result<Response, AuthError> {
    let _deleter = deleter(&state)?;
    Err(AuthError::forbidden_plain())
}
