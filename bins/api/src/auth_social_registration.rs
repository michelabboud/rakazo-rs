use axum::http::HeaderMap;
use rakazo_auth::is_messaging_email;

use super::{
    AuthError, AuthStore, OAuthProfile, OauthAccountRecord, SessionRecord, SignupPolicy,
    SocialCallbackError, SocialOutcome, UserRecord, create_session, normalize_email, now_unix,
};

impl SocialCallbackError {
    pub(crate) fn storage(error: AuthError) -> Self {
        match error.code {
            "EMAIL_VERIFICATION_REQUIRED" | "ACCOUNT_DEACTIVATED" => Self(error.code),
            _ => Self("unable_to_get_user_info"),
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) enum SocialAdmission<'a> {
    Linked,
    MatchEmail {
        email: &'a str,
        directory_enabled: bool,
    },
}

fn linked_profile_email(email: &str) -> Option<String> {
    let email = email.trim().to_lowercase();
    let (local, domain) = email.split_once('@')?;
    (!local.is_empty()
        && !domain.is_empty()
        && !domain.contains('@')
        && !email
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_control()))
    .then_some(email)
}

pub(crate) fn refresh_oidc_email(
    user: &mut UserRecord,
    email: &str,
    verified: bool,
    collision: bool,
    now: i64,
) -> Result<(), SocialCallbackError> {
    if collision {
        return Err(SocialCallbackError("account_not_linked"));
    }
    let same_email = user.email.eq_ignore_ascii_case(email);
    if user.password_hash.is_some() && !same_email {
        return Err(SocialCallbackError("email_does_not_match"));
    }
    if (verified || same_email) && user.email != email {
        user.email = email.to_owned();
        user.updated_at_unix = now;
    }
    if user.email_verified != verified {
        user.email_verified = verified;
        user.updated_at_unix = now;
    }
    Ok(())
}

pub(crate) fn admit_existing_social(
    user: &mut UserRecord,
    profile: &OAuthProfile,
    email: &str,
    directory_claimable: bool,
    now: i64,
) -> Result<(), SocialCallbackError> {
    if !user.email.eq_ignore_ascii_case(email) {
        return Err(SocialCallbackError("account_not_linked"));
    }
    if profile.provider_hosted_verified && user.email_verified {
        return Ok(());
    }
    if profile.provider_id == "oidc" && profile.email_verified && directory_claimable {
        user.email_verified = true;
        user.updated_at_unix = now;
        return Ok(());
    }
    Err(SocialCallbackError("account_not_linked"))
}

pub(crate) fn validate_social_link(
    user: &UserRecord,
    profile: &OAuthProfile,
    existing: Option<&OauthAccountRecord>,
) -> Result<(), SocialCallbackError> {
    if user.is_deactivated()
        || is_messaging_email(&user.email)
        || profile.email.as_deref().is_some_and(is_messaging_email)
    {
        return Err(SocialCallbackError("unable_to_link_account"));
    }
    if let Some(existing) = existing {
        if existing.user_id != user.id {
            return Err(SocialCallbackError(
                "account_already_linked_to_different_user",
            ));
        }
        return Ok(());
    }
    if !profile.email_verified || !user.email_verified {
        return Err(SocialCallbackError("unable_to_link_account"));
    }
    if matches!(profile.provider_id.as_str(), "google" | "apple")
        && !profile
            .email
            .as_deref()
            .is_some_and(|email| user.email.eq_ignore_ascii_case(email.trim()))
    {
        return Err(SocialCallbackError("email_does_not_match"));
    }
    Ok(())
}

impl OauthAccountRecord {
    pub(crate) fn has_tokens(&self) -> bool {
        self.access_token.is_some() || self.refresh_token.is_some() || self.id_token.is_some()
    }
}

impl AuthStore {
    pub(super) fn oauth_record(
        profile: &OAuthProfile,
        user_id: &str,
        now_unix: i64,
    ) -> OauthAccountRecord {
        OauthAccountRecord {
            provider_id: profile.provider_id.clone(),
            account_id: profile.account_id.clone(),
            user_id: user_id.to_string(),
            access_token: profile.tokens.access_token.clone(),
            refresh_token: profile.tokens.refresh_token.clone(),
            id_token: profile.tokens.id_token.clone(),
            scope: profile.tokens.scope.clone(),
            created_at_unix: now_unix,
            updated_at_unix: now_unix,
        }
    }

    /// Account resolution for a verified profile (TS
    /// `validateUserInfo` + Better Auth link/create/sign-in rules,
    /// index.ts:452-526). `link_user_id` is the authenticated linker
    /// from `/link-social` state.
    pub async fn complete_oauth(
        &self,
        profile: &OAuthProfile,
        link_user_id: Option<&str>,
        now_unix: i64,
        headers: &HeaderMap,
    ) -> Result<SocialOutcome, SocialCallbackError> {
        if profile.email.as_deref().is_some_and(is_messaging_email) {
            return Err(SocialCallbackError("EMAIL_NOT_AVAILABLE"));
        }
        if let Some(link_user_id) = link_user_id {
            return self
                .complete_oauth_link(profile, link_user_id, None, now_unix)
                .await;
        }
        let linked = self
            .oauth_account(&profile.provider_id, &profile.account_id)
            .await
            .map_err(SocialCallbackError::storage)?;
        let email = if linked.is_some() {
            profile
                .email
                .as_deref()
                .map(|email| {
                    linked_profile_email(email).ok_or(SocialCallbackError("email_not_found"))
                })
                .transpose()?
        } else {
            let raw = profile
                .email
                .as_deref()
                .ok_or(SocialCallbackError("email_not_found"))?;
            SignupPolicy::check_address(raw).map_err(|_| SocialCallbackError("email_not_found"))?;
            Some(normalize_email(raw).map_err(|_| SocialCallbackError("email_not_found"))?)
        };
        let (user_id, admission) = if let Some(account) = linked {
            (account.user_id, SocialAdmission::Linked)
        } else {
            let email = email
                .as_deref()
                .ok_or(SocialCallbackError("email_not_found"))?;
            let matches = self
                .users_by_email_matches(email)
                .await
                .map_err(SocialCallbackError::storage)?;
            match matches.as_slice() {
                [] => {
                    let (user, raw_token, session) = self
                        .create_social_user(profile, email, headers, now_unix)
                        .await?;
                    return Ok(SocialOutcome::SignedIn {
                        user,
                        raw_token,
                        session,
                        new_user: true,
                    });
                }
                [existing] => (
                    existing.id.clone(),
                    SocialAdmission::MatchEmail {
                        email,
                        directory_enabled: self.scim_token().is_some(),
                    },
                ),
                _ => return Err(SocialCallbackError("account_not_linked")),
            }
        };

        let record = Self::oauth_record(profile, &user_id, now_unix);
        let (user, raw_token, session) = if let Some(pg) = &self.pg {
            pg.sign_in_existing_social(profile, &record, admission, email.as_deref(), now_unix)
                .await?
        } else {
            self.sign_in_existing_social(profile, record, admission, email.as_deref(), now_unix)?
        };
        Ok(SocialOutcome::SignedIn {
            user,
            raw_token,
            session,
            new_user: false,
        })
    }

    fn sign_in_existing_social(
        &self,
        profile: &OAuthProfile,
        mut record: OauthAccountRecord,
        admission: SocialAdmission<'_>,
        email: Option<&str>,
        now: i64,
    ) -> Result<(UserRecord, String, SessionRecord), SocialCallbackError> {
        let mut inner = self.lock();
        let mut user = inner
            .user_by_id(&record.user_id)
            .cloned()
            .ok_or(SocialCallbackError("unable_to_get_user_info"))?;
        if user.is_deactivated() {
            return Err(SocialCallbackError("ACCOUNT_DEACTIVATED"));
        }
        let was_verified = user.email_verified;
        let key = (record.provider_id.clone(), record.account_id.clone());
        let linked = inner.oauth_accounts.get(&key);
        match admission {
            SocialAdmission::Linked => {
                let account = linked
                    .filter(|account| account.user_id == user.id)
                    .ok_or(SocialCallbackError("account_not_linked"))?;
                record.created_at_unix = account.created_at_unix;
                if let Some(email) = email.filter(|_| profile.provider_id == "oidc") {
                    let collision = inner.users_by_email.values().any(|other| {
                        other.id != user.id && other.email.eq_ignore_ascii_case(email)
                    });
                    refresh_oidc_email(&mut user, email, profile.email_verified, collision, now)?;
                }
            }
            SocialAdmission::MatchEmail {
                email,
                directory_enabled,
            } => {
                if linked.is_some()
                    || inner
                        .users_by_email
                        .values()
                        .any(|other| other.id != user.id && other.email.eq_ignore_ascii_case(email))
                {
                    return Err(SocialCallbackError("account_not_linked"));
                }
                let claimable = directory_enabled
                    && inner
                        .scim_subjects
                        .get(&user.id)
                        .is_some_and(Option::is_some)
                    && !inner.directory_signed_in.contains(&user.id)
                    && user.password_hash.is_none()
                    && !inner
                        .sessions_by_hash
                        .values()
                        .any(|session| session.user_id == user.id)
                    && !inner
                        .oauth_accounts
                        .values()
                        .any(|account| account.user_id == user.id)
                    && self
                        .passkey_service()
                        .store()
                        .list_for_user(&user.id)
                        .is_empty();
                admit_existing_social(&mut user, profile, email, claimable, now)?;
            }
        }
        let bypass = self.oidc_bypasses_allowlist(&record.provider_id);
        if let Err(error) = self.signup_policy.check_session(&user, bypass) {
            if was_verified && !user.email_verified {
                // The provider withdrew verification even though this sign-in was refused.
                let current = inner
                    .users_by_id
                    .get(&user.id)
                    .cloned()
                    .and_then(|email| inner.users_by_email.get_mut(&email));
                if let Some(current) = current {
                    current.email_verified = false;
                    current.updated_at_unix = now;
                }
            }
            return Err(SocialCallbackError::storage(error));
        }
        let (token, session) = create_session(&self.signup_policy, &user, bypass, now)
            .map_err(SocialCallbackError::storage)?;
        if let Some(original) = inner
            .users_by_id
            .get(&user.id)
            .filter(|email| **email != user.email)
        {
            let original = original.clone();
            inner.users_by_email.remove(&original);
        }
        inner.insert_user(&user);
        if matches!(admission, SocialAdmission::MatchEmail { .. }) || record.has_tokens() {
            inner
                .oauth_accounts
                .insert(key, self.seal_oauth_record(&record));
        }
        inner.insert_session(&session);
        Ok((user, token, session))
    }

    pub(super) async fn complete_oauth_link(
        &self,
        profile: &OAuthProfile,
        user_id: &str,
        session_id: Option<&str>,
        now: i64,
    ) -> Result<SocialOutcome, SocialCallbackError> {
        let mut record = Self::oauth_record(profile, user_id, now);
        if let Some(pg) = &self.pg {
            let user = pg
                .link_social_profile(profile, &record, session_id)
                .await?;
            return Ok(SocialOutcome::Linked { user });
        }
        let mut inner = self.lock();
        let target = match session_id {
            Some(session) => self
                .require_live_session(&inner, user_id, session, now_unix())
                .map_err(|_| SocialCallbackError("unable_to_link_account"))?,
            None => inner
                .user_by_id(user_id)
                .cloned()
                .ok_or(SocialCallbackError("unable_to_link_account"))?,
        };
        let key = (record.provider_id.clone(), record.account_id.clone());
        let existing = inner.oauth_accounts.get(&key);
        validate_social_link(&target, profile, existing)?;
        if let Some(existing) = existing {
            record.created_at_unix = existing.created_at_unix;
        }
        if record.has_tokens() || existing.is_none() {
            inner
                .oauth_accounts
                .insert(key, self.seal_oauth_record(&record));
        }
        Ok(SocialOutcome::Linked { user: target })
    }
}
