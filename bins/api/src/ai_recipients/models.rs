//! The models source (S5-S8): credential choice, the main model,
//! deployment fallback, selection and dedupe. Split from
//! `ai_recipients` along source responsibilities (ACC-7 ratchet).

use super::*;
use chrono::NaiveDateTime;
use sqlx::FromRow;

// -- Model credentials (TS db findModelCredential*) ----------------

#[derive(Clone, Debug, FromRow)]
struct Cred {
    provider: String,
    #[sqlx(rename = "secretId")]
    secret_id: String,
}

#[derive(Clone, Debug, FromRow)]
struct Pref {
    #[sqlx(rename = "credentialId")]
    credential_id: String,
    #[sqlx(rename = "modelId")]
    model_id: Option<String>,
    #[sqlx(rename = "updatedAt")]
    updated_at: NaiveDateTime,
    // Credential columns ride along under c_ names via aliased select.
    #[sqlx(rename = "c_provider")]
    cred_provider: String,
    #[sqlx(rename = "c_secretId")]
    cred_secret_id: String,
}

impl Pref {
    fn credential(&self) -> Cred {
        Cred {
            provider: self.cred_provider.clone(),
            secret_id: self.cred_secret_id.clone(),
        }
    }
    fn same_provider(&self, provider: &str) -> bool {
        canonical_pi_provider_id(&self.cred_provider) == canonical_pi_provider_id(provider)
    }
}

async fn preferences_of(tx: &mut PgConnection, user_id: &str) -> Result<Vec<Pref>, RpcError> {
    sqlx::query_as(
        r#"SELECT p."credentialId", p."modelId", p."updatedAt",
                  c.provider AS "c_provider", c."secretId" AS "c_secretId"
           FROM user_model_preferences p
           JOIN user_model_credentials c ON c.id = p."credentialId"
           WHERE p."userId" = $1"#,
    )
    .bind(user_id)
    .fetch_all(&mut *tx)
    .await
    .map_err(|e| storage_error(&e.to_string()))
}

/// TS `findModelCredential`: the preference owning the asked model,
/// else the provider preference (newest first), else the newest
/// credential of the provider.
async fn find_credential(
    tx: &mut PgConnection,
    user_id: &str,
    provider: &str,
    model_id: Option<&str>,
) -> Result<Option<Cred>, RpcError> {
    let mut prefs: Vec<Pref> = preferences_of(tx, user_id)
        .await?
        .into_iter()
        .filter(|pref| pref.same_provider(provider))
        .collect();
    prefs.sort_by(|a, b| {
        b.updated_at
            .cmp(&a.updated_at)
            .then_with(|| b.credential_id.cmp(&a.credential_id))
    });
    if let Some(requested) = usable_model_id(model_id)
        && let Some(pref) = prefs
            .iter()
            .find(|pref| pref.model_id.as_deref() == Some(requested.as_str()))
    {
        return Ok(Some(pref.credential()));
    }
    if let Some(pref) = prefs.first() {
        return Ok(Some(pref.credential()));
    }
    let variants = stored_pi_provider_ids(provider);
    sqlx::query_as(
        r#"SELECT provider, "secretId" FROM user_model_credentials
           WHERE "userId" = $1 AND provider = ANY($2)
           ORDER BY "updatedAt" DESC, "createdAt" DESC, id DESC
           LIMIT 1"#,
    )
    .bind(user_id)
    .bind(&variants)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| storage_error(&e.to_string()))
}

async fn find_credential_by_id(
    tx: &mut PgConnection,
    user_id: &str,
    credential_id: &str,
    provider: Option<&str>,
) -> Result<Option<Cred>, RpcError> {
    let cred: Option<Cred> = sqlx::query_as(
        r#"SELECT provider, "secretId" FROM user_model_credentials
           WHERE id = $1 AND "userId" = $2"#,
    )
    .bind(credential_id)
    .bind(user_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| storage_error(&e.to_string()))?;
    Ok(cred.filter(|cred| {
        provider.is_none_or(|provider| {
            canonical_pi_provider_id(&cred.provider) == canonical_pi_provider_id(provider)
        })
    }))
}

// -- Role choices and the main model --------------------------------

#[derive(Clone, Debug, FromRow)]
struct RoleChoice {
    role: String,
    position: i32,
    provider: String,
    #[sqlx(rename = "modelId")]
    model_id: String,
    #[sqlx(rename = "credentialId")]
    credential_id: Option<String>,
    #[sqlx(rename = "creditOfferingId")]
    credit_offering_id: Option<String>,
}

async fn role_choices(
    tx: &mut PgConnection,
    ctx: &ListContext,
    scope: SettingsScope,
) -> Result<Vec<RoleChoice>, RpcError> {
    let (sql, binds): (&'static str, Vec<String>) = match scope {
        SettingsScope::Account => (
            r#"SELECT role, position, provider, "modelId", "credentialId", "creditOfferingId"
               FROM user_model_role_choices WHERE "userId" = $1
               ORDER BY role ASC, position ASC"#,
            vec![ctx.user_id.clone()],
        ),
        SettingsScope::Space => (
            r#"SELECT role, position, provider, "modelId", "credentialId", "creditOfferingId"
               FROM space_model_role_choices WHERE "spaceId" = $1 AND "userId" = $2
               ORDER BY role ASC, position ASC"#,
            vec![ctx.space_id.clone(), ctx.user_id.clone()],
        ),
    };
    let mut query = sqlx::query_as::<_, RoleChoice>(sqlx::AssertSqlSafe(sql.to_owned()));
    for bind in &binds {
        query = query.bind(bind);
    }
    query
        .fetch_all(&mut *tx)
        .await
        .map_err(|e| storage_error(&e.to_string()))
}

#[derive(Clone)]
struct MainModel {
    provider: String,
    model_id: String,
    credential: Option<Cred>,
    credential_id: Option<String>,
    credit_offering_id: Option<String>,
    org_connection_id: Option<String>,
}

impl MainModel {
    fn connection_id(&self) -> Option<String> {
        if let Some(org) = &self.org_connection_id {
            Some(format!("organization:{org}"))
        } else if let Some(credit) = &self.credit_offering_id {
            Some(format!("credits:{credit}"))
        } else {
            self.credential_id.clone()
        }
    }
}

/// TS `resolveMemberMainModel`: the member's organization connection
/// for this space, else the applied main role's primary.
async fn resolve_main(
    tx: &mut PgConnection,
    ctx: &ListContext,
    requested: Option<SettingsScope>,
) -> Result<Option<MainModel>, RpcError> {
    if requested != Some(SettingsScope::Account) {
        let org: Option<(Option<String>, Option<String>, Option<String>)> = sqlx::query_as(
            r#"SELECT "organizationModelConnectionId", "organizationModelProvider",
                      "organizationModelId"
               FROM space_members WHERE "spaceId" = $1 AND "userId" = $2"#,
        )
        .bind(&ctx.space_id)
        .bind(&ctx.user_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| storage_error(&e.to_string()))?;
        if let Some((Some(connection), Some(provider), Some(model_id))) = org
            && !connection.is_empty()
            && !provider.is_empty()
            && !model_id.is_empty()
        {
            return Ok(Some(MainModel {
                provider,
                model_id,
                credential: None,
                credential_id: None,
                credit_offering_id: None,
                org_connection_id: Some(connection),
            }));
        }
    }
    let scope = settings_target(
        tx,
        &ctx.space_id,
        &ctx.user_id,
        SpaceSetting::Models,
        requested,
    )
    .await
    .map_err(|e| storage_error(&e.to_string()))?;
    let choices = role_choices(tx, ctx, scope).await?;
    let Some(primary) = choices
        .iter()
        .find(|choice| choice.role == "main" && choice.position == 0)
    else {
        return Ok(None);
    };
    let credential = if primary.credit_offering_id.is_some() {
        None
    } else if let Some(credential_id) = &primary.credential_id {
        find_credential_by_id(tx, &ctx.user_id, credential_id, Some(&primary.provider)).await?
    } else {
        find_credential(tx, &ctx.user_id, &primary.provider, Some(&primary.model_id)).await?
    };
    Ok(Some(MainModel {
        provider: primary.provider.clone(),
        model_id: primary.model_id.clone(),
        credential,
        credential_id: primary.credential_id.clone(),
        credit_offering_id: primary.credit_offering_id.clone(),
        org_connection_id: None,
    }))
}

// -- Deployment defaults (TS deploymentModelRole, main only) --------

#[derive(Clone, Debug, FromRow)]
struct DeploymentRow {
    #[sqlx(rename = "defaultModelProvider")]
    default_provider: Option<String>,
    #[sqlx(rename = "defaultModelId")]
    default_model_id: Option<String>,
    #[sqlx(rename = "deploymentModelProvider")]
    dep_provider: Option<String>,
    #[sqlx(rename = "deploymentModelId")]
    dep_model_id: Option<String>,
    #[sqlx(rename = "deploymentModelCredentialCipher")]
    dep_cipher: Option<String>,
    #[sqlx(rename = "modelCreditsEnabled")]
    credits_enabled: bool,
}

/// Operator credit offerings from `MODEL_CREDIT_OFFERINGS` (lenient:
/// the deployment-model zod gate runs at server start in TS).
struct Offerings {
    default_offering_id: Option<String>,
    entries: Vec<(String, String, String)>, // id, provider, modelId
}

fn offerings() -> Option<Offerings> {
    let raw = std::env::var("MODEL_CREDIT_OFFERINGS").ok()?;
    let value: Value = serde_json::from_str(&raw).ok()?;
    let entries = value
        .get("offerings")?
        .as_array()?
        .iter()
        .filter_map(|entry| {
            Some((
                entry.get("id")?.as_str()?.to_owned(),
                entry.get("provider")?.as_str()?.to_owned(),
                entry.get("modelId")?.as_str()?.to_owned(),
            ))
        })
        .collect();
    Some(Offerings {
        default_offering_id: value
            .get("defaultOfferingId")
            .and_then(Value::as_str)
            .map(str::to_owned),
        entries,
    })
}

fn deployment_key_env(provider: &str) -> Option<&'static str> {
    match provider {
        "openrouter" => Some("OPENROUTER_API_KEY"),
        "anthropic" => Some("ANTHROPIC_API_KEY"),
        "deepseek" => Some("DEEPSEEK_API_KEY"),
        "openai" => Some("OPENAI_API_KEY"),
        "local" => Some("RAKAZO_LOCAL_MODELS_API_KEY"),
        _ => None,
    }
}

/// TS `resolveDeploymentModel` without offerings: provider from
/// `PI_DEFAULT_PROVIDER` (default openrouter), configured when its
/// key env is set (host-credential deployments read as configured
/// only for the local provider's declared models — not modeled).
fn env_deployment() -> (String, Option<String>, bool) {
    if let Some(off) = offerings() {
        let selected = off
            .entries
            .iter()
            .find(|(id, _, _)| Some(id) == off.default_offering_id.as_ref());
        return match selected {
            Some((_, provider, model)) => (provider.clone(), Some(model.clone()), true),
            None => (String::new(), None, false),
        };
    }
    let provider = env_trimmed("PI_DEFAULT_PROVIDER").unwrap_or_else(|| "openrouter".to_owned());
    let model = env_trimmed("PI_DEFAULT_MODEL");
    let keyed = deployment_key_env(&provider).is_some_and(|name| env_trimmed(name).is_some());
    (provider, model, keyed)
}

fn admin_deployment(row: &DeploymentRow, off: &Option<Offerings>) -> Option<(String, String)> {
    let provider = row
        .dep_provider
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())?;
    let model = row
        .dep_model_id
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())?;
    let cipher = row
        .dep_cipher
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())?;
    let _ = cipher;
    if row.credits_enabled || off.is_some() {
        return None;
    }
    // TS also gates on the Pi catalog; that registry is not carried
    // in this crate yet, so the saved pair stands as configured.
    Some((provider.to_owned(), model.to_owned()))
}

/// The deployment fallback primary (TS `deploymentModelRole` main):
/// admin-saved, else settings default, else the environment's —
/// with credit offerings narrowing to their default when set.
fn deployment_primary(
    row: Option<&DeploymentRow>,
    env: &(String, Option<String>, bool),
    admin: &Option<(String, String)>,
) -> Option<(String, String)> {
    let off = offerings();
    let provider = admin
        .as_ref()
        .map(|(p, _)| p.clone())
        .or_else(|| row.and_then(|r| r.default_provider.clone()))
        .or_else(|| Some(env.0.clone()))
        .filter(|p| !p.is_empty())?;
    let model = admin
        .as_ref()
        .map(|(_, m)| m.clone())
        .or_else(|| row.and_then(|r| usable_model_id(r.default_model_id.as_deref())))
        .or_else(|| env.1.clone())
        .or_else(|| usable_model_id(env.1.as_deref()))?;
    if let Some(off) = &off
        && !off
            .entries
            .iter()
            .any(|(_, p, m)| p == &provider && m == &model)
    {
        return off
            .entries
            .iter()
            .find(|(id, _, _)| Some(id) == off.default_offering_id.as_ref())
            .map(|(_, p, m)| (p.clone(), m.clone()));
    }
    Some((provider, model))
}

// -- The models source (S5-S8) ---------------------------------------

#[derive(Clone)]
struct Override {
    provider: Option<String>,
    model_id: Option<String>,
    credential_id: Option<String>,
}

#[derive(Clone)]
struct Sel {
    provider: Option<String>,
    id: Option<String>,
    credential: Option<Cred>,
    connection_id: Option<String>,
    optional: bool,
}

/// TS `selectConfiguredModel` with no billing: a model is runnable
/// on its own connection; hosted (credit-funded) deployment models
/// arrive with the billing area.
fn select_configured(
    override_: &Option<Override>,
    override_cred: &Option<Cred>,
    main: &Option<MainModel>,
    fallback: &Option<(String, String)>,
) -> Sel {
    let has_override = override_
        .as_ref()
        .is_some_and(|o| o.provider.is_some() && usable_model_id(o.model_id.as_deref()).is_some());
    let use_override = has_override && override_cred.is_some();
    let use_main = !use_override
        && main.as_ref().is_some_and(|main| {
            main.credential_id.is_some()
                || main.credit_offering_id.is_some()
                || main.org_connection_id.is_some()
                || main.credential.is_some()
        });
    if use_override {
        let o = override_.clone().expect("override present");
        Sel {
            provider: o.provider,
            id: usable_model_id(o.model_id.as_deref()),
            credential: override_cred.clone(),
            connection_id: None,
            optional: false,
        }
    } else if use_main {
        let main = main.clone().expect("main present");
        let connection_id = main.connection_id();
        Sel {
            provider: Some(main.provider),
            id: Some(main.model_id),
            credential: main.credential,
            connection_id,
            optional: false,
        }
    } else {
        Sel {
            provider: fallback.as_ref().map(|(p, _)| p.clone()),
            id: fallback.as_ref().map(|(_, m)| m.clone()),
            credential: None,
            connection_id: None,
            optional: false,
        }
    }
}

pub(super) struct ModelsSource;

async fn models_recipients(
    tx: &mut PgConnection,
    ctx: &ListContext,
) -> Result<Vec<Found>, RpcError> {
    if !ctx.models_enabled {
        return Ok(Vec::new());
    }
    #[derive(FromRow)]
    struct BotRow {
        #[sqlx(rename = "modelProvider")]
        provider: Option<String>,
        #[sqlx(rename = "modelId")]
        model_id: Option<String>,
        #[sqlx(rename = "modelCredentialId")]
        credential_id: Option<String>,
    }
    let bots: Vec<BotRow> = sqlx::query_as(
        r#"SELECT "modelProvider", "modelId", "modelCredentialId" FROM bots
           WHERE "spaceId" = $1 AND "archivedAt" IS NULL
             AND ($2::text[] IS NULL OR id = ANY($2))"#,
    )
    .bind(&ctx.space_id)
    .bind(&ctx.target_bot_ids)
    .fetch_all(&mut *tx)
    .await
    .map_err(|e| storage_error(&e.to_string()))?;
    // A named routine counts even paused; unnamed asks see active
    // routines only (S7) — $3 is "a routine was named".
    let routines: Vec<BotRow> = sqlx::query_as(
        r#"SELECT r."modelProvider", r."modelId", NULL AS "modelCredentialId"
           FROM routines r JOIN bots b ON b.id = r."botId" AND b."archivedAt" IS NULL
           WHERE r."userId" = $1 AND r."modelProvider" IS NOT NULL AND r."modelId" IS NOT NULL
             AND ($2::text[] IS NULL OR r."botId" = ANY($2))
             AND ($3::boolean OR r.active)"#,
    )
    .bind(&ctx.user_id)
    .bind(&ctx.target_bot_ids)
    .bind(ctx.query.routine_id.is_some())
    .fetch_all(&mut *tx)
    .await
    .map_err(|e| storage_error(&e.to_string()))?;
    let main = resolve_main(tx, ctx, ctx.query.settings_scope).await?;
    let settings_row: Option<DeploymentRow> = sqlx::query_as(
        r#"SELECT "defaultModelProvider", "defaultModelId", "deploymentModelProvider",
                  "deploymentModelId", "deploymentModelCredentialCipher", "modelCreditsEnabled"
           FROM deployment_settings WHERE id = 'default'"#,
    )
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| storage_error(&e.to_string()))?;
    let env = env_deployment();
    let off = offerings();
    let admin = settings_row
        .as_ref()
        .and_then(|row| admin_deployment(row, &off));
    let has_deployment = env.2 || admin.is_some();
    let fallback = if has_deployment {
        let deployment = env.2.then(|| env.clone());
        deployment_primary(
            settings_row.as_ref(),
            deployment.as_ref().unwrap_or(&(String::new(), None, false)),
            &admin,
        )
        .or_else(|| deployment_primary(settings_row.as_ref(), &env, &admin).filter(|_| env.2))
    } else {
        None
    };
    let to_override = |row: &BotRow| Override {
        provider: row.provider.clone(),
        model_id: row.model_id.clone(),
        credential_id: row.credential_id.clone(),
    };
    let mut overrides: Vec<Option<Override>> = Vec::new();
    if ctx.target_bot_ids.is_none() {
        overrides.push(None);
    }
    overrides.extend(bots.iter().map(|b| Some(to_override(b))));
    overrides.extend(routines.iter().map(|r| Some(to_override(r))));
    let mut selected: Vec<Sel> = Vec::new();
    for override_ in &overrides {
        let pinned = match override_ {
            Some(o) if o.credential_id.is_some() => {
                find_credential_by_id(
                    tx,
                    &ctx.user_id,
                    o.credential_id.as_deref().expect("checked"),
                    o.provider.as_deref(),
                )
                .await?
            }
            _ => None,
        };
        let override_cred = match pinned {
            Some(cred) => Some(cred),
            None => match override_ {
                Some(o)
                    if o.provider.is_some() && usable_model_id(o.model_id.as_deref()).is_some() =>
                {
                    find_credential(
                        tx,
                        &ctx.user_id,
                        o.provider.as_deref().expect("checked"),
                        o.model_id.as_deref(),
                    )
                    .await?
                }
                _ => None,
            },
        };
        selected.push(select_configured(
            override_,
            &override_cred,
            &main,
            &fallback,
        ));
    }
    // Connected preferences stay reachable by helpers (optional).
    for pref in preferences_of(tx, &ctx.user_id).await? {
        selected.push(Sel {
            provider: Some(pref.cred_provider.clone()),
            id: Some(pref.model_id.clone().unwrap_or_default()),
            credential: Some(pref.credential()),
            connection_id: None,
            optional: true,
        });
    }
    // Every role choice's models, fallbacks included.
    let scope = settings_target(
        tx,
        &ctx.space_id,
        &ctx.user_id,
        SpaceSetting::Models,
        ctx.query.settings_scope,
    )
    .await
    .map_err(|e| storage_error(&e.to_string()))?;
    for choice in role_choices(tx, ctx, scope).await? {
        let credential = match &choice.credential_id {
            Some(id) => find_credential_by_id(tx, &ctx.user_id, id, None).await?,
            None => {
                find_credential(tx, &ctx.user_id, &choice.provider, Some(&choice.model_id)).await?
            }
        };
        if credential.is_some() {
            selected.push(Sel {
                provider: Some(choice.provider.clone()),
                id: Some(choice.model_id.clone()),
                credential,
                connection_id: None,
                optional: choice.role == "main" && choice.position > 0,
            });
        }
    }
    // The team chat's judge model, when configured, is required.
    if let (Some(provider), Some(model)) = (
        env_trimmed("TEAM_CHAT_JUDGE_PROVIDER"),
        env_trimmed("TEAM_CHAT_JUDGE_MODEL"),
    ) {
        let credential = find_credential(tx, &ctx.user_id, &provider, Some(&model)).await?;
        selected.push(Sel {
            provider: Some(provider),
            id: Some(model),
            credential,
            connection_id: None,
            optional: false,
        });
    }
    // Dedupe by [provider, id, secretId, connectionId]; optional
    // only when every mention was optional (S8).
    let mut deduped: Vec<Sel> = Vec::new();
    let mut index_of: HashMap<String, usize> = HashMap::new();
    for sel in selected {
        let Some(provider) = sel.provider.clone().filter(|p| !p.is_empty()) else {
            continue;
        };
        let key = serde_json::to_string(&vec![
            Value::String(provider.clone()),
            sel.id.clone().map(Value::String).unwrap_or(Value::Null),
            sel.credential
                .as_ref()
                .map(|c| Value::String(c.secret_id.clone()))
                .unwrap_or(Value::Null),
            sel.connection_id
                .clone()
                .map(Value::String)
                .unwrap_or(Value::Null),
        ])
        .expect("sel key serializes");
        match index_of.get(&key) {
            Some(index) => {
                let existing = &mut deduped[*index];
                existing.optional = existing.optional && sel.optional;
            }
            None => {
                index_of.insert(key, deduped.len());
                deduped.push(sel);
            }
        }
    }
    let mut found = Vec::new();
    for sel in deduped {
        let provider = sel.provider.clone().expect("provider kept");
        let mut base_url: Option<String> = None;
        if let (Some(model_id), Some(connection)) = (&sel.id, &sel.connection_id)
            && let Some(connection_id) = connection.strip_prefix("organization:")
        {
            let row: Option<(String, String)> = sqlx::query_as(
                r#"SELECT c."secretId", c.ciphertext
                   FROM organization_model_connections c
                   JOIN spaces s ON s."organizationId" = c."organizationId"
                   WHERE c.id = $1 AND c.provider = $2 AND c."modelId" = $3 AND s.id = $4
                     AND EXISTS (SELECT 1 FROM "member" m
                                 WHERE m."organizationId" = c."organizationId"
                                   AND m."userId" = $5 AND m.role <> 'guest')"#,
            )
            .bind(connection_id)
            .bind(&provider)
            .bind(model_id)
            .bind(&ctx.space_id)
            .bind(&ctx.user_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|e| storage_error(&e.to_string()))?;
            let Some((secret_id, ciphertext)) = row else {
                continue;
            };
            base_url = match open_secret(ctx, &secret_id, &ciphertext).await {
                Some(plaintext) => base_url_of(&plaintext),
                None => None,
            };
        }
        if let Some(cred) = &sel.credential
            && let Some(plaintext) = secret_plaintext(tx, ctx, &cred.secret_id, &ctx.user_id).await
        {
            base_url = base_url_of(&plaintext);
        }
        found.push(Found {
            provider,
            data_use: "model",
            base_url,
            optional: sel.optional,
        });
    }
    Ok(found)
}

impl RecipientSource for ModelsSource {
    fn name(&self) -> &'static str {
        "models"
    }
    fn recipients<'a>(
        &'a self,
        tx: &'a mut PgConnection,
        ctx: &'a ListContext,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<Vec<Found>, RpcError>> + Send + 'a>,
    > {
        Box::pin(models_recipients(tx, ctx))
    }
}
