use axum::http::HeaderMap;

use super::*;
use crate::auth_rate_limit::{AuthRateLimits, AuthRouteError};
use crate::auth_routes::{
    EmailVerification, PasswordRegistration, PasswordSignIn, SignupPolicy, VerificationBrowser,
    check_password, new_password_hash, now_unix, password_user,
};

const LOCK_USER_BY_EMAIL_SQL: &str = r#"SELECT "id" FROM "user" WHERE "email" = $1 FOR UPDATE"#;
const LOCK_USER_BY_ID_SQL: &str = r#"SELECT "id" FROM "user" WHERE "id" = $1 FOR UPDATE"#;

const PROOF_FOR_UPDATE_SQL: &str = r#"SELECT "id", "identifier", "value", "createdAt", "expiresAt"
    FROM "verification" WHERE "identifier" IN ($1, $2)
    ORDER BY ("identifier" = $1) DESC, "createdAt" DESC, "id" DESC
    LIMIT 1 FOR UPDATE"#;

const RESET_LOOKUP_SQL: &str = r#"SELECT "id", "expiresAt" FROM "verification"
    WHERE "identifier" IN ($1, $2)
    ORDER BY ("identifier" = $1) DESC, "createdAt" DESC, "id" DESC LIMIT 1"#;

const MARK_ADDRESS_VERIFIED_SQL: &str =
    r#"UPDATE "user" SET "emailVerified" = true, "updatedAt" = $2 WHERE "id" = $1"#;

const RESET_ADDRESS_PREFIX: &str = "reset-address:";
const DIRECTORY_CLAIM_PREFIX: &str = "directory-first-sign-in:";
const DIRECTORY_SIGNED_IN: &str = "signed-in";
// Use a finite value that the TypeScript database adapter can decode.
const DIRECTORY_CLAIM_EXPIRY: i64 = 253_402_300_799; // 9999-12-31 23:59:59 UTC

pub(super) fn registration_db_error(error: sqlx::Error) -> AuthError {
    tracing::error!(database_code = ?error.as_database_error().and_then(|error| error.code()), "authentication storage operation failed");
    AuthError::internal("Authentication storage operation failed")
}

impl PgAuthStore {
    pub(super) async fn set_registration_system_context(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    ) -> PgAuthResult<()> {
        let context =
            rakazo_db::DbContext::system("settle mailbox proof or first directory sign-in");
        let settings = rakazo_db::settings_for(Some(&context), &self.registration_rls_key);
        let [space, user, bypass, key] = settings.params();
        sqlx::query(rakazo_db::LOCAL_SETTINGS_SQL)
            .bind(space)
            .bind(user)
            .bind(bypass)
            .bind(key)
            .execute(&mut **tx)
            .await
            .map_err(registration_db_error)?;

        // The exported Rust schema can also be used without the TypeScript policies.
        let restricted = sqlx::query_scalar::<_, bool>(
            r#"SELECT
            (row_security_active('"page_apps"') OR row_security_active('"messaging_identities"')
                OR row_security_active('"security_events"') OR row_security_active('"api_keys"'))
            AND to_regprocedure('app_rls_bypass()') IS NOT NULL"#,
        )
        .fetch_one(&mut **tx)
        .await
        .map_err(registration_db_error)?;
        if restricted
            && !sqlx::query_scalar::<_, bool>("SELECT app_rls_bypass()")
                .fetch_one(&mut **tx)
                .await
                .map_err(registration_db_error)?
        {
            tracing::error!(
                class = "registration_rls_denied",
                "authentication storage operation failed"
            );
            return Err(AuthError::internal(
                "Authentication storage operation failed",
            ));
        }
        Ok(())
    }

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
        let user = password_user(email, password, name, now_unix).await?;
        let mut tx = self.pool.begin().await.map_err(registration_db_error)?;
        if !insert_registered_user(&mut tx, &user).await? {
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
            Some(
                self.insert_session_on(&mut tx, &user, None, now_unix)
                    .await?,
            )
        };
        tx.commit().await.map_err(registration_db_error)?;
        if let Some(_session) = &session {
            crate::product_mail::welcome_after_session(&user.id).await;
        }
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
        self.signup_policy.require_password_auth()?;
        SignupPolicy::check_address(email)?;
        let checked = check_password(self.user_by_email(email).await?, password).await?;
        let mut tx = self.pool.begin().await.map_err(registration_db_error)?;
        let user = lock_user(&mut tx, &checked.id)
            .await?
            .filter(|user| {
                user.email == checked.email && user.password_hash == checked.password_hash
            })
            .ok_or_else(AuthError::invalid_email_or_password)?;
        if user.is_deactivated() {
            return Err(AuthError::account_deactivated());
        }
        if self.signup_policy.has_allowlist() && !user.email_verified {
            tx.commit().await.map_err(registration_db_error)?;
            return Ok(PasswordSignIn::VerificationRequired(user));
        }
        let (token, session) = self.insert_session_on(&mut tx, &user, None, now).await?;
        tx.commit().await.map_err(registration_db_error)?;
        crate::product_mail::welcome_after_session(&user.id).await;
        Ok(PasswordSignIn::SignedIn(user, token, session))
    }

    pub(crate) async fn lock_session_owner(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        user_id: &str,
        session_id: &str,
        now: impl FnOnce() -> i64,
    ) -> PgAuthResult<UserRecord> {
        let user = lock_user(tx, user_id)
            .await?
            .ok_or_else(AuthError::unauthorized)?;
        let row = sqlx::query(r#"SELECT
            (SELECT "expiresAt" FROM "session" WHERE "id" = $1 AND "userId" = $2 FOR UPDATE) AS expires,
            ($3 AND EXISTS (SELECT 1 FROM "account" WHERE "userId" = $2 AND "providerId" = 'oidc')) AS bypass"#)
            .bind(session_id)
            .bind(user_id)
            .bind(self.oidc_signup_bypass.load(Ordering::Relaxed))
            .fetch_one(&mut **tx)
            .await
            .map_err(registration_db_error)?;
        let expires = optional_utc_timestamp(&row, "expires").map_err(registration_db_error)?;
        let bypass = row.try_get("bypass").map_err(registration_db_error)?;
        if expires.is_none_or(|expiry| expiry <= unix_to_dt(now()))
            || self.signup_policy.check_session(&user, bypass).is_err()
        {
            return Err(AuthError::unauthorized());
        }
        Ok(user)
    }

    pub(crate) async fn register_session_passkey(
        &self,
        record: &CredentialRecord,
        session_id: &str,
        open_session: bool,
        now: i64,
    ) -> PgAuthResult<Option<(String, SessionRecord)>> {
        self.signup_policy.require_passkey_auth()?;
        let mut tx = self.pool.begin().await.map_err(registration_db_error)?;
        let user = self
            .lock_session_owner(&mut tx, &record.user_id, session_id, now_unix)
            .await?;
        if !Self::insert_passkey_on(&mut tx, record).await? {
            return Err(AuthError::previously_registered());
        }
        let session = if open_session {
            Some(self.insert_session_on(&mut tx, &user, None, now).await?)
        } else {
            None
        };
        tx.commit().await.map_err(registration_db_error)?;
        if let Some(_session) = &session {
            crate::product_mail::welcome_after_session(&user.id).await;
        }
        Ok(session)
    }

    pub(crate) async fn sign_in_with_passkey(
        &self,
        record: &CredentialRecord,
        new_counter: u64,
        now: i64,
    ) -> PgAuthResult<(UserRecord, String, SessionRecord)> {
        self.signup_policy.require_passkey_auth()?;
        let mut tx = self.pool.begin().await.map_err(registration_db_error)?;
        let user = lock_user(&mut tx, &record.user_id)
            .await?
            .ok_or_else(AuthError::passkey_not_found)?;
        let updated = sqlx::query(
            r#"UPDATE "passkey" SET "counter" = $5
            WHERE "id" = $1 AND "userId" = $2 AND "credentialID" = $3 AND "counter" = $4"#,
        )
        .bind(&record.id)
        .bind(&record.user_id)
        .bind(&record.credential_id)
        .bind(record.counter as i32)
        .bind(new_counter as i32)
        .execute(&mut *tx)
        .await
        .map_err(registration_db_error)?;
        if updated.rows_affected() == 0 {
            return Err(AuthError::passkey_not_found());
        }
        let (token, session) = self.insert_session_on(&mut tx, &user, None, now).await?;
        tx.commit().await.map_err(registration_db_error)?;
        crate::product_mail::welcome_after_session(&user.id).await;
        Ok((user, token, session))
    }

    pub(crate) async fn verify_mailbox_link(
        &self,
        identifier: &str,
        browser: &VerificationBrowser,
        now: i64,
    ) -> PgAuthResult<bool> {
        let mut tx = self.pool.begin().await.map_err(registration_db_error)?;
        let Some(row) = sqlx::query(PROOF_FOR_UPDATE_SQL)
            .bind(identifier)
            .bind(identifier)
            .fetch_optional(&mut *tx)
            .await
            .map_err(registration_db_error)?
        else {
            return Ok(false);
        };
        let expires = utc_timestamp(&row, "expiresAt").map_err(registration_db_error)?;
        if expires <= unix_to_dt(now) {
            return Ok(false);
        }
        let mut proof =
            EmailVerification::read(row.try_get("value").map_err(registration_db_error)?)?;
        let Some(user) = lock_user(&mut tx, &proof.user_id)
            .await?
            .filter(|user| proof.matches(user))
        else {
            return Ok(false);
        };
        if !browser.has_signup_proof(&user.id) {
            let Some(token) = &browser.session_token else {
                return Ok(false);
            };
            let (live, bypass): (bool, bool) = sqlx::query_as(r#"SELECT
                EXISTS (SELECT 1 FROM "session" WHERE "userId" = $1
                    AND "token" IN ($2, $3) AND "expiresAt" > $4),
                ($5 AND EXISTS (SELECT 1 FROM "account" WHERE "userId" = $1 AND "providerId" = 'oidc'))"#)
                .bind(&user.id)
                .bind(token)
                .bind(hash_session_token(token))
                .bind(unix_to_dt(now))
                .bind(self.oidc_signup_bypass.load(Ordering::Relaxed))
                .fetch_one(&mut *tx)
                .await
                .map_err(registration_db_error)?;
            if !live || self.signup_policy.check_session(&user, bypass).is_err() {
                return Ok(false);
            }
        }
        if !user.email_verified {
            mark_address_verified(&mut tx, &user.id, now).await?;
        }
        if !proof.used {
            proof.used = true;
            let id: &str = row.try_get("id").map_err(registration_db_error)?;
            sqlx::query(UPDATE_VERIFICATION_VALUE_SQL)
                .bind(id)
                .bind(proof.value()?)
                .bind(unix_to_dt(now))
                .execute(&mut *tx)
                .await
                .map_err(registration_db_error)?;
        }
        tx.commit().await.map_err(registration_db_error)?;
        Ok(true)
    }

    pub async fn request_password_reset(
        &self,
        email: &str,
        now: i64,
    ) -> PgAuthResult<Option<String>> {
        self.signup_policy.require_password_auth()?;
        SignupPolicy::check_address(email)?;
        let email = normalize_email(email)?;
        let Some(user) = self
            .user_by_email(&email)
            .await?
            .filter(|user| !user.is_deactivated())
        else {
            return Ok(None);
        };
        let token = generate_session_token()
            .map_err(|_| AuthError::internal("Could not issue password reset"))?;
        let identifier = reset_password_identifier(&token);
        let address = format!("{RESET_ADDRESS_PREFIX}{identifier}");
        let mut tx = self.pool.begin().await.map_err(registration_db_error)?;
        // Keep the primary reset row readable by both versions.
        for (key, value) in [(&identifier, &user.id), (&address, &email)] {
            sqlx::query(INSERT_VERIFICATION_SQL)
                .bind(deterministic_verification_id(key))
                .bind(key)
                .bind(value)
                .bind(unix_to_dt(now + RESET_TOKEN_EXPIRES_IN_SECONDS))
                .bind(unix_to_dt(now))
                .bind(unix_to_dt(now))
                .execute(&mut *tx)
                .await
                .map_err(registration_db_error)?;
        }
        tx.commit().await.map_err(registration_db_error)?;
        Ok(Some(token))
    }

    pub async fn reset_password(
        &self,
        token: &str,
        new_password: &str,
        now: i64,
    ) -> PgAuthResult<()> {
        self.reset_password_with_limits(token, new_password, || now, &AuthRateLimits::default())
            .await
            .map_err(AuthRouteError::into_auth_error)
    }

    pub(crate) async fn reset_password_with_limits(
        &self,
        token: &str,
        new_password: &str,
        clock: impl Fn() -> i64,
        limits: &AuthRateLimits,
    ) -> Result<(), AuthRouteError> {
        self.signup_policy.require_password_auth()?;
        validate_password(new_password)?;
        let identifier = reset_password_identifier(token);
        let legacy = format!("{RESET_IDENTIFIER_PREFIX}{}", hash_session_token(token));
        let address = format!("{RESET_ADDRESS_PREFIX}{identifier}");
        let found = sqlx::query(RESET_LOOKUP_SQL)
            .bind(&identifier)
            .bind(&legacy)
            .fetch_optional(&self.pool)
            .await
            .map_err(registration_db_error)?
            .ok_or_else(AuthError::invalid_token)?;
        let id: String = found.try_get("id").map_err(registration_db_error)?;
        let expires = utc_timestamp(&found, "expiresAt").map_err(registration_db_error)?;
        let password_hash = if expires > unix_to_dt(clock()) {
            Some(new_password_hash(new_password).await?)
        } else {
            None
        };
        let mut tx = self.pool.begin().await.map_err(registration_db_error)?;
        let reset = sqlx::query(PROOF_FOR_UPDATE_SQL)
            .bind(&identifier)
            .bind(&legacy)
            .fetch_optional(&mut *tx)
            .await
            .map_err(registration_db_error)?
            .ok_or_else(AuthError::invalid_token)?;
        let expires = utc_timestamp(&reset, "expiresAt").map_err(registration_db_error)?;
        let locked_id: &str = reset.try_get("id").map_err(registration_db_error)?;
        if locked_id != id {
            return Err(AuthError::invalid_token().into());
        }
        let user_id: &str = reset.try_get("value").map_err(registration_db_error)?;
        let now = clock();
        if expires <= unix_to_dt(now) {
            consume_reset_records(&mut tx, &identifier, &legacy, &address).await?;
            tx.commit().await.map_err(registration_db_error)?;
            return Err(AuthError::invalid_token().into());
        }
        let password_hash = password_hash.ok_or_else(AuthError::invalid_token)?;
        let mut user = lock_user(&mut tx, user_id)
            .await?
            .filter(|user| !user.is_deactivated() && !rakazo_auth::is_messaging_email(&user.email))
            .ok_or_else(AuthError::invalid_token)?;
        let bound_email: Option<String> =
            sqlx::query_scalar(r#"SELECT "value" FROM "verification" WHERE "identifier" = $1"#)
                .bind(&address)
                .fetch_optional(&mut *tx)
                .await
                .map_err(registration_db_error)?;
        let valid_address = match bound_email {
            Some(email) => email == user.email,
            // A legacy token has no address. Do not certify a profile changed since issuance.
            None => {
                let issued =
                    optional_utc_timestamp(&reset, "createdAt").map_err(registration_db_error)?;
                sqlx::query_scalar(
                    r#"SELECT COALESCE("updatedAt" <= $2, false) FROM "user" WHERE "id" = $1"#,
                )
                .bind(user_id)
                .bind(issued)
                .fetch_one(&mut *tx)
                .await
                .map_err(registration_db_error)?
            }
        };
        if !valid_address {
            return Err(AuthError::invalid_token().into());
        }
        let now = clock();
        if expires <= unix_to_dt(now) {
            consume_reset_records(&mut tx, &identifier, &legacy, &address).await?;
            tx.commit().await.map_err(registration_db_error)?;
            return Err(AuthError::invalid_token().into());
        }
        self.set_registration_system_context(&mut tx).await?;
        // ACC-13 E6: every sign-in ends here — page apps end in the
        // transaction (session_end), paired computers are revoked
        // after the commit.
        let ended_devices: Vec<rakazo_db::paired_devices::ReleaseDevice> = if !user.email_verified {
            prove_mailbox(&mut tx, &mut user, now).await?
        } else {
            let devices = crate::session_end::in_tx(
                &mut tx,
                &crate::session_end::SessionChange::AllEnded { user_id },
            )
            .await
            .map_err(|error| AuthError::internal(error.to_string()))?;
            sqlx::query(DELETE_USER_SESSIONS_SQL)
                .bind(user_id)
                .execute(&mut *tx)
                .await
                .map_err(registration_db_error)?;
            mark_address_verified(&mut tx, user_id, now).await?;
            devices
        };
        let updated = sqlx::query(UPDATE_ACCOUNT_PASSWORD_SQL)
            .bind(user_id)
            .bind(&password_hash)
            .bind(unix_to_dt(now))
            .execute(&mut *tx)
            .await
            .map_err(registration_db_error)?;
        if updated.rows_affected() == 0 {
            sqlx::query(INSERT_ACCOUNT_SQL)
                .bind(new_id("account"))
                .bind(user_id)
                .bind(user_id)
                .bind(&password_hash)
                .bind(unix_to_dt(now))
                .bind(unix_to_dt(now))
                .execute(&mut *tx)
                .await
                .map_err(registration_db_error)?;
        }
        consume_reset_records(&mut tx, &identifier, &legacy, &address).await?;
        limits.clear_postgres_password(&mut tx, &user.email).await?;
        tx.commit().await.map_err(registration_db_error)?;
        if let Err(error) = crate::session_end::after_commit(
            &self.pool,
            &crate::paired_devices::NoLiveDevices,
            &rakazo_db::security_events::Caller::default(),
            &crate::session_end::SessionChange::AllEnded { user_id },
            ended_devices,
        )
        .await
        {
            tracing::warn!(error = %error, "user device revocation failed");
        }
        limits.forget_password_refusal(&user.email);
        Ok(())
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
        self.signup_policy.require_password_auth()?;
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
        self.verify_otp_request(email, code, name, now, None)
            .await
            .map(|(user, token, session, _)| (user, token, session))
    }

    pub(crate) async fn verify_otp_request(
        &self,
        email: &str,
        code: &str,
        name: Option<&str>,
        now: i64,
        headers: Option<&HeaderMap>,
    ) -> PgAuthResult<(UserRecord, String, SessionRecord, bool)> {
        self.signup_policy.require_password_auth()?;
        SignupPolicy::check_address(email)?;
        let email = normalize_email(email)?;
        let identifier = sign_in_otp_identifier(&email);
        let legacy = legacy_otp_identifier(&email);
        let mut tx = self.pool.begin().await.map_err(registration_db_error)?;
        let user_id = sqlx::query_scalar::<_, String>(LOCK_USER_BY_EMAIL_SQL)
            .bind(&email)
            .fetch_optional(&mut *tx)
            .await
            .map_err(registration_db_error)?;
        let existing = match user_id.as_deref() {
            Some(id) => user_on(&mut tx, id).await?,
            None => None,
        };
        let admitted = if existing.is_none() {
            Some(self.signup_policy.admit_email_code(&email, headers)?)
        } else {
            None
        };
        let row = sqlx::query(PROOF_FOR_UPDATE_SQL)
            .bind(&identifier)
            .bind(&legacy)
            .fetch_optional(&mut *tx)
            .await
            .map_err(registration_db_error)?
            .ok_or_else(AuthError::otp_invalid)?;
        let row_identifier: &str = row.try_get("identifier").map_err(registration_db_error)?;
        let value: &str = row.try_get("value").map_err(registration_db_error)?;
        let expires = utc_timestamp(&row, "expiresAt").map_err(registration_db_error)?;
        let mut stored = otp_from_stored_value(row_identifier, value, dt_to_unix(expires))?;
        let failure = if stored.attempts_remaining == 0 {
            Some(self.signup_policy.otp_attempts_exhausted(&email, headers))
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
            Some(self.signup_policy.otp_attempts_exhausted(&email, headers))
        } else {
            None
        };
        delete_email_codes(&mut tx, &identifier, &legacy).await?;
        if let Some(error) = failure {
            tx.commit().await.map_err(registration_db_error)?;
            return Err(error);
        }
        let existing_account = admitted.is_none();
        let mut ended_devices: Vec<rakazo_db::paired_devices::ReleaseDevice> = Vec::new();
        let user = if let Some(admitted) = admitted {
            let user = crate::auth_routes::otp_user(admitted, name, now);
            if !insert_registered_user(&mut tx, &user).await? {
                return Err(AuthError::otp_invalid());
            }
            user
        } else {
            let mut user = existing.ok_or_else(AuthError::otp_invalid)?;
            if user.is_deactivated() {
                tx.commit().await.map_err(registration_db_error)?;
                return Err(AuthError::account_deactivated());
            }
            if !user.email_verified {
                self.set_registration_system_context(&mut tx).await?;
                ended_devices = prove_mailbox(&mut tx, &mut user, now).await?;
            }
            user
        };
        let (token, session) = self.insert_session_on(&mut tx, &user, None, now).await?;
        tx.commit().await.map_err(registration_db_error)?;
        crate::product_mail::welcome_after_session(&user.id).await;
        if !ended_devices.is_empty()
            && let Err(error) = crate::session_end::after_commit(
                &self.pool,
                &crate::paired_devices::NoLiveDevices,
                &rakazo_db::security_events::Caller::default(),
                &crate::session_end::SessionChange::AllEnded { user_id: &user.id },
                ended_devices,
            )
            .await
        {
            tracing::warn!(error = %error, "user device revocation failed");
        }
        Ok((user, token, session, existing_account))
    }
}

async fn consume_reset_records(
    conn: &mut sqlx::PgConnection,
    identifier: &str,
    legacy: &str,
    address: &str,
) -> PgAuthResult<()> {
    sqlx::query(r#"DELETE FROM "verification" WHERE "identifier" IN ($1, $2, $3)"#)
        .bind(identifier)
        .bind(legacy)
        .bind(address)
        .execute(conn)
        .await
        .map_err(registration_db_error)?;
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

pub(super) async fn lock_user(
    conn: &mut sqlx::PgConnection,
    user_id: &str,
) -> PgAuthResult<Option<UserRecord>> {
    let locked = sqlx::query_scalar::<_, String>(LOCK_USER_BY_ID_SQL)
        .bind(user_id)
        .fetch_optional(&mut *conn)
        .await
        .map_err(registration_db_error)?;
    match locked {
        Some(id) => user_on(conn, &id).await,
        None => Ok(None),
    }
}

async fn user_on(conn: &mut sqlx::PgConnection, id: &str) -> PgAuthResult<Option<UserRecord>> {
    sqlx::query(USER_BY_ID_SQL)
        .bind(id)
        .fetch_optional(conn)
        .await
        .map_err(registration_db_error)?
        .as_ref()
        .map(row_to_user)
        .transpose()
}

async fn prove_mailbox(
    conn: &mut sqlx::PgConnection,
    user: &mut UserRecord,
    now: i64,
) -> PgAuthResult<Vec<rakazo_db::paired_devices::ReleaseDevice>> {
    // ACC-13 E6: the mailbox proof ends every sign-in (and the
    // person's page apps) in this transaction; the caller revokes
    // the paired computers after its commit.
    let ended_devices = crate::session_end::in_tx(
        conn,
        &crate::session_end::SessionChange::AllEnded { user_id: &user.id },
    )
    .await
    .map_err(|error| AuthError::internal(error.to_string()))?;
    for sql in [
        DELETE_USER_SESSIONS_SQL,
        r#"DELETE FROM "account" WHERE "userId" = $1"#,
        r#"DELETE FROM "passkey" WHERE "userId" = $1"#,
        r#"DELETE FROM "messaging_identities" WHERE "userId" = $1"#,
        r#"DELETE FROM "messaging_link_codes" WHERE "userId" = $1"#,
        r#"DELETE FROM "api_keys" WHERE "referenceId" = $1"#,
    ] {
        sqlx::query(sql)
            .bind(&user.id)
            .execute(&mut *conn)
            .await
            .map_err(registration_db_error)?;
    }
    // ACC-13 E6: the collected devices revoke by their ended
    // sign-in here (revokedBy + event, R3); the caller's
    // after_commit then finds them already revoked.
    for device in &ended_devices {
        rakazo_db::paired_devices::revoke_on(
            conn,
            &rakazo_db::security_events::Caller::default(),
            &device.id,
            &user.id,
            rakazo_db::paired_devices::RevokeBy::Session,
            Some(device.session_id.as_deref()),
        )
        .await
        .map_err(|error| AuthError::internal(error.to_string()))?;
    }
    mark_address_verified(conn, &user.id, now).await?;
    user.email_verified = true;
    user.password_hash = None;
    user.updated_at_unix = now;
    Ok(ended_devices)
}

#[cfg(test)]
impl PgAuthStore {
    pub(crate) async fn prove_mailbox_for_test(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        user_id: &str,
        now: i64,
    ) -> PgAuthResult<()> {
        let mut user = lock_user(tx, user_id)
            .await?
            .ok_or_else(AuthError::unauthorized)?;
        self.set_registration_system_context(tx).await?;
        prove_mailbox(tx, &mut user, now).await?;
        Ok(())
    }
}

async fn mark_address_verified(
    conn: &mut sqlx::PgConnection,
    user_id: &str,
    now: i64,
) -> PgAuthResult<()> {
    sqlx::query(MARK_ADDRESS_VERIFIED_SQL)
        .bind(user_id)
        .bind(unix_to_dt(now))
        .execute(conn)
        .await
        .map_err(registration_db_error)?;
    Ok(())
}

fn directory_claim_key(user_id: &str) -> String {
    format!("{DIRECTORY_CLAIM_PREFIX}{user_id}")
}

pub(super) async fn allow_initial_directory_claim(
    conn: &mut sqlx::PgConnection,
    user_id: &str,
    now: i64,
) -> PgAuthResult<()> {
    let key = directory_claim_key(user_id);
    sqlx::query(
        r#"INSERT INTO "verification"
        ("id", "identifier", "value", "expiresAt", "createdAt", "updatedAt")
        VALUES ($1, $2, $3, $4, $5, $5)"#,
    )
    .bind(deterministic_verification_id(&key))
    .bind(key)
    .bind(user_id)
    .bind(unix_to_dt(DIRECTORY_CLAIM_EXPIRY))
    .bind(unix_to_dt(now))
    .execute(conn)
    .await
    .map_err(registration_db_error)?;
    Ok(())
}

pub(super) async fn close_initial_directory_claim(
    conn: &mut sqlx::PgConnection,
    user_id: &str,
    now: i64,
) -> PgAuthResult<()> {
    let key = directory_claim_key(user_id);
    // Remember a first sign-in even if the session ends before workspace setup.
    sqlx::query(
        r#"INSERT INTO "verification" ("id", "identifier", "value", "expiresAt", "createdAt", "updatedAt")
           SELECT $1, $2, $3, $4, $5, $5
           WHERE EXISTS (SELECT 1 FROM "scim_subjects" WHERE "userId" = $6 AND "profileSourceId" IS NOT NULL)
           ON CONFLICT ("id") DO UPDATE SET "value" = EXCLUDED."value", "updatedAt" = EXCLUDED."updatedAt"
           WHERE "verification"."value" <> EXCLUDED."value""#,
    )
    .bind(deterministic_verification_id(&key))
    .bind(key)
    .bind(DIRECTORY_SIGNED_IN)
    .bind(unix_to_dt(DIRECTORY_CLAIM_EXPIRY))
    .bind(unix_to_dt(now))
    .bind(user_id)
    .execute(conn)
    .await
    .map_err(registration_db_error)?;
    Ok(())
}

pub(super) async fn directory_claimable(
    conn: &mut sqlx::PgConnection,
    user_id: &str,
) -> PgAuthResult<bool> {
    let key = directory_claim_key(user_id);
    // The caller locks the active account while inspecting both legacy and current records.
    sqlx::query_scalar(r#"SELECT
        EXISTS (SELECT 1 FROM "scim_subjects" WHERE "userId" = $1 AND "profileSourceId" IS NOT NULL)
        AND NOT EXISTS (SELECT 1 FROM "verification" WHERE "id" = $2 AND "value" = $3)
        AND NOT EXISTS (SELECT 1 FROM "session" WHERE "userId" = $1)
        AND NOT EXISTS (SELECT 1 FROM "space_members" WHERE "userId" = $1 AND "spaceId" <> $4)
        AND NOT EXISTS (SELECT 1 FROM "bots" WHERE "userId" = $1)
        AND NOT EXISTS (SELECT 1 FROM "security_events" WHERE "userId" = $1 AND "type" = 'auth.sign_in')
        AND NOT EXISTS (SELECT 1 FROM "passkey" WHERE "userId" = $1)
        AND NOT EXISTS (SELECT 1 FROM "account" WHERE "userId" = $1
            AND ("providerId" <> 'credential' OR "password" IS NOT NULL))"#)
        .bind(user_id)
        .bind(deterministic_verification_id(&key))
        .bind(DIRECTORY_SIGNED_IN)
        // Every account gets its home at creation, so only the home's content is a sign of use.
        .bind(crate::auth_home_pg::home_space_id(user_id))
        .fetch_one(conn)
        .await
        .map_err(registration_db_error)
}
