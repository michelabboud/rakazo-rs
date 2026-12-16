//! The space owner's policy (ACC-6): the locked model, who may
//! create bots, and which tools may run. Refusals are typed errors
//! carrying the TS texts; audit events ride the transaction.
//! TS source: packages/db/src/spaces/space-policy.ts.

use std::collections::HashSet;

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use sqlx::{PgConnection, Row};

use rakazo_contracts::spaces::{
    SpacePolicy, SpacePolicyModel, SpaceToolEntry, SpaceToolKind, allowed_space_tool_ids,
    space_tool_allowed, space_tool_key,
};

use crate::{
    audit_events::{AuditActor, AuditEvent, AuditTarget, record_in},
    error::DbError,
    pg_row::column,
    row_security::{DbContext, LOCAL_SETTINGS_SQL, settings_for},
    space_owner_role_sql,
};

/// The most tools a Space may allow by name (P5).
pub const SPACE_ALLOWED_TOOLS_MAX: usize = 5000;

/// Tools share this many locks (P:291-306).
const TOOL_LOCK_SLOTS: u32 = 64;

#[derive(Debug, thiserror::Error)]
pub enum SpacePolicyError {
    #[error("Only the space owner can do that")]
    NotOwner,
    #[error("Only this Space's owner can create bots here")]
    BotCreationLocked,
    #[error("This Space's owner chose the model for every bot")]
    ModelLocked,
    #[error("{0}")]
    ToolNotAllowed(String),
    #[error("space policy storage failed: {0}")]
    Storage(#[from] DbError),
}

pub type Result<T> = std::result::Result<T, SpacePolicyError>;

impl From<sqlx::Error> for SpacePolicyError {
    fn from(error: sqlx::Error) -> Self {
        SpacePolicyError::Storage(error.into())
    }
}

pub fn tool_not_allowed() -> SpacePolicyError {
    SpacePolicyError::ToolNotAllowed("This Space's owner hasn't allowed this tool".into())
}

/// TS `canonicalSpaceToolKey`: kind kept, app ids trimmed lower case.
pub fn canonical_key(key: &str) -> String {
    let Some((kind, id)) = key.split_once(':') else {
        return key.to_owned();
    };
    let Some(kind) = kind_from_wire(kind) else {
        return key.to_owned();
    };
    space_tool_key(kind, id)
}

fn kind_from_wire(text: &str) -> Option<SpaceToolKind> {
    match text {
        "app" => Some(SpaceToolKind::App),
        "mcp" => Some(SpaceToolKind::Mcp),
        "capability" => Some(SpaceToolKind::Capability),
        _ => None,
    }
}

/// Canonical keys, de-duplicated, sorted by UTF-16 units (P8 trap:
/// JS `sort()` order).
pub fn canonical_sorted(keys: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for key in keys {
        let canonical = canonical_key(key);
        if !out.contains(&canonical) {
            out.push(canonical);
        }
    }
    out.sort_by_key(|key| key.encode_utf16().collect::<Vec<u16>>());
    out
}

/// The stored policy row as the contract policy (P1).
pub async fn read(conn: &mut PgConnection, space_id: &str) -> Result<SpacePolicy> {
    let row = sqlx::query(
        r#"SELECT "modelProvider", "modelId", "membersCreateBots", "restrictTools", "allowedTools"
           FROM space_policies WHERE "spaceId" = $1"#,
    )
    .bind(space_id)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(match row {
        None => SpacePolicy::no_policy(),
        Some(row) => {
            let provider: Option<String> = column(&row, "modelProvider")?;
            let model_id: Option<String> = column(&row, "modelId")?;
            let restrict: bool = column(&row, "restrictTools")?;
            SpacePolicy {
                model: match (provider, model_id) {
                    (Some(provider), Some(model_id)) => {
                        Some(SpacePolicyModel { provider, model_id })
                    }
                    _ => None,
                },
                members_create_bots: column(&row, "membersCreateBots")?,
                allowed_tools: restrict
                    .then(|| column::<Vec<String>>(&row, "allowedTools").unwrap_or_default()),
            }
        }
    })
}

/// Whether the member owns the space (`owner` in the role list).
pub async fn is_owner(conn: &mut PgConnection, space_id: &str, user_id: &str) -> Result<bool> {
    let owned: bool = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        r#"SELECT EXISTS (SELECT 1 FROM space_members
           WHERE "spaceId" = $1 AND "userId" = $2 AND {})"#,
        space_owner_role_sql!("role")
    )))
    .bind(space_id)
    .bind(user_id)
    .fetch_one(&mut *conn)
    .await?;
    Ok(owned)
}

pub async fn require_owner(conn: &mut PgConnection, space_id: &str, user_id: &str) -> Result<()> {
    if is_owner(conn, space_id, user_id).await? {
        Ok(())
    } else {
        Err(SpacePolicyError::NotOwner)
    }
}

/// P10: the owner always may; a member unless the policy bars it.
pub async fn may_create_bots(
    conn: &mut PgConnection,
    space_id: &str,
    user_id: &str,
) -> Result<bool> {
    if read(conn, space_id).await?.members_create_bots {
        return Ok(true);
    }
    is_owner(conn, space_id, user_id).await
}

/// Hold the space's policy for the rest of the transaction (P11, P13
/// take the shared lock; a save takes the exclusive one).
pub async fn lock_policy(conn: &mut PgConnection, space_id: &str, exclusive: bool) -> Result<()> {
    let key = format!("space-policy:{space_id}");
    let sql = if exclusive {
        "SELECT pg_advisory_xact_lock(hashtextextended($1, 0))"
    } else {
        "SELECT pg_advisory_xact_lock_shared(hashtextextended($1, 0))"
    };
    sqlx::query(sql).bind(&key).execute(&mut *conn).await?;
    Ok(())
}

/// Hold the given tools' lock slots in ascending order (P15, P9).
pub async fn lock_tool_slots(conn: &mut PgConnection, keys: &[String]) -> Result<()> {
    let mut slots: Vec<u32> = Vec::new();
    for key in keys {
        let digest = Sha256::digest(key.as_bytes());
        let slot =
            u32::from_be_bytes([digest[0], digest[1], digest[2], digest[3]]) % TOOL_LOCK_SLOTS;
        if !slots.contains(&slot) {
            slots.push(slot);
        }
    }
    slots.sort_unstable();
    for slot in slots {
        let key = format!("space-policy-tool:{slot}");
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(&key)
            .execute(&mut *conn)
            .await?;
    }
    Ok(())
}

/// P11: refuse moving a bot off the locked model. `None` = not
/// given, `Some(None)` = clearing (fine), `Some(Some(v))` = set.
pub async fn refuse_locked_model_change(
    conn: &mut PgConnection,
    space_id: &str,
    bot_id: &str,
    model_provider: Option<Option<&str>>,
    model_id: Option<Option<&str>>,
) -> Result<()> {
    lock_policy(conn, space_id, false).await?;
    if read(conn, space_id).await?.model.is_none() {
        return Ok(());
    }
    let bot = sqlx::query(r#"SELECT "modelProvider", "modelId" FROM bots WHERE id = $1"#)
        .bind(bot_id)
        .fetch_optional(&mut *conn)
        .await?;
    let bot_field = |column_name: &str| -> Option<String> {
        bot.as_ref().and_then(|row| row.try_get(column_name).ok())
    };
    let changes = |given: Option<Option<&str>>, current: Option<String>| match given {
        Some(Some(value)) => current.as_deref() != Some(value),
        _ => false,
    };
    if changes(model_provider, bot_field("modelProvider"))
        || changes(model_id, bot_field("modelId"))
    {
        return Err(SpacePolicyError::ModelLocked);
    }
    Ok(())
}

/// P12: refuses connecting a tool the space does not allow. No
/// keys = a new tool without an id, refused under a limit.
pub async fn assert_tool_allowed(
    conn: &mut PgConnection,
    space_id: &str,
    user_id: &str,
    keys: &[String],
) -> Result<()> {
    let policy = read(conn, space_id).await?;
    if space_tool_allowed(policy.allowed_tools.as_deref(), keys) {
        return Ok(());
    }
    if is_owner(conn, space_id, user_id).await? {
        Ok(())
    } else {
        Err(tool_not_allowed())
    }
}

/// The keys that allow an MCP server: its own, then its install's (P12).
pub fn mcp_server_tool_keys(server_id: &str, install_id: Option<&str>) -> Vec<String> {
    let mut keys = vec![space_tool_key(SpaceToolKind::Mcp, server_id)];
    if let Some(install_id) = install_id {
        keys.push(space_tool_key(SpaceToolKind::Capability, install_id));
    }
    keys
}

/// P13: an owner's connection while limited adds the first key in
/// one statement (with its audit event); anyone else is refused,
/// and at the limit the refusal is the limit text.
pub async fn allow_connected_tool(
    conn: &mut PgConnection,
    bypass_key: &str,
    space_id: &str,
    user_id: &str,
    keys: &[String],
) -> Result<()> {
    lock_policy(conn, space_id, false).await?;
    let policy = read(conn, space_id).await?;
    if space_tool_allowed(policy.allowed_tools.as_deref(), keys) {
        return Ok(());
    }
    if !is_owner(conn, space_id, user_id).await? {
        return Err(tool_not_allowed());
    }
    let Some(first) = keys.first() else {
        return Err(tool_not_allowed());
    };
    let canonical = canonical_key(first);
    let added = sqlx::query(
        r#"UPDATE space_policies
           SET "allowedTools" = array_append("allowedTools", $2), "updatedAt" = now()
           WHERE "spaceId" = $1 AND NOT ($2 = ANY("allowedTools"))
             AND cardinality("allowedTools") < $3"#,
    )
    .bind(space_id)
    .bind(&canonical)
    .bind(SPACE_ALLOWED_TOOLS_MAX as i32)
    .execute(&mut *conn)
    .await?;
    if added.rows_affected() > 0 {
        let mut metadata = Map::new();
        metadata.insert("allowedToolAdded".into(), Value::String(canonical));
        let mut event = AuditEvent::new("space.policy.changed", AuditActor::user(user_id));
        event.space_id = Some(space_id.to_owned());
        event.target = Some(AuditTarget::new("space").with_id(Some(space_id)));
        event.metadata = metadata;
        record_in(conn, bypass_key, &event).await?;
    } else if !read(conn, space_id)
        .await?
        .allowed_tools
        .is_some_and(|allowed| allowed.contains(&canonical))
    {
        return Err(SpacePolicyError::ToolNotAllowed(
            "This Space has reached its tool limit".into(),
        ));
    }
    Ok(())
}

/// P15: refuse changing an allowed tool unless the caller owns
/// every space allowing one of `keys`. Runs in the system context
/// inside the caller's transaction (settings restored after).
pub async fn assert_owns_spaces_allowing(
    conn: &mut PgConnection,
    connection_url: &str,
    user_id: &str,
    keys: &[String],
) -> Result<()> {
    lock_tool_slots(conn, keys).await?;
    let saved: (
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
    ) = sqlx::query_as(
        "SELECT current_setting('app.space_id', true), current_setting('app.user_id', true), \
         current_setting('app.rls_bypass', true), current_setting('app.rls_bypass_key', true)",
    )
    .fetch_one(&mut *conn)
    .await?;
    let key = crate::row_security::rls_bypass_key(Some(connection_url));
    let context = DbContext::system("Spaces that allow a tool being changed");
    let settings = settings_for(Some(&context), &key);
    let [space_id, uid, bypass, bypass_key] = settings.params();
    sqlx::query(LOCAL_SETTINGS_SQL)
        .bind(space_id)
        .bind(uid)
        .bind(bypass)
        .bind(bypass_key)
        .execute(&mut *conn)
        .await?;
    let result = async {
        let allowing: Vec<String> = sqlx::query_scalar(
            r#"SELECT "spaceId" FROM space_policies
               WHERE "restrictTools" AND "allowedTools" && $1"#,
        )
        .bind(keys)
        .fetch_all(&mut *conn)
        .await?;
        if allowing.is_empty() {
            return Ok(());
        }
        let memberships = sqlx::query(
            r#"SELECT "spaceId", role FROM space_members
               WHERE "userId" = $1 AND "spaceId" = ANY($2)"#,
        )
        .bind(user_id)
        .bind(&allowing)
        .fetch_all(&mut *conn)
        .await?;
        let owned: HashSet<String> = memberships
            .iter()
            .filter(|row| {
                let role: String = row.try_get("role").unwrap_or_default();
                role.split(',').any(|part| part.trim() == "owner")
            })
            .map(|row| row.try_get::<String, _>("spaceId").unwrap_or_default())
            .collect();
        if allowing.iter().any(|space| !owned.contains(space)) {
            Err(tool_not_allowed())
        } else {
            Ok(())
        }
    }
    .await;
    let [space, user, saved_bypass, saved_key] = [
        saved.0.as_deref().unwrap_or_default(),
        saved.1.as_deref().unwrap_or_default(),
        saved.2.as_deref().unwrap_or_default(),
        saved.3.as_deref().unwrap_or_default(),
    ];
    let _ = sqlx::query(LOCAL_SETTINGS_SQL)
        .bind(space)
        .bind(user)
        .bind(saved_bypass)
        .bind(saved_key)
        .execute(&mut *conn)
        .await;
    result
}

/// P14: the run filters for one space (both `None` = unrestricted).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ToolAllowance {
    pub mcp_ids: Option<Vec<String>>,
    pub capability_ids: Option<Vec<String>>,
}

/// P14: allowed server/install ids for runs in the space.
pub async fn tool_allowance(conn: &mut PgConnection, space_id: &str) -> Result<ToolAllowance> {
    let policy = read(conn, space_id).await?;
    Ok(match policy.allowed_tools {
        None => ToolAllowance::default(),
        Some(allowed) => ToolAllowance {
            mcp_ids: Some(allowed_space_tool_ids(&allowed, SpaceToolKind::Mcp)),
            capability_ids: Some(allowed_space_tool_ids(&allowed, SpaceToolKind::Capability)),
        },
    })
}

/// P14: whether runs may use an app connection of this provider.
pub async fn connection_allowed(
    conn: &mut PgConnection,
    space_id: &str,
    provider: &str,
) -> Result<bool> {
    let policy = read(conn, space_id).await?;
    Ok(space_tool_allowed(
        policy.allowed_tools.as_deref(),
        &[space_tool_key(SpaceToolKind::App, provider)],
    ))
}

/// The organization whose items this member may use in this space
/// (P4): the space's organization when it is live (it has a default
/// space not being deleted) and the member belongs to it without
/// the guest role.
pub async fn sharing_organization_id(
    conn: &mut PgConnection,
    space_id: &str,
    user_id: &str,
) -> Result<Option<String>> {
    let org: Option<String> = sqlx::query_scalar(
        r#"SELECT s."organizationId" FROM spaces s
           WHERE s.id = $1
             AND EXISTS (SELECT 1 FROM spaces ds
                         WHERE ds."organizationId" = s."organizationId"
                           AND ds."isDefault" AND ds."deletingAt" IS NULL)
             AND EXISTS (SELECT 1 FROM member m
                         WHERE m."organizationId" = s."organizationId"
                           AND m."userId" = $2 AND m.role <> 'guest')"#,
    )
    .bind(space_id)
    .bind(user_id)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(org)
}

const IN_SPACE_SERVERS: &str = r#"(
    ("userId" = ANY($2)
     AND ("spaceId" = $1 OR "allSpaces"
          OR EXISTS (SELECT 1 FROM mcp_server_spaces s
                     WHERE s."serverId" = mcp_servers.id AND s."spaceId" = $1)))
    OR ($3::text IS NOT NULL AND "organizationId" = $3)
)"#;

const IN_SPACE_INSTALLS: &str = r#"(
    ("userId" = ANY($2)
     AND ("spaceId" = $1 OR "allSpaces"
          OR EXISTS (SELECT 1 FROM capability_install_spaces s
                     WHERE s."installId" = capability_installs.id AND s."spaceId" = $1)))
    OR ($3::text IS NOT NULL AND "organizationId" = $3)
)"#;

/// P3: every tool in use in the space, in order, first name wins.
/// Runs in the caller's (system) context.
pub async fn tools_in_space(
    conn: &mut PgConnection,
    space_id: &str,
    sharing_org: Option<&str>,
    allowed: Option<&[String]>,
) -> Result<Vec<SpaceToolEntry>> {
    let members: Vec<String> =
        sqlx::query_scalar(r#"SELECT "userId" FROM space_members WHERE "spaceId" = $1"#)
            .bind(space_id)
            .fetch_all(&mut *conn)
            .await?;
    let connections = sqlx::query(
        r#"SELECT provider, "displayName" FROM connections
           WHERE status = 'connected'
             AND ("spaceId" = $1 OR ($2::text IS NOT NULL AND "organizationId" = $2))
           ORDER BY "createdAt" ASC, id ASC"#,
    )
    .bind(space_id)
    .bind(sharing_org)
    .fetch_all(&mut *conn)
    .await?;
    let servers = sqlx::query(sqlx::AssertSqlSafe(format!(
        r#"SELECT id, name FROM mcp_servers
           WHERE {IN_SPACE_SERVERS} AND "installId" IS NULL
           ORDER BY name ASC"#
    )))
    .bind(space_id)
    .bind(&members)
    .bind(sharing_org)
    .fetch_all(&mut *conn)
    .await?;
    let installs = sqlx::query(sqlx::AssertSqlSafe(format!(
        r#"SELECT id, name, kind, config FROM capability_installs
           WHERE {IN_SPACE_INSTALLS} AND kind <> 'skill'
           ORDER BY name ASC"#
    )))
    .bind(space_id)
    .bind(&members)
    .bind(sharing_org)
    .fetch_all(&mut *conn)
    .await?;

    let mut tools: Vec<SpaceToolEntry> = Vec::new();
    let mut add = |kind: SpaceToolKind, id: &str, name: &str| {
        let key = space_tool_key(kind, id);
        if !tools.iter().any(|entry| entry.key == key) {
            tools.push(SpaceToolEntry {
                key,
                kind,
                name: name.to_owned(),
            });
        }
    };
    for row in &connections {
        add(
            SpaceToolKind::App,
            &column::<String>(row, "provider").unwrap_or_default(),
            &column::<String>(row, "displayName").unwrap_or_default(),
        );
    }
    for row in &servers {
        add(
            SpaceToolKind::Mcp,
            &column::<String>(row, "id").unwrap_or_default(),
            &column::<String>(row, "name").unwrap_or_default(),
        );
    }
    for row in &installs {
        let kind: String = column(row, "kind").unwrap_or_default();
        if kind == "plugin" {
            let config: Value = column::<Option<Value>>(row, "config")
                .ok()
                .flatten()
                .unwrap_or_else(|| json!({}));
            if !plugin_offers_connector(&config) {
                continue;
            }
        }
        add(
            SpaceToolKind::Capability,
            &column::<String>(row, "id").unwrap_or_default(),
            &column::<String>(row, "name").unwrap_or_default(),
        );
    }
    for key in allowed.unwrap_or_default() {
        if let Some(id) = key.strip_prefix("app:") {
            add(SpaceToolKind::App, id, id);
        }
    }
    Ok(tools)
}

/// TS `installedPluginParts`: the saved parts when it is a valid
/// PluginPart array, else connector+skills.
fn plugin_offers_connector(config: &Value) -> bool {
    let Some(parts) = config.get("parts").and_then(Value::as_array) else {
        return true;
    };
    let known = ["connector", "skills", "mcp", "hooks", "commands", "agents"];
    if parts
        .iter()
        .any(|part| !part.as_str().is_some_and(|p| known.contains(&p)))
    {
        return true;
    }
    parts.iter().any(|part| part.as_str() == Some("connector"))
}

/// P7's usable set: the mcp:/capability: keys among `mcp_ids` /
/// `capability_ids` that are in the space (P4). Runs in the
/// caller's (system) context.
pub async fn in_space_tool_keys(
    conn: &mut PgConnection,
    space_id: &str,
    sharing_org: Option<&str>,
    mcp_ids: &[String],
    capability_ids: &[String],
) -> Result<HashSet<String>> {
    let members: Vec<String> =
        sqlx::query_scalar(r#"SELECT "userId" FROM space_members WHERE "spaceId" = $1"#)
            .bind(space_id)
            .fetch_all(&mut *conn)
            .await?;
    let mut out = HashSet::new();
    if !mcp_ids.is_empty() {
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            r#"SELECT id FROM mcp_servers WHERE {IN_SPACE_SERVERS} AND id = ANY($4)"#
        )))
        .bind(space_id)
        .bind(&members)
        .bind(sharing_org)
        .bind(mcp_ids)
        .fetch_all(&mut *conn)
        .await?;
        for row in &rows {
            out.insert(space_tool_key(
                SpaceToolKind::Mcp,
                &column::<String>(row, "id").unwrap_or_default(),
            ));
        }
    }
    if !capability_ids.is_empty() {
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            r#"SELECT id FROM capability_installs WHERE {IN_SPACE_INSTALLS} AND id = ANY($4)"#
        )))
        .bind(space_id)
        .bind(&members)
        .bind(sharing_org)
        .bind(capability_ids)
        .fetch_all(&mut *conn)
        .await?;
        for row in &rows {
            out.insert(space_tool_key(
                SpaceToolKind::Capability,
                &column::<String>(row, "id").unwrap_or_default(),
            ));
        }
    }
    Ok(out)
}

/// P9's save inside the caller's transaction: owner check, policy
/// lock, tool-slot locks, compare, write or delete, audit event.
/// Returns the policy as saved (canonical).
pub async fn save(
    conn: &mut PgConnection,
    bypass_key: &str,
    space_id: &str,
    user_id: &str,
    policy: &SpacePolicy,
) -> Result<SpacePolicy> {
    let next = SpacePolicy {
        model: policy.model.clone(),
        members_create_bots: policy.members_create_bots,
        allowed_tools: policy
            .allowed_tools
            .as_ref()
            .map(|keys| canonical_sorted(keys)),
    };
    require_owner(conn, space_id, user_id).await?;
    lock_policy(conn, space_id, true).await?;
    let before = read(conn, space_id).await?;
    let newly_allowed: Vec<String> = next
        .allowed_tools
        .as_deref()
        .unwrap_or_default()
        .iter()
        .filter(|key| {
            !key.starts_with("app:")
                && !before
                    .allowed_tools
                    .as_deref()
                    .unwrap_or_default()
                    .contains(*key)
        })
        .cloned()
        .collect();
    lock_tool_slots(conn, &newly_allowed).await?;
    if next == before {
        return Ok(next);
    }
    if next == SpacePolicy::no_policy() {
        sqlx::query(r#"DELETE FROM space_policies WHERE "spaceId" = $1"#)
            .bind(space_id)
            .execute(&mut *conn)
            .await?;
    } else {
        sqlx::query(
            r#"INSERT INTO space_policies
                 ("spaceId", "modelProvider", "modelId", "membersCreateBots", "restrictTools", "allowedTools", "updatedAt")
               VALUES ($1, $2, $3, $4, $5, $6, now())
               ON CONFLICT ("spaceId") DO UPDATE SET
                 "modelProvider" = EXCLUDED."modelProvider",
                 "modelId" = EXCLUDED."modelId",
                 "membersCreateBots" = EXCLUDED."membersCreateBots",
                 "restrictTools" = EXCLUDED."restrictTools",
                 "allowedTools" = EXCLUDED."allowedTools",
                 "updatedAt" = now()"#,
        )
        .bind(space_id)
        .bind(next.model.as_ref().map(|m| m.provider.clone()))
        .bind(next.model.as_ref().map(|m| m.model_id.clone()))
        .bind(next.members_create_bots)
        .bind(next.allowed_tools.is_some())
        .bind(next.allowed_tools.clone().unwrap_or_default())
        .execute(&mut *conn)
        .await?;
    }
    let mut metadata = Map::new();
    metadata.insert(
        "modelProvider".into(),
        next.model
            .as_ref()
            .map(|m| Value::String(m.provider.clone()))
            .unwrap_or(Value::Null),
    );
    metadata.insert(
        "modelId".into(),
        next.model
            .as_ref()
            .map(|m| Value::String(m.model_id.clone()))
            .unwrap_or(Value::Null),
    );
    metadata.insert(
        "membersCreateBots".into(),
        Value::Bool(next.members_create_bots),
    );
    metadata.insert(
        "toolsRestricted".into(),
        Value::Bool(next.allowed_tools.is_some()),
    );
    metadata.insert(
        "allowedToolCount".into(),
        next.allowed_tools
            .as_ref()
            .map(|keys| Value::Number((keys.len() as i64).into()))
            .unwrap_or(Value::Null),
    );
    let mut event = AuditEvent::new("space.policy.changed", AuditActor::user(user_id));
    event.space_id = Some(space_id.to_owned());
    event.target = Some(AuditTarget::new("space").with_id(Some(space_id)));
    event.metadata = metadata;
    record_in(conn, bypass_key, &event).await?;
    Ok(next)
}

/// The owner view (P2): policy plus canEdit, and tools for owners.
/// The tools read runs on `conn` (callers pass a system-context
/// connection for that part).
pub async fn view(
    conn: &mut PgConnection,
    space_id: &str,
    user_id: &str,
    sharing_org: Option<&str>,
) -> Result<(SpacePolicy, bool, Option<Vec<SpaceToolEntry>>)> {
    let policy = read(conn, space_id).await?;
    if !is_owner(conn, space_id, user_id).await? {
        return Ok((policy, false, None));
    }
    let tools =
        tools_in_space(conn, space_id, sharing_org, policy.allowed_tools.as_deref()).await?;
    Ok((policy, true, Some(tools)))
}
