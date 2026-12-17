use super::*;
use crate::auth_routes::{
    OAuthProfile, SocialAdmission, SocialCallbackError, admit_existing_social, now_unix,
    refresh_oidc_email, validate_social_link,
};

impl PgAuthStore {
    pub async fn upsert_oauth_account(&self, record: &OauthAccountRecord) -> PgAuthResult<()> {
        let mut tx = self.pool.begin().await.map_err(registration_db_error)?;
        lock_oauth_subject(&mut tx, record).await?;
        lock_user(&mut tx, &record.user_id)
            .await?
            .ok_or_else(AuthError::unauthorized)?;
        let existing = oauth_account_on(&mut tx, record).await?;
        self.save_oauth_account(&mut tx, record, existing.as_ref())
            .await?;
        tx.commit().await.map_err(registration_db_error)
    }

    async fn save_oauth_account(
        &self,
        conn: &mut sqlx::PgConnection,
        record: &OauthAccountRecord,
        existing: Option<&OauthAccountRecord>,
    ) -> PgAuthResult<()> {
        let record = self.sealed(record);
        let now = unix_to_dt(record.updated_at_unix);
        if let Some(existing) = existing {
            if existing.user_id != record.user_id {
                return Err(AuthError::oauth_account_already_linked());
            }
            sqlx::query(UPDATE_OAUTH_ACCOUNT_SQL)
                .bind(&record.user_id)
                .bind(&record.access_token)
                .bind(&record.refresh_token)
                .bind(&record.id_token)
                .bind(&record.scope)
                .bind(now)
                .bind(&record.provider_id)
                .bind(&record.account_id)
                .execute(conn)
                .await
                .map_err(registration_db_error)?;
        } else {
            sqlx::query(INSERT_OAUTH_ACCOUNT_SQL)
                .bind(new_id("account"))
                .bind(&record.account_id)
                .bind(&record.provider_id)
                .bind(&record.user_id)
                .bind(&record.access_token)
                .bind(&record.refresh_token)
                .bind(&record.id_token)
                .bind(&record.scope)
                .bind(unix_to_dt(record.created_at_unix))
                .bind(now)
                .execute(conn)
                .await
                .map_err(registration_db_error)?;
        }
        Ok(())
    }

    pub(crate) async fn create_user_with_oauth(
        &self,
        user: ExternalUser,
        oauth: &OauthAccountRecord,
        now: i64,
    ) -> PgAuthResult<(UserRecord, String, SessionRecord)> {
        let user = user.into_record();
        let mut tx = self.pool.begin().await.map_err(registration_db_error)?;
        lock_oauth_subject(&mut tx, oauth).await?;
        if oauth_account_on(&mut tx, oauth).await?.is_some() {
            return Err(AuthError::user_already_exists());
        }
        if !insert_registered_user(&mut tx, &user).await? {
            return Err(AuthError::user_already_exists());
        }
        self.save_oauth_account(&mut tx, oauth, None).await?;
        let (token, session) = self
            .insert_session_on(&mut tx, &user, Some(&oauth.provider_id), now)
            .await?;
        tx.commit().await.map_err(registration_db_error)?;
        crate::product_mail::welcome_after_session(&user.id).await;
        Ok((user, token, session))
    }

    pub(crate) async fn link_social_profile(
        &self,
        profile: &OAuthProfile,
        record: &OauthAccountRecord,
        session_id: Option<&str>,
    ) -> Result<UserRecord, SocialCallbackError> {
        let link_error = |_| SocialCallbackError("unable_to_link_account");
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(registration_db_error)
            .map_err(link_error)?;
        lock_oauth_subject(&mut tx, record)
            .await
            .map_err(link_error)?;
        let user = match session_id {
            Some(id) => self
                .lock_session_owner(&mut tx, &record.user_id, id, now_unix)
                .await
                .map_err(link_error)?,
            None => lock_user(&mut tx, &record.user_id)
                .await
                .map_err(link_error)?
                .ok_or(SocialCallbackError("unable_to_link_account"))?,
        };
        let existing = oauth_account_on(&mut tx, record)
            .await
            .map_err(link_error)?;
        validate_social_link(&user, profile, existing.as_ref())?;
        if record.has_tokens() || existing.is_none() {
            self.save_oauth_account(&mut tx, record, existing.as_ref())
                .await
                .map_err(link_error)?;
        }
        tx.commit()
            .await
            .map_err(registration_db_error)
            .map_err(link_error)?;
        Ok(user)
    }

    pub(crate) async fn sign_in_existing_social(
        &self,
        profile: &OAuthProfile,
        record: &OauthAccountRecord,
        admission: SocialAdmission<'_>,
        email: Option<&str>,
        now: i64,
    ) -> Result<(UserRecord, String, SessionRecord), SocialCallbackError> {
        let storage = SocialCallbackError::storage;
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(registration_db_error)
            .map_err(storage)?;
        lock_oauth_subject(&mut tx, record).await.map_err(storage)?;
        let mut user = lock_user(&mut tx, &record.user_id)
            .await
            .map_err(storage)?
            .ok_or(SocialCallbackError("unable_to_get_user_info"))?;
        if user.is_deactivated() {
            return Err(SocialCallbackError("ACCOUNT_DEACTIVATED"));
        }

        let linked = oauth_account_on(&mut tx, record).await.map_err(storage)?;
        let (old_email, was_verified) = (user.email.clone(), user.email_verified);
        match admission {
            SocialAdmission::Linked => {
                if !linked
                    .as_ref()
                    .is_some_and(|account| account.user_id == user.id)
                {
                    return Err(SocialCallbackError("account_not_linked"));
                }
                if let Some(email) = email.filter(|_| profile.provider_id == "oidc") {
                    let collision = email_collision_on(&mut tx, &user.id, email)
                        .await
                        .map_err(storage)?;
                    refresh_oidc_email(&mut user, email, profile.email_verified, collision, now)?;
                }
            }
            SocialAdmission::MatchEmail {
                email,
                directory_enabled,
            } => {
                if linked.is_some()
                    || email_collision_on(&mut tx, &user.id, email)
                        .await
                        .map_err(storage)?
                {
                    return Err(SocialCallbackError("account_not_linked"));
                }
                let claimable =
                    if directory_enabled && profile.provider_id == "oidc" && profile.email_verified
                    {
                        self.set_registration_system_context(&mut tx)
                            .await
                            .map_err(storage)?;
                        registration::directory_claimable(&mut tx, &user.id)
                            .await
                            .map_err(storage)?
                    } else {
                        false
                    };
                admit_existing_social(&mut user, profile, email, claimable, now)?;
            }
        }
        if user.email != old_email || user.email_verified != was_verified {
            update_oauth_profile(&mut tx, &user)
                .await
                .map_err(storage)?;
        }
        let bypass =
            record.provider_id == "oidc" && self.oidc_signup_bypass.load(Ordering::Relaxed);
        if let Err(error) = self.signup_policy.check_session(&user, bypass) {
            if was_verified && !user.email_verified {
                tx.commit()
                    .await
                    .map_err(registration_db_error)
                    .map_err(storage)?;
            }
            return Err(storage(error));
        }
        if matches!(admission, SocialAdmission::MatchEmail { .. }) || record.has_tokens() {
            self.save_oauth_account(&mut tx, record, linked.as_ref())
                .await
                .map_err(storage)?;
        }
        let (token, session) = self
            .insert_session_on(&mut tx, &user, Some(&record.provider_id), now)
            .await
            .map_err(storage)?;
        tx.commit()
            .await
            .map_err(registration_db_error)
            .map_err(storage)?;
        crate::product_mail::welcome_after_session(&user.id).await;
        Ok((user, token, session))
    }
}

async fn lock_oauth_subject(
    conn: &mut sqlx::PgConnection,
    record: &OauthAccountRecord,
) -> PgAuthResult<()> {
    let key = format!("oauth:{}:{}", record.provider_id, record.account_id);
    // The shared schema has no unique constraint on provider and subject.
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(key)
        .execute(conn)
        .await
        .map_err(registration_db_error)?;
    Ok(())
}

async fn oauth_account_on(
    conn: &mut sqlx::PgConnection,
    record: &OauthAccountRecord,
) -> PgAuthResult<Option<OauthAccountRecord>> {
    sqlx::query(OAUTH_ACCOUNT_SQL)
        .bind(&record.provider_id)
        .bind(&record.account_id)
        .fetch_optional(conn)
        .await
        .map_err(registration_db_error)?
        .as_ref()
        .map(oauth_row_to_record)
        .transpose()
}

async fn email_collision_on(
    conn: &mut sqlx::PgConnection,
    user_id: &str,
    email: &str,
) -> PgAuthResult<bool> {
    sqlx::query_scalar(
        r#"SELECT EXISTS (
        SELECT 1 FROM "user" WHERE lower("email") = $1 AND "id" <> $2
    )"#,
    )
    .bind(email)
    .bind(user_id)
    .fetch_one(conn)
    .await
    .map_err(registration_db_error)
}

async fn update_oauth_profile(
    conn: &mut sqlx::PgConnection,
    user: &UserRecord,
) -> PgAuthResult<()> {
    sqlx::query(
        r#"UPDATE "user" SET "email" = $2, "emailVerified" = $3, "updatedAt" = $4
        WHERE "id" = $1"#,
    )
    .bind(&user.id)
    .bind(&user.email)
    .bind(user.email_verified)
    .bind(unix_to_dt(user.updated_at_unix))
    .execute(conn)
    .await
    .map_err(registration_db_error)?;
    Ok(())
}
