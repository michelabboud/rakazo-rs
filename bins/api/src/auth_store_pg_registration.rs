use axum::http::HeaderMap;

use super::*;
use crate::auth_routes::{
    PasswordRegistration, PasswordSignIn, SignupPolicy, check_password, password_user,
};

const OTP_USER_FOR_UPDATE_SQL: &str = r#"SELECT u."id" AS id, u."email" AS email,
  u."name" AS name, a."password" AS password_hash,
  u."emailVerified" AS email_verified, u."createdAt" AS created_at,
  u."updatedAt" AS updated_at, u."image" AS image,
  u."deactivatedAt" AS deactivated_at
  FROM "user" u
  LEFT JOIN "account" a ON a."userId" = u."id" AND a."providerId" = 'credential'
  WHERE u."email" = $1 FOR UPDATE OF u"#;

const OTP_FOR_UPDATE_SQL: &str = r#"SELECT "id", "identifier", "value", "expiresAt"
  FROM "verification" WHERE "identifier" IN ($1, $2)
  ORDER BY ("identifier" = $1) DESC, "createdAt" DESC, "id" DESC
  LIMIT 1 FOR UPDATE"#;

const MARK_ADDRESS_VERIFIED_SQL: &str = r#"UPDATE "user" SET "emailVerified" = true, "updatedAt" = $3
  WHERE "id" = $1 AND "email" = $2 AND "deactivatedAt" IS NULL"#;

pub(super) fn registration_db_error(error: sqlx::Error) -> AuthError {
    tracing::error!(database_code = ?error.as_database_error().and_then(|error| error.code()), "authentication storage operation failed");
    AuthError::internal("Authentication storage operation failed")
}

impl PgAuthStore {
    /// Create a password account with an immediate session when the policy permits it.
    pub async fn sign_up(
        &self,
        email: &str,
        password: &str,
        name: Option<&str>,
        now_unix: i64,
    ) -> PgAuthResult<(UserRecord, String, SessionRecord)> {
        self.register_password(email, password, name, now_unix, None, false)
            .await?
            .into_signed_in()
    }

    pub(crate) async fn register_password(
        &self,
        email: &str,
        password: &str,
        name: Option<&str>,
        now_unix: i64,
        headers: Option<&HeaderMap>,
        email_delivery: bool,
    ) -> PgAuthResult<PasswordRegistration> {
        let policy = &self.signup_policy;
        let email = policy
            .admit_password(email, headers, email_delivery)?
            .into_string();
        let user = password_user(email, password, name, now_unix)?;
        let mut tx = self.pool.begin().await.map_err(registration_db_error)?;
        if let Err(error) = insert_user(&mut tx, &user).await {
            if is_unique_violation(&error) {
                tx.rollback().await.map_err(registration_db_error)?;
                if policy.has_allowlist() {
                    return Ok(PasswordRegistration {
                        user,
                        session: None,
                        created: false,
                    });
                }
                return Err(AuthError::user_already_exists());
            }
            return Err(registration_db_error(error));
        }
        let now = unix_to_dt(now_unix);
        sqlx::query(INSERT_ACCOUNT_SQL)
            .bind(new_id("account"))
            .bind(&user.id)
            .bind(&user.id)
            .bind(user.password_hash.as_deref())
            .bind(now)
            .bind(now)
            .execute(&mut *tx)
            .await
            .map_err(registration_db_error)?;
        let session = if policy.has_allowlist() {
            None
        } else {
            Some(self.insert_session_on(&mut tx, &user.id, now_unix).await?)
        };
        tx.commit().await.map_err(registration_db_error)?;
        Ok(PasswordRegistration {
            user,
            session,
            created: true,
        })
    }

    pub async fn sign_in(
        &self,
        email: &str,
        password: &str,
        now_unix: i64,
    ) -> PgAuthResult<(UserRecord, String, SessionRecord)> {
        self.password_sign_in(email, password, now_unix)
            .await?
            .into_signed_in()
    }

    pub(crate) async fn password_sign_in(
        &self,
        email: &str,
        password: &str,
        now: i64,
    ) -> PgAuthResult<PasswordSignIn> {
        SignupPolicy::check_address(email)?;
        let user = check_password(self.user_by_email(email).await?, password)?;
        if self.signup_policy.has_allowlist() && !user.email_verified {
            return Ok(PasswordSignIn::VerificationRequired(user));
        }
        let (token, session) = self.create_session(&user.id, now).await?;
        Ok(PasswordSignIn::SignedIn(user, token, session))
    }

    pub(crate) async fn mark_email_verified(
        &self,
        user_id: &str,
        email: &str,
        now: i64,
    ) -> PgAuthResult<bool> {
        let result = sqlx::query(MARK_ADDRESS_VERIFIED_SQL)
            .bind(user_id)
            .bind(email)
            .bind(unix_to_dt(now))
            .execute(&self.pool)
            .await
            .map_err(registration_db_error)?;
        Ok(result.rows_affected() == 1)
    }

    pub async fn issue_otp(&self, email: &str, now_unix: i64) -> PgAuthResult<String> {
        self.request_otp(email, now_unix, None)
            .await?
            .ok_or_else(AuthError::otp_invalid)
    }

    pub(crate) async fn request_otp(
        &self,
        email: &str,
        now: i64,
        headers: Option<&HeaderMap>,
    ) -> PgAuthResult<Option<String>> {
        SignupPolicy::check_address(email)?;
        let email = normalize_email(email)?;
        if self.user_by_email(&email).await?.is_none()
            && self
                .signup_policy
                .admit_email_code(&email, headers)
                .is_err()
        {
            return Ok(None);
        }
        let code = generate_otp().map_err(|_| AuthError::internal("Could not issue email code"))?;
        let identifier = sign_in_otp_identifier(&email);
        let row = StoredOtp::new(&identifier, &code, now);
        let mut tx = self.pool.begin().await.map_err(registration_db_error)?;
        delete_email_codes(&mut tx, &identifier, &legacy_otp_identifier(&email)).await?;
        sqlx::query(INSERT_VERIFICATION_UPSERT_SQL)
            .bind(deterministic_verification_id(&identifier))
            .bind(&identifier)
            .bind(otp_to_stored_value(&row))
            .bind(unix_to_dt(row.expires_at_unix))
            .bind(unix_to_dt(now))
            .bind(unix_to_dt(now))
            .execute(&mut *tx)
            .await
            .map_err(registration_db_error)?;
        tx.commit().await.map_err(registration_db_error)?;
        Ok(Some(code))
    }

    pub async fn verify_otp(
        &self,
        email: &str,
        code: &str,
        name: Option<&str>,
        now: i64,
    ) -> PgAuthResult<(UserRecord, String, SessionRecord)> {
        self.verify_otp_request(email, code, name, now, None).await
    }

    pub(crate) async fn verify_otp_request(
        &self,
        email: &str,
        code: &str,
        name: Option<&str>,
        now: i64,
        headers: Option<&HeaderMap>,
    ) -> PgAuthResult<(UserRecord, String, SessionRecord)> {
        SignupPolicy::check_address(email)?;
        let email = normalize_email(email)?;
        let identifier = sign_in_otp_identifier(&email);
        let legacy = legacy_otp_identifier(&email);
        let mut tx = self.pool.begin().await.map_err(registration_db_error)?;
        let existing = sqlx::query(OTP_USER_FOR_UPDATE_SQL)
            .bind(&email)
            .fetch_optional(&mut *tx)
            .await
            .map_err(registration_db_error)?
            .as_ref()
            .map(row_to_user)
            .transpose()?;
        let admitted = if existing.is_none() {
            Some(self.signup_policy.admit_email_code(&email, headers)?)
        } else {
            None
        };
        let row = sqlx::query(OTP_FOR_UPDATE_SQL)
            .bind(&identifier)
            .bind(&legacy)
            .fetch_optional(&mut *tx)
            .await
            .map_err(registration_db_error)?
            .ok_or_else(AuthError::otp_invalid)?;
        let row_identifier: &str = row.try_get("identifier").map_err(registration_db_error)?;
        let value: &str = row.try_get("value").map_err(registration_db_error)?;
        let expires: DateTime<Utc> = row.try_get("expiresAt").map_err(registration_db_error)?;
        let mut stored = otp_from_stored_value(row_identifier, value, dt_to_unix(expires))?;
        let failure = if stored.attempts_remaining == 0 {
            Some(AuthError::otp_too_many_attempts())
        } else if otp_is_expired(stored.expires_at_unix, now) {
            Some(AuthError::otp_expired())
        } else if !stored.verifies(code, now) {
            stored.attempts_remaining -= 1;
            if stored.attempts_remaining > 0 {
                let id: &str = row.try_get("id").map_err(registration_db_error)?;
                sqlx::query(UPDATE_VERIFICATION_VALUE_SQL)
                    .bind(id)
                    .bind(otp_to_stored_value(&stored))
                    .bind(unix_to_dt(now))
                    .execute(&mut *tx)
                    .await
                    .map_err(registration_db_error)?;
                tx.commit().await.map_err(registration_db_error)?;
                return Err(AuthError::otp_invalid());
            }
            Some(AuthError::otp_too_many_attempts())
        } else {
            None
        };
        delete_email_codes(&mut tx, &identifier, &legacy).await?;
        if let Some(error) = failure {
            tx.commit().await.map_err(registration_db_error)?;
            return Err(error);
        }
        let user = if let Some(admitted) = admitted {
            let user = crate::auth_routes::otp_user(admitted, name, now);
            insert_user(&mut tx, &user).await.map_err(|error| {
                if is_unique_violation(&error) {
                    AuthError::otp_invalid()
                } else {
                    registration_db_error(error)
                }
            })?;
            user
        } else {
            let user = existing.ok_or_else(AuthError::otp_invalid)?;
            if user.is_deactivated() {
                tx.commit().await.map_err(registration_db_error)?;
                return Err(AuthError::account_deactivated());
            }
            user
        };
        let (token, session) = self.insert_session_on(&mut tx, &user.id, now).await?;
        tx.commit().await.map_err(registration_db_error)?;
        Ok((user, token, session))
    }
}

async fn insert_user(conn: &mut sqlx::PgConnection, user: &UserRecord) -> Result<(), sqlx::Error> {
    let now = unix_to_dt(user.created_at_unix);
    sqlx::query(INSERT_USER_SQL)
        .bind(&user.id)
        .bind(&user.name)
        .bind(&user.email)
        .bind(user.email_verified)
        .bind(now)
        .bind(now)
        .execute(conn)
        .await?;
    Ok(())
}

async fn delete_email_codes(
    conn: &mut sqlx::PgConnection,
    identifier: &str,
    legacy: &str,
) -> PgAuthResult<()> {
    for identifier in [identifier, legacy] {
        sqlx::query(DELETE_VERIFICATION_BY_IDENTIFIER_SQL)
            .bind(identifier)
            .execute(&mut *conn)
            .await
            .map_err(registration_db_error)?;
    }
    Ok(())
}
