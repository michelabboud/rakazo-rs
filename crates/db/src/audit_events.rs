//! TS source: ~/projects/rakazo/packages/db/src/account/audit-events.ts
//! (`recordAuditEvent`, `recordAuditEventInTransaction`, `auditRows`).
//!
//! Append-only audit rows. [`record`] opens its own system transaction
//! and never fails the caller; [`record_in`] joins the caller's
//! transaction, which must already carry system context, and propagates
//! errors so the surrounding change rolls back with the event.

use chrono::Utc;
use serde_json::{Map, Value};
use sqlx::{PgConnection, PgPool};

use rakazo_contracts::account::{AuditActorType, AuditOutcome};

use crate::security_events::event_metadata;

/// Who performed the recorded action.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuditActor {
    pub actor_type: AuditActorType,
    pub actor_id: Option<String>,
    pub actor_label: Option<String>,
}

impl AuditActor {
    pub fn user(id: &str) -> Self {
        AuditActor {
            actor_type: AuditActorType::User,
            actor_id: Some(id.to_owned()),
            actor_label: None,
        }
    }

    pub fn bot(id: &str, label: &str) -> Self {
        AuditActor {
            actor_type: AuditActorType::Bot,
            actor_id: Some(id.to_owned()),
            actor_label: Some(label.to_owned()),
        }
    }

    pub fn system(label: Option<&str>) -> Self {
        AuditActor {
            actor_type: AuditActorType::System,
            actor_id: None,
            actor_label: label.map(str::to_owned),
        }
    }
}

/// What the action was about.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuditTarget {
    pub target_type: String,
    pub target_id: Option<String>,
    pub target_label: Option<String>,
}

impl AuditTarget {
    pub fn new(target_type: &str) -> Self {
        AuditTarget {
            target_type: target_type.to_owned(),
            target_id: None,
            target_label: None,
        }
    }

    pub fn with_id(mut self, id: Option<&str>) -> Self {
        self.target_id = id.map(str::to_owned);
        self
    }

    pub fn with_label(mut self, label: Option<&str>) -> Self {
        self.target_label = label.map(str::to_owned);
        self
    }
}

/// One audit event to append. `user_id` is the person whose vault item
/// the event names (the vault rule in `destinations`); `organization_id`
/// names the landing organization explicitly for a space that may be gone.
#[derive(Clone, Debug, PartialEq)]
pub struct AuditEvent {
    pub action: String,
    pub actor: AuditActor,
    pub space_id: Option<String>,
    pub user_id: Option<String>,
    pub organization_id: Option<String>,
    pub space_name: Option<String>,
    pub target: Option<AuditTarget>,
    pub outcome: AuditOutcome,
    pub run_id: Option<String>,
    pub thread_id: Option<String>,
    pub ip: Option<String>,
    pub user_agent: Option<String>,
    pub metadata: Map<String, Value>,
}

impl AuditEvent {
    pub fn new(action: &str, actor: AuditActor) -> Self {
        AuditEvent {
            action: action.to_owned(),
            actor,
            space_id: None,
            user_id: None,
            organization_id: None,
            space_name: None,
            target: None,
            outcome: AuditOutcome::Success,
            run_id: None,
            thread_id: None,
            ip: None,
            user_agent: None,
            metadata: Map::new(),
        }
    }
}

/// Raw database values one system-context read supplies to
/// [`destinations`]. `vault_owner_checked` is true only when the owner
/// membership lookup ran (a space row was found and an owner exists);
/// outsider is computed inside `destinations` from it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Facts {
    pub space_organization_id: Option<String>,
    pub space_name: Option<String>,
    pub person_email: Option<String>,
    pub non_guest_organization_ids: Vec<String>,
    pub vault_owner_role: Option<String>,
    pub vault_owner_checked: bool,
    pub oldest_owned_organization_id: Option<String>,
}

/// One organization row the event lands in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Destination {
    pub organization_id: String,
    pub withheld: bool,
    pub clear_space_name: bool,
    pub shared_created_at: bool,
}

const VAULT_TARGETS: &[&str] = &["vault_credential", "bot_secret"];
/// Metadata keys a withheld row may still carry (TS `VAULT_FIELDS_FOR_OTHERS`).
const VAULT_FIELDS_FOR_OTHERS: &[&str] = &["procedure", "kind", "scope", "tool"];
const GUEST_ROLE: &str = "guest";

fn bounded(value: Option<&str>, max_units: usize) -> Option<String> {
    let value = value.filter(|v| !v.is_empty())?;
    Some(crate::text_limits::take_utf16(value, max_units))
}

fn nonempty(value: Option<&str>) -> Option<&str> {
    value.filter(|v| !v.is_empty())
}

/// The person the event is about: the acting user, or a user target.
fn person_id(event: &AuditEvent) -> Option<&str> {
    if event.actor.actor_type == AuditActorType::User {
        nonempty(event.actor.actor_id.as_deref())
    } else {
        match &event.target {
            Some(target) if target.target_type == "user" => {
                nonempty(target.target_id.as_deref())
            }
            _ => None,
        }
    }
}

/// The person whose vault holds the named item, when the event is about one.
fn owner_id(event: &AuditEvent) -> Option<String> {
    let target_type = event.target.as_ref().map(|t| t.target_type.as_str())?;
    if !VAULT_TARGETS.contains(&target_type) || nonempty(event.organization_id.as_deref()).is_some()
    {
        return None;
    }
    nonempty(event.user_id.as_deref())
        .or_else(|| person_id(event))
        .map(str::to_owned)
}

fn is_own_item(event: &AuditEvent, owner: Option<&str>) -> bool {
    owner.is_some()
        && event.metadata.get("scope").and_then(Value::as_str) == Some("account")
}

fn actor_type_str(actor_type: AuditActorType) -> &'static str {
    match actor_type {
        AuditActorType::User => "user",
        AuditActorType::Bot => "bot",
        AuditActorType::System => "system",
    }
}

fn outcome_str(outcome: AuditOutcome) -> &'static str {
    match outcome {
        AuditOutcome::Success => "success",
        AuditOutcome::Failure => "failure",
        AuditOutcome::Denied => "denied",
    }
}

/// Where an event lands and whether the row there is withheld (TS
/// `auditRows` landings, the ORG-1 A7-A10 rules). Pure over `facts`.
///
/// - An explicit organization is the only landing, named, unless it is empty.
/// - In a found space: the space's organization, withheld when the vault
///   owner is an outsider (guest whole-value or departed) or for the
///   owner's own trail; plus the owner's oldest owned organization for an
///   account vault item used by an outsider or the owner themself. The
///   owner's own action with a personal organization lands only there.
/// - Without a space: one named row per non-guest membership organization.
/// - Both rows of a vault event share one timestamp.
fn destinations(facts: &Facts, event: &AuditEvent) -> Vec<Destination> {
    let owner = owner_id(event);
    if let Some(organization_id) = nonempty(event.organization_id.as_deref()) {
        return vec![Destination {
            organization_id: organization_id.to_owned(),
            withheld: false,
            clear_space_name: false,
            shared_created_at: false,
        }];
    }
    if let Some(space_organization_id) = &facts.space_organization_id {
        let outsider = facts.vault_owner_checked
            && (facts.vault_owner_role.is_none()
                || facts.vault_owner_role.as_deref() == Some(GUEST_ROLE));
        let own_item = is_own_item(event, owner.as_deref());
        let personal = facts.oldest_owned_organization_id.clone();
        let own_trail = event.actor.actor_type == AuditActorType::User && personal.is_some();
        let mut landings = Vec::new();
        if !own_trail {
            landings.push(Destination {
                organization_id: space_organization_id.clone(),
                withheld: outsider
                    || (own_item && event.actor.actor_type == AuditActorType::User),
                clear_space_name: personal.as_deref() == Some(space_organization_id.as_str()),
                shared_created_at: false,
            });
        }
        if let Some(personal_id) = &personal {
            landings.push(Destination {
                organization_id: personal_id.clone(),
                withheld: false,
                clear_space_name: true,
                shared_created_at: false,
            });
        }
        if owner.is_some() && landings.len() > 1 {
            for landing in &mut landings {
                landing.shared_created_at = true;
            }
        }
        return landings;
    }
    if nonempty(event.space_id.as_deref()).is_some() {
        // A space was named but not found: no membership fallback (TS
        // gates memberships on no spaceId; the loader leaves them empty).
        return Vec::new();
    }
    let mut landings: Vec<Destination> = facts
        .non_guest_organization_ids
        .iter()
        .map(|organization_id| Destination {
            organization_id: organization_id.clone(),
            withheld: false,
            clear_space_name: false,
            shared_created_at: false,
        })
        .collect();
    if owner.is_some() && landings.len() > 1 {
        for landing in &mut landings {
            landing.shared_created_at = true;
        }
    }
    landings
}

/// Read everything [`destinations`] needs in one statement, on a
/// transaction that already carries system context, so every fact comes
/// from one snapshot even under READ COMMITTED (plan step 2). Never
/// switches context itself. Each subquery names the space, user or
/// organization it reads about; the TS loader's gates are WHERE
/// conditions on the bound ids.
pub async fn load_facts(tx: &mut PgConnection, event: &AuditEvent) -> Result<Facts, sqlx::Error> {
    let person = person_id(event).map(str::to_owned);
    let owner = owner_id(event);
    let row = sqlx::query(
        "SELECT \
           (SELECT s.\"organizationId\" FROM spaces s WHERE s.id = $1) AS space_org, \
           (SELECT s.name FROM spaces s WHERE s.id = $1) AS space_name, \
           (SELECT u.email FROM \"user\" u WHERE u.id = $2) AS person_email, \
           COALESCE((SELECT jsonb_agg(m.\"organizationId\") FROM member m \
             WHERE $1 IS NULL AND $4 IS NULL AND $2 IS NOT NULL \
               AND m.\"userId\" = $2 AND m.role <> $7), '[]'::jsonb) AS non_guest, \
           (SELECT m.role FROM member m \
             WHERE $3 IS NOT NULL AND EXISTS (SELECT 1 FROM spaces s WHERE s.id = $1) \
               AND m.\"organizationId\" = (SELECT s.\"organizationId\" FROM spaces s WHERE s.id = $1) \
               AND m.\"userId\" = $3) AS owner_role, \
           ($3 IS NOT NULL AND EXISTS (SELECT 1 FROM spaces s WHERE s.id = $1)) AS owner_checked, \
           (SELECT m.\"organizationId\" FROM member m \
             WHERE $3 IS NOT NULL AND $5 \
               AND ($6 OR (EXISTS (SELECT 1 FROM spaces s WHERE s.id = $1) \
                 AND ((SELECT m2.role FROM member m2 \
                       WHERE m2.\"organizationId\" = (SELECT s.\"organizationId\" FROM spaces s WHERE s.id = $1) \
                         AND m2.\"userId\" = $3) IS NULL \
                   OR (SELECT m2.role FROM member m2 \
                       WHERE m2.\"organizationId\" = (SELECT s.\"organizationId\" FROM spaces s WHERE s.id = $1) \
                         AND m2.\"userId\" = $3) = $7))) \
               AND EXISTS (SELECT 1 FROM spaces s \
                 WHERE s.\"organizationId\" = m.\"organizationId\" AND s.\"isDefault\" AND s.\"deletingAt\" IS NULL) \
               AND EXISTS (SELECT 1 FROM regexp_split_to_table(m.role, ',') AS assigned(value) \
                 WHERE regexp_replace(assigned.value, '^\\s+|\\s+$', '', 'g') = 'owner') \
             ORDER BY m.\"createdAt\" ASC, m.\"organizationId\" ASC LIMIT 1) AS oldest_owned",
    )
        .bind(nonempty(event.space_id.as_deref()))
        .bind(person.as_deref())
        .bind(owner.as_deref())
        .bind(nonempty(event.organization_id.as_deref()))
        .bind(is_own_item(event, owner.as_deref()))
        .bind(event.actor.actor_type == AuditActorType::User)
        .bind(GUEST_ROLE)
        .fetch_one(&mut *tx)
        .await?;
    let non_guest: Value = crate::pg_row::column(&row, "non_guest")?;
    let facts = Facts {
        space_organization_id: crate::pg_row::column(&row, "space_org")?,
        space_name: crate::pg_row::column(&row, "space_name")?,
        person_email: crate::pg_row::column(&row, "person_email")?,
        non_guest_organization_ids: non_guest
            .as_array()
            .map(|ids| {
                ids.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default(),
        vault_owner_role: crate::pg_row::column(&row, "owner_role")?,
        vault_owner_checked: crate::pg_row::column(&row, "owner_checked")?,
        oldest_owned_organization_id: crate::pg_row::column(&row, "oldest_owned")?,
    };
    Ok(facts)
}

struct RowValues {
    space_id: Option<String>,
    space_name: Option<String>,
    actor_id: Option<String>,
    actor_label: Option<String>,
    target_type: Option<String>,
    target_id: Option<String>,
    target_label: Option<String>,
    run_id: Option<String>,
    thread_id: Option<String>,
    ip: Option<String>,
    user_agent: Option<String>,
    metadata: Map<String, Value>,
}

fn row_values(event: &AuditEvent, facts: &Facts, destination: &Destination) -> RowValues {
    let space_name = if destination.clear_space_name {
        None
    } else {
        bounded(
            match event.space_name.as_deref() {
                Some(name) => Some(name),
                None => facts.space_name.as_deref(),
            },
            200,
        )
    };
    let actor_label = if event.actor.actor_type == AuditActorType::User {
        bounded(facts.person_email.as_deref(), 200)
    } else {
        bounded(event.actor.actor_label.as_deref(), 200)
    };
    let target = &event.target;
    // A withheld row names no target (TS audit-events withheld spread).
    let target_label = if destination.withheld {
        None
    } else {
        match target.as_ref().and_then(|t| t.target_label.as_deref()) {
            Some(label) => bounded(Some(label), 200),
            None => {
                if event.actor.actor_type == AuditActorType::User {
                    None
                } else {
                    bounded(facts.person_email.as_deref(), 200)
                }
            }
        }
    };
    let metadata = if destination.withheld {
        let subset: Map<String, Value> = event
            .metadata
            .iter()
            .filter(|(key, _)| VAULT_FIELDS_FOR_OTHERS.contains(&key.as_str()))
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        event_metadata(&subset)
    } else {
        event_metadata(&event.metadata)
    };
    RowValues {
        space_id: bounded(event.space_id.as_deref(), 128),
        space_name,
        actor_id: bounded(event.actor.actor_id.as_deref(), 128),
        actor_label,
        target_type: bounded(target.as_ref().map(|t| t.target_type.as_str()), 64),
        target_id: bounded(target.as_ref().and_then(|t| t.target_id.as_deref()), 200),
        target_label,
        run_id: bounded(event.run_id.as_deref(), 128),
        thread_id: bounded(event.thread_id.as_deref(), 128),
        ip: bounded(event.ip.as_deref(), 64),
        user_agent: bounded(event.user_agent.as_deref(), 512),
        metadata,
    }
}

async fn insert_rows(
    tx: &mut PgConnection,
    event: &AuditEvent,
    facts: &Facts,
    destinations: &[Destination],
) -> Result<(), sqlx::Error> {
    let shared_now = destinations
        .iter()
        .any(|d| d.shared_created_at)
        .then(Utc::now);
    for destination in destinations {
        let row = row_values(event, facts, destination);
        sqlx::query(
            "INSERT INTO audit_events (\
                 id, \"organizationId\", \"spaceId\", \"spaceName\", \"actorType\", \"actorId\", \
                 \"actorLabel\", action, \"targetType\", \"targetId\", \"targetLabel\", outcome, \
                 \"runId\", \"threadId\", ip, \"userAgent\", metadata, \"createdAt\") \
             VALUES ('audit_' || gen_random_uuid(), $1, $2, $3, $4, $5, $6, $7, $8, $9, $10, \
                 $11, $12, $13, $14, $15, $16, COALESCE($17::timestamptz, now()))",
        )
        .bind(&destination.organization_id)
        .bind(&row.space_id)
        .bind(&row.space_name)
        .bind(actor_type_str(event.actor.actor_type))
        .bind(&row.actor_id)
        .bind(&row.actor_label)
        .bind(event.action.chars().take(128).collect::<String>())
        .bind(&row.target_type)
        .bind(&row.target_id)
        .bind(&row.target_label)
        .bind(outcome_str(event.outcome))
        .bind(&row.run_id)
        .bind(&row.thread_id)
        .bind(&row.ip)
        .bind(&row.user_agent)
        .bind(Value::Object(row.metadata))
        .bind(shared_now)
        .execute(&mut *tx)
        .await?;
    }
    Ok(())
}

/// Append one audit event in its own system transaction. Returns whether
/// a row landed. Never fails the caller: a failed write is logged here.
/// An event with no destination writes nothing and returns false with no
/// log line, as in TS.
pub async fn record(pool: &PgPool, event: &AuditEvent) -> bool {
    let mut tx = match crate::system_tx::begin(
        pool,
        "append an audit event",
        crate::system_tx::Isolation::ReadCommitted,
    )
    .await
    {
        Ok(tx) => tx,
        Err(error) => {
            log_write_failed(event, &error);
            return false;
        }
    };
    match load_facts(&mut tx, event).await {
        Ok(facts) => {
            let landings = destinations(&facts, event);
            if landings.is_empty() {
                return false;
            }
            match insert_rows(&mut tx, event, &facts, &landings).await {
                Ok(()) => match tx.commit().await {
                    Ok(()) => true,
                    Err(error) => {
                        log_write_failed(event, &error);
                        false
                    }
                },
                Err(error) => {
                    log_write_failed(event, &error);
                    false
                }
            }
        }
        Err(error) => {
            log_write_failed(event, &error);
            false
        }
    }
}

fn log_write_failed(event: &AuditEvent, error: &sqlx::Error) {
    let filtered_metadata = Value::Object(event_metadata(&event.metadata));
    tracing::error!(
        error = %error,
        audit_action = %event.action,
        actor_type = actor_type_str(event.actor.actor_type),
        actor_id = event.actor.actor_id.as_deref(),
        space_id = event.space_id.as_deref(),
        organization_id = event.organization_id.as_deref(),
        target_type = event.target.as_ref().map(|t| t.target_type.as_str()),
        target_id = event.target.as_ref().and_then(|t| t.target_id.as_deref()),
        outcome = outcome_str(event.outcome),
        run_id = event.run_id.as_deref(),
        metadata = %filtered_metadata,
        "audit.event.write_failed"
    );
}

/// Append one audit event inside the caller's transaction. The audit
/// tables are system-only rows, so this switches the transaction to
/// the system context (with the caller's explicit bypass `key`) for
/// the insert and restores the previous settings afterwards, so a
/// tenant transaction can record without losing its own context.
/// Errors propagate so the surrounding change rolls back with the event.
pub async fn record_in(
    tx: &mut PgConnection,
    bypass_key: &str,
    event: &AuditEvent,
) -> Result<(), sqlx::Error> {
    use crate::row_security::{DbContext, LOCAL_SETTINGS_SQL, settings_for};

    let saved: (Option<String>, Option<String>, Option<String>, Option<String>) = sqlx::query_as(
        "SELECT current_setting('app.space_id', true), current_setting('app.user_id', true), \
         current_setting('app.rls_bypass', true), current_setting('app.rls_bypass_key', true)",
    )
    .fetch_one(&mut *tx)
    .await?;
    let context = DbContext::system("append an audit event inside a tenant transaction");
    let settings = settings_for(Some(&context), bypass_key);
    let [space_id, user_id, bypass, key] = settings.params();
    sqlx::query(LOCAL_SETTINGS_SQL)
        .bind(space_id)
        .bind(user_id)
        .bind(bypass)
        .bind(key)
        .execute(&mut *tx)
        .await?;
    let result = async {
        let facts = load_facts(&mut *tx, event).await?;
        let landings = destinations(&facts, event);
        insert_rows(&mut *tx, event, &facts, &landings).await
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
        .execute(&mut *tx)
        .await;
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(actor: AuditActor) -> AuditEvent {
        let mut event = AuditEvent::new("vault.use", actor);
        event.space_id = Some("space-1".into());
        event
    }

    fn vault_event(actor: AuditActor) -> AuditEvent {
        let mut event = event(actor);
        event.target = Some(AuditTarget::new("vault_credential").with_id(Some("item-1")));
        event
            .metadata
            .insert("scope".into(), Value::String("account".into()));
        event
    }

    #[test]
    fn explicit_organization_is_the_only_landing() {
        let mut event = vault_event(AuditActor::user("outsider"));
        event.organization_id = Some("org-x".into());
        let facts = Facts {
            space_organization_id: Some("org-space".into()),
            vault_owner_checked: true,
            vault_owner_role: Some("guest".into()),
            oldest_owned_organization_id: Some("org-personal".into()),
            ..Facts::default()
        };
        let landings = destinations(&facts, &event);
        assert_eq!(landings.len(), 1);
        assert_eq!(landings[0].organization_id, "org-x");
        assert!(!landings[0].withheld);
        assert!(!landings[0].shared_created_at);
    }

    #[test]
    fn guest_outsider_vault_use_lands_withheld_plus_personal() {
        let mut event = vault_event(AuditActor::bot("bot-1", "Bot"));
        event.user_id = Some("owner".into());
        let facts = Facts {
            space_organization_id: Some("org-space".into()),
            space_name: Some("Space".into()),
            vault_owner_role: Some("guest".into()),
            vault_owner_checked: true,
            oldest_owned_organization_id: Some("org-personal".into()),
            ..Facts::default()
        };
        let landings = destinations(&facts, &event);
        assert_eq!(landings.len(), 2);
        assert_eq!(landings[0].organization_id, "org-space");
        assert!(landings[0].withheld);
        assert!(!landings[0].clear_space_name);
        assert_eq!(landings[1].organization_id, "org-personal");
        assert!(!landings[1].withheld);
        assert!(landings[1].clear_space_name);
        assert!(landings.iter().all(|l| l.shared_created_at));
    }

    #[test]
    fn guest_with_comma_role_is_not_an_outsider() {
        let event = vault_event(AuditActor::bot("bot-1", "Bot"));
        let facts = Facts {
            space_organization_id: Some("org-space".into()),
            vault_owner_role: Some("guest,admin".into()),
            vault_owner_checked: true,
            oldest_owned_organization_id: None,
            ..Facts::default()
        };
        let landings = destinations(&facts, &event);
        assert_eq!(landings.len(), 1);
        assert!(!landings[0].withheld);
    }

    #[test]
    fn owner_own_account_action_lands_only_in_personal_organization() {
        let mut event = vault_event(AuditActor::user("owner"));
        event.user_id = Some("owner".into());
        let facts = Facts {
            space_organization_id: Some("org-space".into()),
            vault_owner_role: Some("owner".into()),
            vault_owner_checked: true,
            oldest_owned_organization_id: Some("org-personal".into()),
            ..Facts::default()
        };
        let landings = destinations(&facts, &event);
        assert_eq!(landings.len(), 1);
        assert_eq!(landings[0].organization_id, "org-personal");
        assert!(!landings[0].withheld);
        assert!(!landings[0].shared_created_at);
    }

    #[test]
    fn owner_own_action_without_personal_lands_withheld_in_space() {
        let event = vault_event(AuditActor::user("owner"));
        let facts = Facts {
            space_organization_id: Some("org-space".into()),
            vault_owner_role: Some("owner".into()),
            vault_owner_checked: true,
            oldest_owned_organization_id: None,
            ..Facts::default()
        };
        let landings = destinations(&facts, &event);
        assert_eq!(landings.len(), 1);
        assert!(landings[0].withheld);
    }

    #[test]
    fn person_without_space_lands_in_each_non_guest_organization() {
        let mut event = event(AuditActor::user("member"));
        event.space_id = None;
        let facts = Facts {
            non_guest_organization_ids: vec!["org-a".into(), "org-b".into()],
            ..Facts::default()
        };
        let landings = destinations(&facts, &event);
        assert_eq!(
            landings
                .iter()
                .map(|l| l.organization_id.as_str())
                .collect::<Vec<_>>(),
            ["org-a", "org-b"]
        );
        assert!(landings.iter().all(|l| !l.withheld));
    }

    #[test]
    fn missing_space_drops_the_event() {
        let event = vault_event(AuditActor::user("member"));
        let facts = Facts {
            non_guest_organization_ids: vec!["org-a".into()],
            ..Facts::default()
        };
        assert!(destinations(&facts, &event).is_empty());
    }

    #[test]
    fn withheld_row_names_no_target() {
        let mut event = vault_event(AuditActor::bot("bot-1", "Bot"));
        event.user_id = Some("owner".into());
        event.target = Some(
            AuditTarget::new("vault_credential")
                .with_id(Some("item-1"))
                .with_label(Some("Secret Seven")),
        );
        event
            .metadata
            .insert("name".into(), Value::String("Secret Seven".into()));
        let facts = Facts {
            person_email: Some("owner@example.invalid".into()),
            ..Facts::default()
        };
        let withheld = Destination {
            organization_id: "org-space".into(),
            withheld: true,
            clear_space_name: false,
            shared_created_at: false,
        };
        let row = row_values(&event, &facts, &withheld);
        assert_eq!(row.target_label, None);
        assert!(!row.metadata.contains_key("name"));

        let named = Destination {
            withheld: false,
            ..withheld
        };
        let row = row_values(&event, &facts, &named);
        assert_eq!(row.target_label.as_deref(), Some("Secret Seven"));
        assert!(row.metadata.contains_key("name"));
    }

    #[test]
    fn person_and_owner_derivation() {
        let mut event = vault_event(AuditActor::bot("bot-1", "Bot"));
        event.user_id = Some("".into());
        assert_eq!(person_id(&event), None);
        assert_eq!(owner_id(&event).as_deref(), None);
        event.user_id = Some("owner".into());
        assert_eq!(owner_id(&event).as_deref(), Some("owner"));
        event.organization_id = Some("org-x".into());
        assert_eq!(owner_id(&event), None);
    }
}
