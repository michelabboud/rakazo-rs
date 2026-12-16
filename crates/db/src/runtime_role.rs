//! Runtime login and rights (OPS-2 R1-R11).
//! TS source: ~/projects/rakazo/packages/db/src/database/database-access.ts
//!
//! Creates or updates the login named in `DATABASE_URL`, gives the
//! `rakazo_app` group its grants, and registers the login's row-level
//! security bypass key. Runs as the migration (owner) role, after
//! migrations, so a password change in `DATABASE_URL` takes effect on
//! the next deploy. A login that is a superuser or bypasses RLS is
//! left alone and reported instead. Neither the password nor the key
//! is ever printed or logged.

use sqlx::PgPool;
use sqlx::postgres::PgPoolOptions;
use unicode_normalization::UnicodeNormalization as _;

use crate::error::{DbError, Result};
use crate::row_security::{connection_credentials, hmac_sha256, rls_bypass_key};

/// The NOLOGIN group role holding the runtime grants.
pub const RUNTIME_ROLE: &str = "rakazo_app";

const RUNTIME_LOGIN_FAILED_WARNING: &str =
    "Could not log in with DATABASE_URL, so its row-level security bypass key was not registered.";
const NO_BYPASS_KEY_WARNING: &str = "DATABASE_URL has no password, so SQL run for one tenant \
     could turn on the cross-tenant bypass. Give the runtime login a password.";

/// Outcome of [`provision_runtime_role`]: a warning the caller prints
/// as `WARNING: <text>` (OPS-2 M4), or nothing on a clean provision.
#[derive(Debug, Default)]
pub struct RuntimeRoleOutcome {
    pub warning: Option<String>,
}

/// Create or update the runtime login named in `runtime_url` and give
/// it the runtime grants, then register its bypass key. `migration`
/// is a pool connected as the migration (owner) role.
pub async fn provision_runtime_role(
    migration: &PgPool,
    runtime_url: &str,
) -> Result<RuntimeRoleOutcome> {
    let credentials = connection_credentials(Some(runtime_url));
    let login = credentials.user;
    if login.is_empty() {
        return Err(DbError::Message(
            "DATABASE_URL must name the runtime login".to_owned(),
        ));
    }
    let provisioned = provision_with(migration, &login, &credentials.password).await?;
    if let Some(warning) = provisioned.warning {
        return Ok(RuntimeRoleOutcome {
            warning: Some(warning),
        });
    }
    // A key from a password the login does not have would lock out the
    // running release (R9).
    let runtime_options: sqlx::postgres::PgConnectOptions = runtime_url
        .parse()
        .map_err(|error| DbError::Message(format!("invalid DATABASE_URL: {error}")))?;
    let runtime_pool = PgPoolOptions::new()
        .max_connections(1)
        .connect_lazy_with(runtime_options);
    let connected = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        runtime_pool.acquire(),
    )
    .await
    .map(|acquired| acquired.is_ok())
    .unwrap_or(false);
    runtime_pool.close().await;
    if !connected {
        return Ok(RuntimeRoleOutcome {
            warning: Some(RUNTIME_LOGIN_FAILED_WARNING.to_owned()),
        });
    }
    if rls_bypass_key(Some(runtime_url)).is_empty() {
        // With no digest stored, the policies accept the keyless
        // bypass this login sends (R10).
        sqlx::query("DELETE FROM rakazo_private.rls_bypass_keys")
            .execute(migration)
            .await?;
        return Ok(RuntimeRoleOutcome {
            warning: Some(NO_BYPASS_KEY_WARNING.to_owned()),
        });
    }
    store_bypass_key(migration, runtime_url).await?;
    Ok(RuntimeRoleOutcome::default())
}

/// Register the runtime login's bypass key digest, deleting every
/// other digest in the same statement, so the table is never empty
/// (an empty table would accept the bypass setting alone) (R11).
async fn store_bypass_key(migration: &PgPool, runtime_url: &str) -> Result<()> {
    sqlx::query(
        "WITH stored AS ( \
             INSERT INTO rakazo_private.rls_bypass_keys (digest) \
             VALUES (sha256(convert_to($1, 'UTF8'))) \
             ON CONFLICT (digest) DO NOTHING \
         ) \
         DELETE FROM rakazo_private.rls_bypass_keys \
         WHERE digest <> sha256(convert_to($1, 'UTF8'))",
    )
    .bind(rls_bypass_key(Some(runtime_url)))
    .execute(migration)
    .await?;
    Ok(())
}

async fn provision_with(
    owner: &PgPool,
    login: &str,
    password: &str,
) -> Result<RuntimeRoleOutcome> {
    // The migration creates the role and grants too; repeating them
    // here covers a restore into a fresh cluster (roles are not in a
    // database dump) and tables another role created.
    let group_exists: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = $1)")
            .bind(RUNTIME_ROLE)
            .fetch_one(owner)
            .await?;
    if !group_exists {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "CREATE ROLE {RUNTIME_ROLE} NOLOGIN NOSUPERUSER NOBYPASSRLS NOCREATEDB NOCREATEROLE"
        )))
        .execute(owner)
        .await
        .map_err(|error| {
            DbError::Message(format!(
                "Could not create role {RUNTIME_ROLE}; the migration role needs CREATEROLE, \
                 or create it NOLOGIN NOBYPASSRLS yourself ({error})"
            ))
        })?;
    }
    grant_runtime_rights(owner).await?;
    grant_job_queue(owner).await?;

    let existing: Option<(bool, bool)> = sqlx::query_as(
        "SELECT rolsuper, rolbypassrls FROM pg_roles WHERE rolname = $1",
    )
    .bind(login)
    .fetch_optional(owner)
    .await?;
    if let Some((superuser, bypassrls)) = existing
        && (superuser || bypassrls)
    {
        return Ok(RuntimeRoleOutcome {
            warning: Some(format!(
                "DATABASE_URL logs in as {login}, which {} row-level security is not enforced.",
                if superuser {
                    "is a superuser;"
                } else {
                    "bypasses row-level security;"
                }
            )),
        });
    }
    let (can, admin_superuser): (bool, bool) = sqlx::query_as(
        "SELECT rolsuper OR rolcreaterole, rolsuper FROM pg_roles \
         WHERE rolname = current_user",
    )
    .fetch_one(owner)
    .await?;
    let _ = can;
    // A login an administrator already created and granted rakazo_app
    // (inheritably, so it can use the grants without SET ROLE) is used
    // as it is when this role may not change it.
    let provisioned = existing.is_some()
        && sqlx::query_scalar::<_, bool>("SELECT pg_has_role($1, $2, 'USAGE')")
            .bind(login)
            .bind(RUNTIME_ROLE)
            .fetch_one(owner)
            .await
            .unwrap_or(false);
    let cannot_change = || {
        DbError::Message(format!(
            "The migration role cannot create or change {login}. \
             Create it (LOGIN NOBYPASSRLS) and GRANT {RUNTIME_ROLE} TO it, then deploy again."
        ))
    };
    let name = escape_identifier(login);
    let secret = if password.is_empty() {
        String::new()
    } else {
        format!(" PASSWORD {}", escape_literal(&scram_sha256_verifier(password)?))
    };
    // Only a superuser may set SUPERUSER, BYPASSRLS or REPLICATION,
    // even to false. A CREATEROLE owner leaves them at their defaults
    // (off), and a login that already has one of them was returned above.
    let limits = if admin_superuser {
        " NOSUPERUSER NOBYPASSRLS NOCREATEDB NOCREATEROLE NOREPLICATION"
    } else {
        ""
    };
    let statement = if existing.is_none() {
        format!("CREATE ROLE {name} LOGIN{secret}{limits}")
    } else {
        format!("ALTER ROLE {name} LOGIN{secret}{limits}")
    };
    match sqlx::query(sqlx::AssertSqlSafe(statement)).execute(owner).await {
        Ok(_) => {}
        Err(error) => {
            let denied = error
                .as_database_error()
                .and_then(|db| db.code())
                .as_deref()
                == Some("42501");
            if denied && provisioned {
                return Ok(RuntimeRoleOutcome::default());
            }
            if denied {
                return Err(cannot_change());
            }
            return Err(error.into());
        }
    }
    if login != RUNTIME_ROLE {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "GRANT {RUNTIME_ROLE} TO {name}"
        )))
        .execute(owner)
        .await?;
    }
    Ok(RuntimeRoleOutcome::default())
}

/// The grants the runtime group needs, repeated on every run (R4).
async fn grant_runtime_rights(owner: &PgPool) -> Result<()> {
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "GRANT USAGE ON SCHEMA public TO {RUNTIME_ROLE}; \
         GRANT SELECT, INSERT, UPDATE, DELETE ON ALL TABLES IN SCHEMA public TO {RUNTIME_ROLE}; \
         GRANT USAGE, SELECT ON ALL SEQUENCES IN SCHEMA public TO {RUNTIME_ROLE}; \
         ALTER DEFAULT PRIVILEGES IN SCHEMA public \
           GRANT SELECT, INSERT, UPDATE, DELETE ON TABLES TO {RUNTIME_ROLE}; \
         ALTER DEFAULT PRIVILEGES IN SCHEMA public \
           GRANT USAGE, SELECT ON SEQUENCES TO {RUNTIME_ROLE}; \
         DO $$ BEGIN \
           IF to_regclass('public.\"_prisma_migrations\"') IS NOT NULL THEN \
             REVOKE ALL ON TABLE public.\"_prisma_migrations\" FROM {RUNTIME_ROLE}; \
           END IF; \
           IF to_regclass('public.\"rakazo_schema_migrations\"') IS NOT NULL THEN \
             REVOKE INSERT, UPDATE, DELETE \
               ON TABLE public.\"rakazo_schema_migrations\" FROM {RUNTIME_ROLE}; \
           END IF; \
         END $$; \
         REVOKE UPDATE ON TABLE \"security_events\" FROM {RUNTIME_ROLE}; \
         REVOKE UPDATE ON TABLE \"audit_events\" FROM {RUNTIME_ROLE}; \
         DO $$ BEGIN \
           IF to_regprocedure('public.app_vault_item_unrestricted(text)') IS NOT NULL THEN \
             GRANT EXECUTE ON FUNCTION public.app_vault_item_unrestricted(text) TO {RUNTIME_ROLE}; \
           END IF; \
           IF to_regprocedure('public.app_vault_run_unrestricted(text,text)') IS NOT NULL THEN \
             GRANT EXECUTE ON FUNCTION public.app_vault_run_unrestricted(text, text) TO {RUNTIME_ROLE}; \
           END IF; \
           IF to_regprocedure('public.app_organization_item(text)') IS NOT NULL THEN \
             GRANT EXECUTE ON FUNCTION public.app_organization_item(text) TO {RUNTIME_ROLE}; \
           END IF; \
           IF to_regprocedure('public.app_manage_organization_item(text)') IS NOT NULL THEN \
             GRANT EXECUTE ON FUNCTION public.app_manage_organization_item(text) TO {RUNTIME_ROLE}; \
           END IF; \
         END $$; \
         DO $$ BEGIN \
           EXECUTE format('GRANT CONNECT ON DATABASE %I TO {RUNTIME_ROLE}', current_database()); \
         END $$"
    )))
    .execute(owner)
    .await?;
    Ok(())
}

/// Policy on each graphile-worker table that lets the runtime role use
/// the job queue (TS `grantJobQueue`): the graphile-worker schema is
/// installed by the job queue migration, so its grants cannot live in
/// the base dump. Recreated on each run for every RLS table that does
/// not already carry exactly this policy. The same policy on the Rust
/// queue table and the trigger functions' read access to
/// `rakazo_queue_owner` (OPS-2 S3/S5) are applied here too, for the
/// same reason: on a fresh database the `rakazo_app` group does not
/// exist yet when step 0010 runs, and this provision runs after it.
async fn grant_job_queue(owner: &PgPool) -> Result<()> {
    sqlx::query(
        "DO $$ \
         DECLARE \
           queue_table regclass; \
         BEGIN \
           IF to_regclass('public.rakazo_jobs') IS NOT NULL THEN \
             EXECUTE 'DROP POLICY IF EXISTS rakazo_app_queue ON public.rakazo_jobs'; \
             EXECUTE 'CREATE POLICY rakazo_app_queue ON public.rakazo_jobs \
                      FOR ALL TO rakazo_app USING (true) WITH CHECK (true)'; \
           END IF; \
           IF to_regclass('public.rakazo_queue_owner') IS NOT NULL THEN \
             EXECUTE 'DROP POLICY IF EXISTS rakazo_queue_owner_read ON public.rakazo_queue_owner'; \
             EXECUTE 'CREATE POLICY rakazo_queue_owner_read ON public.rakazo_queue_owner \
                      FOR SELECT TO rakazo_app USING (true)'; \
           END IF; \
           IF NOT EXISTS (SELECT 1 FROM pg_namespace WHERE nspname = 'graphile_worker') THEN \
             RETURN; \
           END IF; \
           GRANT USAGE ON SCHEMA graphile_worker TO rakazo_app; \
           GRANT SELECT, INSERT, UPDATE, DELETE ON ALL TABLES IN SCHEMA graphile_worker TO rakazo_app; \
           GRANT USAGE, SELECT, UPDATE ON ALL SEQUENCES IN SCHEMA graphile_worker TO rakazo_app; \
           GRANT EXECUTE ON ALL FUNCTIONS IN SCHEMA graphile_worker TO rakazo_app; \
           FOR queue_table IN \
             SELECT c.oid FROM pg_class c \
             WHERE c.relnamespace = 'graphile_worker'::regnamespace \
               AND c.relkind IN ('r', 'p') AND c.relrowsecurity \
               AND NOT EXISTS ( \
                 SELECT 1 FROM pg_policy p \
                 WHERE p.polrelid = c.oid AND p.polname = 'rakazo_app_queue' \
                   AND p.polcmd = '*' AND p.polpermissive \
                   AND p.polroles = ARRAY['rakazo_app'::regrole::oid] \
                   AND pg_get_expr(p.polqual, p.polrelid) = 'true' \
                   AND pg_get_expr(p.polwithcheck, p.polrelid) = 'true' \
               ) \
           LOOP \
             EXECUTE format('DROP POLICY IF EXISTS rakazo_app_queue ON %s', queue_table); \
             EXECUTE format( \
               'CREATE POLICY rakazo_app_queue ON %s \
                FOR ALL TO rakazo_app USING (true) WITH CHECK (true)', \
               queue_table \
             ); \
           END LOOP; \
         END $$",
    )
    .execute(owner)
    .await?;
    Ok(())
}

/// The SCRAM-SHA-256 verifier PostgreSQL would store for `password`.
/// Sending it instead of the password keeps the plaintext out of
/// server logs and audit trails (R8).
pub fn scram_sha256_verifier(password: &str) -> Result<String> {
    let mut salt = [0u8; 16];
    getrandom::fill(&mut salt).map_err(|error| {
        DbError::Message(format!("could not draw a salt for the runtime password: {error}"))
    })?;
    Ok(scram_sha256_verifier_with_salt(password, &salt))
}

fn scram_sha256_verifier_with_salt(password: &str, salt: &[u8]) -> String {
    use sha2::{Digest, Sha256};

    let prepared = saslprep(password);
    let salted = pbkdf2_hmac_sha256(prepared.as_bytes(), salt, 4096);
    let client_key = hmac_sha256(&salted, b"Client Key");
    let stored_key = Sha256::digest(client_key);
    let server_key = hmac_sha256(&salted, b"Server Key");
    format!(
        "SCRAM-SHA-256$4096:{salt}${stored}:{server}",
        salt = base64_encode(salt),
        stored = base64_encode(&stored_key),
        server = base64_encode(&server_key),
    )
}

/// SASLprep's mappings (RFC 4013), as PostgreSQL and pg apply them:
/// space-mapped code points become spaces, prohibited ones are
/// removed, and the result is NFKC-normalized.
fn saslprep(password: &str) -> String {
    let mapped: String = password
        .chars()
        .filter_map(|c| {
            let cp = c as u32;
            if matches!(cp, 0x00A0 | 0x1680 | 0x2000..=0x200B | 0x202F | 0x205F | 0x3000) {
                Some(' ')
            } else if matches!(
                cp,
                0x00AD | 0x034F | 0x1806 | 0x200B..=0x200D | 0x202A..=0x202E | 0x2060..=0x2063
                    | 0xFE00..=0xFE0F | 0xFEFF | 0xFFF9..=0xFFFB | 0xFFFC
            ) {
                None
            } else {
                Some(c)
            }
        })
        .collect();
    mapped.nfkc().collect()
}

fn pbkdf2_hmac_sha256(password: &[u8], salt: &[u8], iterations: u32) -> [u8; 32] {
    let mut block_input = Vec::with_capacity(salt.len() + 4);
    block_input.extend_from_slice(salt);
    block_input.extend_from_slice(&1u32.to_be_bytes());
    let mut u = hmac_sha256(password, &block_input);
    let mut result = u;
    for _ in 1..iterations {
        u = hmac_sha256(password, &u);
        for (out, byte) in result.iter_mut().zip(u.iter()) {
            *out ^= byte;
        }
    }
    result
}

fn base64_encode(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b = [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
        out.push(ALPHABET[(b[0] >> 2) as usize] as char);
        out.push(ALPHABET[(((b[0] & 0x03) << 4) | (b[1] >> 4)) as usize] as char);
        if chunk.len() > 1 {
            out.push(ALPHABET[(((b[1] & 0x0f) << 2) | (b[2] >> 6)) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(ALPHABET[(b[2] & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

/// pg `escapeIdentifier`: double-quote the name, doubling embedded
/// double quotes.
fn escape_identifier(identifier: &str) -> String {
    format!("\"{}\"", identifier.replace('"', "\"\""))
}

/// pg `escapeLiteral`: single-quote the value, doubling embedded
/// single quotes (and backslashes, with an E prefix, when present).
fn escape_literal(value: &str) -> String {
    if value.contains('\\') {
        format!("E'{}'", value.replace('\\', "\\\\").replace('\'', "''"))
    } else {
        format!("'{}'", value.replace('\'', "''"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verifier_matches_the_ts_construction() {
        let salt: [u8; 16] = std::array::from_fn(|i| i as u8);
        assert_eq!(
            scram_sha256_verifier_with_salt("correct horse battery staple", &salt),
            "SCRAM-SHA-256$4096:AAECAwQFBgcICQoLDA0ODw==$\
             ONYbSJBXtKl6bP6PVqw8pm9e7EiacprLnoUQPFS80Hw=:\
             IPOtHuGJ2HifEQg74W2XXqqCrCyQG55GbPRHa6g6n9w="
        );
    }

    #[test]
    fn verifier_randomizes_the_salt() {
        let first = scram_sha256_verifier("pw").unwrap();
        let second = scram_sha256_verifier("pw").unwrap();
        assert_ne!(first, second);
        assert!(first.starts_with("SCRAM-SHA-256$4096:"));
    }

    #[test]
    fn escaping_matches_pg() {
        assert_eq!(escape_identifier("a\"b"), "\"a\"\"b\"");
        assert_eq!(escape_literal("a'b"), "'a''b'");
        assert_eq!(escape_literal("a\\b"), "E'a\\\\b'");
    }
}
