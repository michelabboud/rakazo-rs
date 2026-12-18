//! Command variables of a run (TS `vault-commands.ts`):
//! this bot's exported variables, their redactions, and
//! the name-conflict check a save runs.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use rakazo_auth::content_rows::ContentKeyRing;
use rakazo_contracts::bots_secrets::{
    BotSecretDestination, CommandVariableProblem, command_variable_name,
    command_variable_problem,
};
use sqlx::{PgConnection, PgPool};

use crate::secrets::store::SecretStore;

use super::access::{VaultItemUse, VaultRow, auth_type, hidden_from_bot, usable_vault_rows, vault_fields};
use super::redaction::{VaultKeyUnavailable, command_redaction_forms, open_for_redaction};
use super::{BotSecretScope, Result, VAULT_UNLOCK_CONCURRENCY};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum KeyOutage {
    Throw,
    Unset,
}

/// What the bot's tools show for a saved credential (TS
/// `botSecretToolView`): a command variable lists with
/// the environment variable its shell commands read, or
/// the reason it is not exported.
pub fn bot_secret_tool_view(row: &VaultRow) -> serde_json::Value {
    let is_command = auth_type(&row.auth).is_some_and(|auth| auth.type_str() == "command");
    if !is_command {
        return serde_json::json!({
            "name": row.name,
            "origin": row.origin,
            "auth": row.auth,
        });
    }
    let variable = command_variable_name(&row.name);
    let mut out = serde_json::json!({ "name": row.name, "auth": row.auth });
    match command_variable_problem(&variable) {
        None => {
            out["variable"] = serde_json::Value::String(variable);
        }
        Some(problem) => {
            let reason = if matches!(problem, CommandVariableProblem::Reserved) {
                format!("${variable} is reserved and is not exported.")
            } else {
                format!(
                    "${variable} is not a valid environment variable name and is not exported."
                )
            };
            out["error"] = serde_json::Value::String(format!(
                "{reason} Remove it and save it under another name."
            ));
        }
    }
    out
}

struct ReadVariable {
    item: VaultItemUse,
    variable: String,
    value: Option<String>,
}

async fn read_command_variables(
    pool: &PgPool,
    store: &Arc<SecretStore>,
    ring: Option<&Arc<ContentKeyRing>>,
    scope: &BotSecretScope,
    rows: &[VaultRow],
    key_outage: KeyOutage,
) -> std::result::Result<Vec<ReadVariable>, VaultKeyUnavailable> {
    let mut jobs: Vec<(VaultRow, String)> = Vec::new();
    for row in rows {
        if auth_type(&row.auth).map(|a| a.type_str()) != Some("command") {
            continue;
        }
        let variable = command_variable_name(&row.name);
        if command_variable_problem(&variable).is_some() {
            continue;
        }
        jobs.push((row.clone(), variable));
    }
    let mut out: Vec<ReadVariable> = Vec::with_capacity(jobs.len());
    let mut index = 0;
    while index < jobs.len() {
        let batch = &jobs[index..(index + VAULT_UNLOCK_CONCURRENCY).min(jobs.len())];
        let mut results = Vec::with_capacity(batch.len());
        for (row, variable) in batch {
            let item = row.use_ref("command");
            let opened = open_for_redaction(pool, store, ring, scope, row).await;
            let value = match opened {
                Ok(value) => value,
                Err(error) => {
                    if key_outage == KeyOutage::Throw {
                        return Err(error);
                    }
                    None
                }
            };
            results.push(ReadVariable {
                item,
                variable: variable.clone(),
                value,
            });
        }
        out.extend(results);
        index += VAULT_UNLOCK_CONCURRENCY;
    }
    Ok(out)
}

fn command_environment(
    variables: &[ReadVariable],
    mut unset: Option<&mut HashSet<String>>,
) -> (HashMap<String, String>, Vec<VaultItemUse>) {
    let mut env: HashMap<String, String> = HashMap::new();
    let mut from: HashMap<String, VaultItemUse> = HashMap::new();
    for read in variables {
        match &read.value {
            None => {
                if let Some(unset) = unset.as_deref_mut() {
                    unset.insert(read.variable.clone());
                }
            }
            Some(value) if !value.is_empty() && !value.contains('\0') => {
                env.insert(read.variable.clone(), value.clone());
                from.insert(read.variable.clone(), read.item.clone());
            }
            Some(_) => {}
        }
    }
    (env, from.into_values().collect())
}

/// What a command gets: its variables and redactions,
/// and the items they came from (TS `loadCommandVariables`).
pub async fn load_command_variables(
    pool: &PgPool,
    store: &Arc<SecretStore>,
    ring: Option<&Arc<ContentKeyRing>>,
    scope: &BotSecretScope,
    unset: &mut HashSet<String>,
    key_outage: KeyOutage,
) -> std::result::Result<(HashMap<String, String>, Vec<VaultItemUse>, Vec<String>), VaultKeyUnavailable>
{
    let mut conn = pool.acquire().await.map_err(|_| VaultKeyUnavailable)?;
    let owner_scope = BotSecretScope {
        bot_id: None,
        ..scope.clone()
    };
    let usable = command_rows(&mut conn, scope, true).await;
    let all = command_rows(&mut conn, &owner_scope, false).await;
    let (usable, all) = match (usable, all) {
        (Ok(u), Ok(a)) => (u, a),
        _ => return Err(VaultKeyUnavailable),
    };
    let read_keys: HashSet<String> = usable
        .iter()
        .map(|row| format!("{}\0{}", row.id, row.ciphertext))
        .collect();
    let exported = read_command_variables(pool, store, ring, scope, &usable, key_outage).await?;
    let others: Vec<VaultRow> = all
        .into_iter()
        .filter(|row| !read_keys.contains(&format!("{}\0{}", row.id, row.ciphertext)))
        .collect();
    let others = read_command_variables(pool, store, ring, scope, &others, key_outage).await?;
    let (env, used) = command_environment(&exported, Some(unset));
    let mut redactions: Vec<String> = Vec::new();
    for read in exported.iter().chain(others.iter()) {
        if let Some(value) = &read.value
            && !value.is_empty()
            && !value.contains('\0')
        {
            for form in command_redaction_forms(value) {
                if !redactions.contains(&form) {
                    redactions.push(form);
                }
            }
        }
    }
    Ok((env, used, redactions))
}

async fn command_rows(
    conn: &mut PgConnection,
    scope: &BotSecretScope,
    usable_only: bool,
) -> Result<Vec<VaultRow>> {
    let rows = if usable_only {
        usable_vault_rows(conn, scope).await?
    } else {
        super::access::vault_rows(conn, scope).await?
    };
    Ok(rows
        .into_iter()
        .filter(|row| auth_type(&row.auth).map(|a| a.type_str()) == Some("command"))
        .collect())
}

/// The environment for one shell command, loaded fresh
/// (TS `shellCommandEnvironment`).
pub async fn shell_command_environment(
    pool: &PgPool,
    store: &Arc<SecretStore>,
    ring: Option<&Arc<ContentKeyRing>>,
    scope: &BotSecretScope,
    key_outage: KeyOutage,
) -> std::result::Result<(HashMap<String, String>, Vec<String>, Vec<VaultItemUse>, Vec<String>), VaultKeyUnavailable>
{
    let mut unset: HashSet<String> = HashSet::new();
    let (env, used, redactions) =
        load_command_variables(pool, store, ring, scope, &mut unset, key_outage).await?;
    Ok((env, unset.into_iter().collect(), used, redactions))
}

/// Another command credential of this bot exported as the
/// same variable (TS `findCommandVariableConflict`).
pub async fn find_command_variable_conflict(
    conn: &mut PgConnection,
    scope: &BotSecretScope,
    destination: &BotSecretDestination,
) -> Result<Option<String>> {
    if destination.auth.type_str() != "command" {
        return Ok(None);
    }
    let variable = command_variable_name(&destination.name);
    let vault = vault_fields(conn, scope).await?;
    let rows: Vec<VaultRow> = {
        let mut query = sqlx::QueryBuilder::new(
            "SELECT id, \"userId\", \"spaceId\", name, origin, auth, ciphertext, title, note, policy, \"alsoOn\", \"codesStoppedAt\", \"createdAt\", \"updatedAt\"
             FROM vault_credentials WHERE \"userId\" = ",
        );
        query.push_bind(vault.user_id.clone());
        match &vault.space_id {
            Some(space_id) => {
                query.push(r#" AND "spaceId" = "#).push_bind(space_id.clone());
            }
            None => {
                query.push(r#" AND "spaceId" IS NULL"#);
            }
        }
        query
            .push(" AND auth->>'type' = 'command' AND name <> ")
            .push_bind(destination.name.clone());
        let rows = query.build().fetch_all(&mut *conn).await?;
        rows.iter().map(super::access::row_from_pg).collect::<Result<Vec<_>>>()?
    };
    let name = rows
        .iter()
        .find(|row| {
            auth_type(&row.auth).map(|a| a.type_str()) == Some("command")
                && command_variable_name(&row.name) == variable
        })
        .map(|row| row.name.clone());
    match name {
        Some(name) if hidden_from_bot(conn, scope, &name).await? => {
            Ok(Some("another saved item".to_string()))
        }
        other => Ok(other),
    }
}
