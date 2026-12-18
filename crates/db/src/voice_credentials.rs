//! A person's voice connections and their chosen default
//! (MTG-12 core, read here for MTG-16 tool access and MTG-17's
//! call agent): the default in the settings copy that
//! applies, or none. TS source:
//! `packages/db/src/models/voice-credentials.ts`
//! (`findDefaultVoiceCredential`).

use sqlx::{PgConnection, PgPool, Row};

use rakazo_contracts::spaces::{SettingsScope, SpaceSetting};

use crate::error::Result;
use crate::settings_scope::settings_target;

/// The default voice connection as the phone surface reads
/// it: provider, the preference's voice and speech model,
/// and the credential's secret row.
#[derive(Clone, Debug)]
pub struct DefaultVoiceCredential {
    pub credential_id: String,
    pub provider: String,
    pub secret_id: String,
    pub voice_id: String,
    pub speech_model: String,
}

/// The default voice credential in the copy that applies
/// (account, or the space override), with the stored voice
/// choice. `None` when the person has no default.
pub async fn find_default_voice_credential(
    conn: &mut PgConnection,
    user_id: &str,
    space_id: &str,
) -> Result<Option<DefaultVoiceCredential>> {
    let scope = settings_target(conn, space_id, user_id, SpaceSetting::Voice, None).await?;
    let (table, owner_sql, bind_space) = match scope {
        SettingsScope::Account => ("user_voice_preferences", r#"p."userId" = $1"#, false),
        SettingsScope::Space => (
            "space_voice_preferences",
            r#"p."spaceId" = $1 AND p."userId" = $2"#,
            true,
        ),
    };
    let sql = format!(
        r#"SELECT c.id AS credential_id, c.provider, c."secretId" AS secret_id,
                  p."voiceId" AS voice_id, p."speechModel" AS speech_model
             FROM {table} p JOIN user_voice_credentials c ON c.id = p."credentialId"
             WHERE {owner_sql} AND p."isDefault"
             ORDER BY p."isDefault" DESC, p."updatedAt" DESC, p."credentialId" DESC
             LIMIT 1"#
    );
    let mut query = sqlx::query(sqlx::AssertSqlSafe(sql.as_str()));
    query = if bind_space {
        query.bind(space_id).bind(user_id)
    } else {
        query.bind(user_id)
    };
    let row = query.fetch_optional(&mut *conn).await?;
    row.as_ref()
        .map(|row| {
            Ok(DefaultVoiceCredential {
                credential_id: row.try_get("credential_id")?,
                provider: row.try_get("provider")?,
                secret_id: row.try_get("secret_id")?,
                voice_id: row.try_get::<Option<String>, _>("voice_id")?.unwrap_or_default(),
                speech_model: row
                    .try_get::<Option<String>, _>("speech_model")?
                    .unwrap_or_default(),
            })
        })
        .transpose()
}

/// Pool-facing twin of [`find_default_voice_credential`].
pub async fn find_default_voice_credential_pool(
    pool: &PgPool,
    user_id: &str,
    space_id: &str,
) -> Result<Option<DefaultVoiceCredential>> {
    let mut conn = pool.acquire().await?;
    find_default_voice_credential(&mut conn, user_id, space_id).await
}

/// Whether the person has any voice credential at all (the
/// `phoneCallsEnabled` gate of MTG-16 H5 names a credential
/// row, default or not).
pub async fn has_any_voice_credential(
    conn: &mut PgConnection,
    user_id: &str,
) -> Result<bool> {
    let found: Option<String> =
        sqlx::query_scalar(r#"SELECT id FROM user_voice_credentials WHERE "userId" = $1 LIMIT 1"#)
            .bind(user_id)
            .fetch_optional(&mut *conn)
            .await?;
    Ok(found.is_some())
}
