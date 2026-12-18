//! Wave 9 batch 2 — credential vault (`vault.*`, 6 client-called rows) and
//! chat groups (`groups.*`, 8 client-called rows) still marked Missing in
//! `docs/wave7-contract-gaps.md`, plus the contract extras `vault.bots`
//! and `groups.get` (defined in TS, not client-called in the gaps table).
//!
//! TS sources (behavior read per procedure before porting):
//! - Contracts: `packages/contracts/src/bots/bots-rpc.ts` (`vault` block),
//!   `bots/bot-secrets.ts` (`VaultPutInput`, `BotSecretMetadata`,
//!   `VaultRevealed`, `VaultUse`, origin/command rules),
//!   `integrations/vault-import.ts` (`VaultImportInput/Result`,
//!   `vaultImportOrigin`, skip reasons), `spaces/spaces-rpc.ts`
//!   (`groups` block) and `spaces/groups.ts` (`Group`, member bounds 2..=10).
//! - Routes: `apps/api/src/routes/bots.ts` (`vault.*` handlers over
//!   `saveVaultCredential`/`importVaultLogins`, `groups.*` handlers over
//!   `groupRepos`), `packages/db/src/spaces/groups.ts` (group repo
//!   semantics), `packages/adapters/src/secrets/vault/vault-items.ts`
//!   (metadata DTO, previews, reveal, remove).
//!
//! Implemented procedures:
//! - `vault/list`, `vault/bots`, `vault/put`, `vault/reveal`,
//!   `vault/import`, `vault/activity`, `vault/remove`.
//! - `groups/create`, `groups/list`, `groups/listArchived`, `groups/get`,
//!   `groups/duplicate`, `groups/update`, `groups/archive`,
//!   `groups/restore`, `groups/remove`.
//! - `organizations/vault/*` is already implemented in `rpc_orgs`
//!   (Wave 9 batch 1) and is deliberately not duplicated here.
//!
//! Store: module-scoped in-memory [`Vault2Store`] seeded like the
//! `rpc_memory2` sibling (TODO(wave-8+): swap for Postgres behind the
//! same seams). Secret values are sealed at rest with
//! `rakazo-auth` content-crypto ([`rakazo_auth::seal_text`]) under a
//! seeded offline data key; plaintext is never stored and never
//! serialized by list/put/import/activity/remove. `vault/reveal` is the
//! one TS exception (contract output `VaultRevealed`): it answers only
//! after the TS identity-confirmation gate (seeded confirmed-user set;
//! everyone else gets typed `IDENTITY_CONFIRMATION_REQUIRED`) and then
//! opens the sealed value, exactly as TS `revealBotSecret` does.
//! Scope: `scope: "space"` keys items to the actor's space, `"account"`
//! (and omitted, offline seam for TS `settingsTarget`) keys them to the
//! actor's user. `everySpace` merges are not modeled (documented seam).
//!
//! Auth: like `rpc_memory2`, mount unguarded with [`router`] (falls back
//! to the fixture actor so offline clients get seeded behavior) or with
//! [`router_with_guard`] for the `signedIn` guard.

use std::{
    collections::HashSet,
    sync::{Arc, Mutex},
};

use axum::{
    Json, Router,
    body::Bytes,
    extract::{Extension, State},
    http::StatusCode,
    middleware,
    response::{IntoResponse, Response},
    routing::{MethodRouter, post},
};
use rakazo_auth::{ContentLocation, DataKey, open_text, seal_text};
use rakazo_contracts::{
    bots_rpc::{VaultNameScopeInput, VaultRemoveOutput},
    bots_secrets::{
        BotSecretAuth, BotSecretMetadata, CardSecretValue, LoginFieldInput, LoginSecretValue,
        SettingsScope, VaultBot, VaultListInput, VaultPolicy, VaultPreview, VaultPutInput,
        VaultRevealInput, VaultRevealed, VaultUse, bot_secret_origin_ok, card_summary,
        command_variable_name, command_variable_problem, decode_card_secret, decode_contact_secret,
        decode_login_secret, encode_card_secret, encode_contact_secret, encode_login_secret,
        is_bot_secret_name, is_siteless_auth,
    },
    integrations::{
        VaultImportInput as ContractsVaultImportInput, VaultImportNotSaved, VaultImportReason,
        VaultImportResult, VaultImportRow, VaultImportSkipped, none_skipped,
    },
    spaces::{
        CreateGroupInput, GROUP_MEMBER_MAX, GROUP_MEMBER_MIN, GROUP_NAME_MAX_LENGTH, Group,
        GroupDetail, GroupIdInput, GroupMember, OkOutput, UpdateGroupInput,
    },
};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::{
    auth_guard::{ActorContext, SignedInGuard, signed_in_guard},
    rpc::{ClientErrorKind, RpcError, client_error_status},
};

const SEED_TIME: &str = "2026-12-11T00:00:00.000Z";
const FIXTURE_USER: &str = "user_fixture";
const FIXTURE_SPACE: &str = "space_fixture";
/// TS `VAULT_ITEM_LIMIT`: the most items one vault holds.
const VAULT_ITEM_LIMIT: usize = 1_000;
/// TS `VAULT_IMPORT_BATCH_LIMIT`.
const VAULT_IMPORT_BATCH_LIMIT: usize = 100;

fn now_iso() -> String {
    chrono::Utc::now()
        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string()
}

fn iso_ms(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms)
        .map(|dt| dt.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string())
        .unwrap_or_else(|| SEED_TIME.to_string())
}

/// Strictly increasing timestamp over `prev` (TS `nextSpaceUpdate` style).
fn next_iso(prev: &str) -> String {
    let now_ms = chrono::Utc::now().timestamp_millis();
    let prev_ms = chrono::DateTime::parse_from_rfc3339(prev)
        .map(|dt| dt.timestamp_millis())
        .unwrap_or(0);
    iso_ms(now_ms.max(prev_ms + 1))
}

fn id_of(value: &str) -> rakazo_contracts::ids::Id {
    rakazo_contracts::ids::Id::new(value.to_owned()).expect("fixture id is non-empty without NUL")
}

/// The actor the unguarded mount falls back to (see module doc).
pub fn fixture_actor() -> rakazo_contracts::ids::Actor {
    rakazo_contracts::ids::Actor {
        user_id: id_of(FIXTURE_USER),
        space_id: id_of(FIXTURE_SPACE),
        email: "fixture@example.com".into(),
        is_deployment_owner: false,
    }
}

fn bad_request(message: impl Into<String>) -> RpcError {
    RpcError::bad_request(message)
}

fn not_found(message: impl Into<String>) -> RpcError {
    RpcError {
        code: "NOT_FOUND",
        message: message.into(),
        status: client_error_status(ClientErrorKind::NotFound),
    }
}

fn conflict(message: impl Into<String>) -> RpcError {
    RpcError {
        code: "CONFLICT",
        message: message.into(),
        status: client_error_status(ClientErrorKind::Conflict),
    }
}

/// TS `requireIdentityConfirmation` (auth/identity-confirmation.ts).
fn identity_required() -> RpcError {
    RpcError {
        code: "IDENTITY_CONFIRMATION_REQUIRED",
        message: "Confirm it's you".into(),
        status: client_error_status(ClientErrorKind::Forbidden),
    }
}

fn parse<T: DeserializeOwned>(input: &Value, procedure: &str) -> Result<T, RpcError> {
    serde_json::from_value(input.clone())
        .map_err(|err| bad_request(format!("{procedure} input is invalid: {err}")))
}

// -- sealing (rakazo-auth content-crypto, seeded offline data key) -----------

fn seed_data_key(space_id: &str) -> DataKey {
    DataKey {
        id: "vault-seed-key".into(),
        space_id: space_id.to_owned(),
        version: 1,
        // Offline seam only; production keys come from the space key store.
        key: [7u8; 32].to_vec(),
    }
}

fn vault_location(owner_user: &str, scope_key: &str, name: &str) -> ContentLocation {
    ContentLocation {
        table: "vault_credentials".into(),
        column: "ciphertext".into(),
        row_id: format!("{scope_key}:{name}"),
        owner: owner_user.to_owned(),
    }
}

fn seal_value(
    space_id: &str,
    owner_user: &str,
    scope_key: &str,
    name: &str,
    plaintext: &str,
) -> String {
    seal_text(
        &seed_data_key(space_id),
        &vault_location(owner_user, scope_key, name),
        plaintext,
    )
}

fn open_value(item: &VaultItem) -> Option<String> {
    open_text(
        &seed_data_key(&item.space_id),
        &vault_location(&item.owner_user, &item.scope_key, &item.name),
        &item.sealed,
    )
    .ok()
}

// -- vault records -------------------------------------------------------------

#[derive(Debug, Clone)]
struct VaultItem {
    scope_key: String,
    owner_user: String,
    space_id: String,
    name: String,
    origin: String,
    auth: BotSecretAuth,
    /// Owner-given title, possibly empty (DTO fills the display title).
    title: String,
    note: String,
    policy: VaultPolicy,
    all_bots: bool,
    bot_ids: Vec<String>,
    also_on: Vec<String>,
    sealed: String,
    uses: Vec<VaultUse>,
    created_at: String,
    updated_at: String,
}

fn scope_key_for(actor: &rakazo_contracts::ids::Actor, scope: Option<SettingsScope>) -> String {
    match scope {
        Some(SettingsScope::Space) => format!("space:{}", actor.space_id.as_str()),
        _ => format!("user:{}", actor.user_id.as_str()),
    }
}

/// TS `itemPreview`: login username / otp flag, card summary, contact fields.
fn item_preview(item: &VaultItem) -> Option<VaultPreview> {
    let plaintext = open_value(item)?;
    match item.auth {
        BotSecretAuth::Login => {
            let login = decode_login_secret(&plaintext).ok()?;
            let username = login
                .fields
                .iter()
                .find(|field| !field.hidden)
                .map(|field| field.value.clone())
                .filter(|value| !value.is_empty());
            let otp = login
                .otp
                .as_ref()
                .filter(|value| !value.is_empty())
                .map(|_| true);
            Some(VaultPreview {
                username,
                otp,
                card: None,
                contact: None,
            })
        }
        BotSecretAuth::Card => {
            let card = decode_card_secret(&plaintext).ok()?;
            Some(VaultPreview {
                username: None,
                otp: None,
                card: Some(card_summary(&card)),
                contact: None,
            })
        }
        BotSecretAuth::Contact => {
            let contact = decode_contact_secret(&plaintext).ok()?;
            Some(VaultPreview {
                username: None,
                otp: None,
                card: None,
                contact: Some(contact),
            })
        }
        _ => None,
    }
}

fn origin_host(origin: &str) -> Option<String> {
    let authority = origin.split("://").nth(1)?;
    let host_port = authority.split(['/', '?', '#']).next()?;
    let host = host_port.rsplit('@').next()?;
    let host = match host.strip_prefix('[') {
        Some(rest) => rest.split(']').next()?.to_owned(),
        None => host.split(':').next()?.to_owned(),
    };
    if host.is_empty() { None } else { Some(host) }
}

/// TS `vaultItemTitle` display-title fallback chain.
fn display_title(item: &VaultItem, preview: Option<&VaultPreview>) -> String {
    if !item.title.is_empty() {
        return item.title.clone();
    }
    if let Some(card) = preview.and_then(|preview| preview.card.as_ref()) {
        return format!("{} ·· {}", card.brand, card.last4);
    }
    if let Some(name) = preview
        .and_then(|preview| preview.contact.as_ref())
        .and_then(|contact| contact.name.clone())
        .filter(|name| !name.is_empty())
    {
        return name;
    }
    if let Some(host) = origin_host(&item.origin) {
        return host.strip_prefix("www.").unwrap_or(&host).to_owned();
    }
    item.name.clone()
}

/// The metadata DTO (TS `botSecretMetadataDto`). Never carries the value.
fn vault_dto(item: &VaultItem) -> BotSecretMetadata {
    let preview = item_preview(item);
    BotSecretMetadata {
        name: item.name.clone(),
        origin: item.origin.clone(),
        auth: Some(item.auth.clone()),
        title: display_title(item, preview.as_ref()),
        note: item.note.clone(),
        preview,
        policy: Some(item.policy),
        all_bots: Some(item.all_bots),
        bot_ids: Some(item.bot_ids.clone()),
        also_on: matches!(item.auth, BotSecretAuth::Login).then(|| item.also_on.clone()),
        created_at: item.created_at.clone(),
        updated_at: item.updated_at.clone(),
    }
}

/// Slug for a fresh item name (TS `newVaultItemName` seam): lowercase
/// `[a-z0-9_-]`, must start with a letter, at most 64 chars.
fn slugify_name(base: &str) -> String {
    let mut slug = String::new();
    for ch in base.chars() {
        let lowered = ch.to_lowercase().next().unwrap_or(ch);
        if lowered.is_ascii_lowercase()
            || lowered.is_ascii_digit()
            || lowered == '_'
            || lowered == '-'
        {
            slug.push(lowered);
        } else if !slug.ends_with('-') {
            slug.push('-');
        }
    }
    let slug = slug.trim_matches('-').trim_matches('_').to_owned();
    let mut slug: String = slug.chars().take(64).collect();
    while slug.ends_with('-') {
        slug.pop();
    }
    if slug.is_empty() || !slug.starts_with(|c: char| c.is_ascii_lowercase()) {
        format!("item-{slug}").chars().take(64).collect()
    } else {
        slug
    }
}

fn fresh_item_name(existing: &HashSet<&str>, base: &str) -> String {
    let slug = slugify_name(base);
    if !existing.contains(slug.as_str()) {
        return slug;
    }
    for n in 2..=999 {
        let candidate = format!("{slug}-{n}");
        let candidate: String = candidate.chars().take(64).collect();
        if !existing.contains(candidate.as_str()) {
            return candidate;
        }
    }
    format!("{}-{}", &slug[..slug.len().min(58)], existing.len())
}

/// TS destination rules (`botSecretDestinationSchema` superRefine) for a
/// vault put, where `name` may still be absent for a new item.
fn validate_vault_destination(
    name: Option<&str>,
    origin: &str,
    auth: &BotSecretAuth,
) -> Result<(), RpcError> {
    if is_siteless_auth(auth) {
        if !origin.is_empty() {
            let kind = if matches!(auth, BotSecretAuth::Command) {
                "command variable"
            } else {
                auth.type_str()
            };
            return Err(bad_request(format!(
                "A {kind} has no site; leave origin empty"
            )));
        }
        if matches!(auth, BotSecretAuth::Command) {
            let effective = name.unwrap_or("item");
            let variable = command_variable_name(effective);
            match command_variable_problem(&variable) {
                Some(rakazo_contracts::bots_secrets::CommandVariableProblem::Reserved) => {
                    return Err(bad_request(format!(
                        "${variable} is reserved and cannot be used as a command variable; choose another name"
                    )));
                }
                Some(rakazo_contracts::bots_secrets::CommandVariableProblem::Invalid) => {
                    return Err(bad_request(format!(
                        "${variable} is not a valid environment variable name"
                    )));
                }
                None => {}
            }
        }
        return Ok(());
    }
    if origin.is_empty() {
        return Err(bad_request(
            rakazo_contracts::bots_secrets::BOT_SECRET_ORIGIN_MISSING_MESSAGE,
        ));
    }
    if origin.chars().count() > 2048 || !bot_secret_origin_ok(origin, false) {
        return Err(bad_request(
            "Expected an HTTPS origin without a path, credentials, query, or fragment",
        ));
    }
    if matches!(auth, BotSecretAuth::Login)
        && !origin
            .split_once("://")
            .map(|(scheme, _)| scheme.eq_ignore_ascii_case("https"))
            .unwrap_or(false)
    {
        return Err(bad_request("Website logins require an HTTPS origin"));
    }
    Ok(())
}

/// Canonical stored plaintext per auth type (TS `canonicalSecretValue`
/// seam). Error messages are fixed text so a bad value is never echoed.
fn canonical_value(auth: &BotSecretAuth, value: &str) -> Result<String, RpcError> {
    match auth {
        BotSecretAuth::Card => {
            let card: CardSecretValue =
                decode_card_secret(value).map_err(|_| bad_request("Invalid card value"))?;
            Ok(encode_card_secret(&card))
        }
        BotSecretAuth::Contact => {
            let contact =
                decode_contact_secret(value).map_err(|_| bad_request("Invalid contact value"))?;
            Ok(encode_contact_secret(&contact))
        }
        BotSecretAuth::Login => {
            // Clients send the encoded login JSON; a raw value is kept
            // as-is and reveals back as `{value}` (decode falls back).
            match decode_login_secret(value) {
                Ok(login) => Ok(encode_login_secret(&login)),
                Err(_) => Ok(value.to_owned()),
            }
        }
        _ => Ok(value.to_owned()),
    }
}

/// TS `vaultImportOrigin` (offline port): first HTTPS site in the cell,
/// scheme-less hosts with a dot taken as HTTPS, userinfo never allowed.
fn vault_import_origin(cell: &str) -> Option<String> {
    for part in cell
        .split([',', '\r', '\n'])
        .map(str::trim)
        .filter(|part| !part.is_empty())
    {
        let bare = !part.contains("://");
        let url = if bare {
            format!("https://{part}")
        } else {
            part.to_owned()
        };
        let Some((scheme, authority)) = url.split_once("://") else {
            continue;
        };
        if !scheme.eq_ignore_ascii_case("https") || authority.contains('@') {
            continue;
        }
        let host_port = authority.split(['/', '?', '#']).next().unwrap_or("");
        let (host, port) = match host_port.strip_prefix('[') {
            Some(rest) => {
                let end = rest.find(']')?;
                let after = &rest[end + 1..];
                let port = after.strip_prefix(':').map(str::to_owned);
                (rest[..end].to_owned(), port)
            }
            None => match host_port.split_once(':') {
                Some((host, port)) => (host.to_owned(), Some(port.to_owned())),
                None => (host_port.to_owned(), None),
            },
        };
        let host = host.trim_end_matches('.').to_owned();
        if host.is_empty()
            || rakazo_contracts::bots_secrets::is_cloud_metadata_host(&host)
            || (bare && !host.contains('.'))
        {
            continue;
        }
        return Some(match port.as_deref() {
            Some(port) if !port.is_empty() && port != "443" => format!("https://{host}:{port}"),
            _ if host.contains(':') => format!("https://[{host}]"),
            _ => format!("https://{host}"),
        });
    }
    None
}

// -- group records ---------------------------------------------------------------

#[derive(Debug, Clone)]
struct SeedBot {
    id: String,
    space_id: String,
    name: String,
    color: String,
    avatar_set: Option<String>,
    archived: bool,
}

#[derive(Debug, Clone)]
struct GroupRecord {
    id: String,
    space_id: String,
    name: String,
    pinned: bool,
    section_id: Option<String>,
    archived_at: Option<String>,
    member_bot_ids: Vec<String>,
    thread_id: String,
    preview: String,
    unread: bool,
    created_at: String,
    updated_at: String,
}

struct Inner {
    vault: Vec<VaultItem>,
    bots: Vec<SeedBot>,
    groups: Vec<GroupRecord>,
    sections: Vec<String>,
    confirmed_users: HashSet<String>,
    group_counter: u64,
}

/// Module-scoped seeded store (own store per module, like `rpc_memory2`).
pub struct Vault2Store {
    inner: Mutex<Inner>,
}

impl Vault2Store {
    pub fn new_seeded() -> Self {
        let actor = fixture_actor();
        let scope_key = scope_key_for(&actor, None);
        let mut vault = Vec::new();
        let mut push = |item: VaultItem| vault.push(item);

        let login = LoginSecretValue {
            fields: vec![
                rakazo_contracts::bots_secrets::LoginField {
                    label: "Username".into(),
                    value: "octocat".into(),
                    hidden: false,
                },
                rakazo_contracts::bots_secrets::LoginField {
                    label: "Password".into(),
                    value: "seed-password-do-not-echo".into(),
                    hidden: true,
                },
            ],
            otp: None,
        };
        push(VaultItem {
            scope_key: scope_key.clone(),
            owner_user: FIXTURE_USER.into(),
            space_id: FIXTURE_SPACE.into(),
            name: "github-login".into(),
            origin: "https://github.com".into(),
            auth: BotSecretAuth::Login,
            title: "GitHub".into(),
            note: String::new(),
            policy: VaultPolicy::Allow,
            all_bots: true,
            bot_ids: Vec::new(),
            also_on: Vec::new(),
            sealed: seal_value(
                FIXTURE_SPACE,
                FIXTURE_USER,
                &scope_key,
                "github-login",
                &encode_login_secret(&login),
            ),
            uses: vec![VaultUse {
                at: SEED_TIME.into(),
                bot_name: "Chief".into(),
                site: Some("https://github.com".into()),
                chat: Some(rakazo_contracts::bots_secrets::VaultUseChat {
                    title: "Deploy prep".into(),
                }),
            }],
            created_at: SEED_TIME.into(),
            updated_at: SEED_TIME.into(),
        });
        push(VaultItem {
            scope_key: scope_key.clone(),
            owner_user: FIXTURE_USER.into(),
            space_id: FIXTURE_SPACE.into(),
            name: "deploy-key".into(),
            origin: "https://api.example.com".into(),
            auth: BotSecretAuth::Bearer,
            title: "Deploy key".into(),
            note: String::new(),
            policy: VaultPolicy::Allow,
            all_bots: true,
            bot_ids: Vec::new(),
            also_on: Vec::new(),
            sealed: seal_value(
                FIXTURE_SPACE,
                FIXTURE_USER,
                &scope_key,
                "deploy-key",
                "sk-seed-secret-do-not-echo",
            ),
            uses: Vec::new(),
            created_at: SEED_TIME.into(),
            updated_at: SEED_TIME.into(),
        });
        let card = CardSecretValue {
            number: "4242424242424242".into(),
            exp_month: 12,
            exp_year: 2030,
            cvc: Some("123".into()),
            name: Some("Octo Cat".into()),
            billing: None,
        };
        push(VaultItem {
            scope_key: scope_key.clone(),
            owner_user: FIXTURE_USER.into(),
            space_id: FIXTURE_SPACE.into(),
            name: "work-card".into(),
            origin: String::new(),
            auth: BotSecretAuth::Card,
            title: String::new(),
            note: String::new(),
            policy: VaultPolicy::Allow,
            all_bots: true,
            bot_ids: Vec::new(),
            also_on: Vec::new(),
            sealed: seal_value(
                FIXTURE_SPACE,
                FIXTURE_USER,
                &scope_key,
                "work-card",
                &encode_card_secret(&card),
            ),
            uses: Vec::new(),
            created_at: SEED_TIME.into(),
            updated_at: SEED_TIME.into(),
        });

        let bots = vec![
            SeedBot {
                id: "bot_fixture_chief".into(),
                space_id: FIXTURE_SPACE.into(),
                name: "Chief".into(),
                color: "#2563eb".into(),
                avatar_set: None,
                archived: false,
            },
            SeedBot {
                id: "bot_fixture_helper".into(),
                space_id: FIXTURE_SPACE.into(),
                name: "Helper".into(),
                color: "#16a34a".into(),
                avatar_set: None,
                archived: false,
            },
            SeedBot {
                id: "bot_fixture_writer".into(),
                space_id: FIXTURE_SPACE.into(),
                name: "Writer".into(),
                color: "#9333ea".into(),
                avatar_set: None,
                archived: false,
            },
            SeedBot {
                id: "bot_fixture_reviewer".into(),
                space_id: FIXTURE_SPACE.into(),
                name: "Reviewer".into(),
                color: "#ea580c".into(),
                avatar_set: None,
                archived: false,
            },
            SeedBot {
                id: "bot_fixture_archived".into(),
                space_id: FIXTURE_SPACE.into(),
                name: "Archived Pal".into(),
                color: "#64748b".into(),
                avatar_set: None,
                archived: true,
            },
            SeedBot {
                id: "bot_other_space".into(),
                space_id: "space_other".into(),
                name: "Outsider".into(),
                color: "#64748b".into(),
                avatar_set: None,
                archived: false,
            },
        ];
        let groups = vec![
            GroupRecord {
                id: "group_fixture_1".into(),
                space_id: FIXTURE_SPACE.into(),
                name: "Planning".into(),
                pinned: true,
                section_id: None,
                archived_at: None,
                member_bot_ids: vec!["bot_fixture_chief".into(), "bot_fixture_helper".into()],
                thread_id: "thread_fixture_group_1".into(),
                preview: String::new(),
                unread: false,
                created_at: SEED_TIME.into(),
                updated_at: SEED_TIME.into(),
            },
            GroupRecord {
                id: "group_fixture_archived".into(),
                space_id: FIXTURE_SPACE.into(),
                name: "Old Crew".into(),
                pinned: false,
                section_id: None,
                archived_at: Some(SEED_TIME.into()),
                member_bot_ids: vec!["bot_fixture_chief".into(), "bot_fixture_writer".into()],
                thread_id: "thread_fixture_group_2".into(),
                preview: String::new(),
                unread: false,
                created_at: SEED_TIME.into(),
                updated_at: SEED_TIME.into(),
            },
        ];

        Self {
            inner: Mutex::new(Inner {
                vault,
                bots,
                groups,
                sections: vec!["section_fixture_1".into()],
                confirmed_users: [FIXTURE_USER.to_owned()].into_iter().collect(),
                group_counter: 100,
            }),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn require_identity(
        &self,
        inner: &Inner,
        actor: &rakazo_contracts::ids::Actor,
    ) -> Result<(), RpcError> {
        if inner.confirmed_users.contains(actor.user_id.as_str()) {
            Ok(())
        } else {
            Err(identity_required())
        }
    }

    /// Procedure dispatch over the `{json}` envelope (sibling pattern).
    pub fn dispatch(
        &self,
        actor: &rakazo_contracts::ids::Actor,
        domain: &str,
        procedure: &str,
        input: &Value,
    ) -> Result<Value, RpcError> {
        match domain {
            "vault" => match procedure {
                "list" => self.vault_list(actor, input),
                "bots" => self.vault_bots(actor),
                "put" => self.vault_put(actor, input),
                "reveal" => self.vault_reveal(actor, input),
                "import" => self.vault_import(actor, input),
                "activity" => self.vault_activity(actor, input),
                "remove" => self.vault_remove(actor, input),
                _ => Err(RpcError::not_found(&format!("{domain}/{procedure}"))),
            },
            "groups" => match procedure {
                "create" => self.group_create(actor, input),
                "list" => self.group_list(actor, false),
                "listArchived" => self.group_list(actor, true),
                "get" => self.group_get(actor, input),
                "duplicate" => self.group_duplicate(actor, input),
                "update" => self.group_update(actor, input),
                "archive" => self.group_archive(actor, input),
                "restore" => self.group_restore(actor, input),
                "remove" => self.group_remove(actor, input),
                _ => Err(RpcError::not_found(&format!("{domain}/{procedure}"))),
            },
            _ => Err(RpcError::not_found(&format!("{domain}/{procedure}"))),
        }
    }

    fn to_value<T: serde::Serialize>(value: T) -> Result<Value, RpcError> {
        serde_json::to_value(value).map_err(|err| RpcError {
            code: "INTERNAL_SERVER_ERROR",
            message: format!("output does not serialize: {err}"),
            status: 500,
        })
    }

    // -- vault -------------------------------------------------------------------

    fn vault_list(
        &self,
        actor: &rakazo_contracts::ids::Actor,
        input: &Value,
    ) -> Result<Value, RpcError> {
        let parsed: VaultListInput = if input.is_null() {
            VaultListInput {
                scope: rakazo_contracts::bots_secrets::SettingsScopeInput { scope: None },
                every_space: None,
            }
        } else {
            parse(input, "vault.list")?
        };
        let key = scope_key_for(actor, parsed.scope.scope);
        let inner = self.lock();
        let mut items: Vec<&VaultItem> = inner
            .vault
            .iter()
            .filter(|item| item.scope_key == key)
            .collect();
        items.sort_by(|a, b| a.name.cmp(&b.name));
        let dtos: Vec<BotSecretMetadata> = items.iter().map(|item| vault_dto(item)).collect();
        Self::to_value(dtos)
    }

    fn vault_bots(&self, actor: &rakazo_contracts::ids::Actor) -> Result<Value, RpcError> {
        let inner = self.lock();
        let bots: Vec<VaultBot> = inner
            .bots
            .iter()
            .filter(|bot| bot.space_id == actor.space_id.as_str())
            .map(|bot| VaultBot {
                id: bot.id.clone(),
                name: bot.name.clone(),
                color: bot.color.clone(),
                avatar_set: None,
                space_id: bot.space_id.clone(),
                space_name: "Fixture Space".into(),
                archived: bot.archived,
            })
            .collect();
        Self::to_value(bots)
    }

    fn vault_put(
        &self,
        actor: &rakazo_contracts::ids::Actor,
        input: &Value,
    ) -> Result<Value, RpcError> {
        let parsed: VaultPutInput = parse(input, "vault.put")?;
        let dest = &parsed.destination;
        if let Some(name) = dest.name.as_deref()
            && !is_bot_secret_name(name)
        {
            return Err(bad_request("vault.put destination name is invalid"));
        }
        validate_vault_destination(dest.name.as_deref(), &dest.origin, &dest.auth)?;
        if let Some(value) = parsed.value.as_deref()
            && (value.is_empty() || value.chars().count() > 16_384)
        {
            return Err(bad_request(
                "vault.put value must hold between 1 and 16384 characters",
            ));
        }
        if let Some(also_on) = parsed.also_on.as_deref() {
            for site in also_on {
                if site.chars().count() > 2048 || !bot_secret_origin_ok(site, false) {
                    return Err(bad_request("vault.put alsoOn site is invalid"));
                }
            }
        }
        let title = parsed.title.as_deref().map(str::trim).unwrap_or("");
        if title.chars().count() > 80 {
            return Err(bad_request("vault.put title is too long"));
        }
        let note = parsed.note.as_deref().map(str::trim).unwrap_or("");
        if note.chars().count() > 200 {
            return Err(bad_request("vault.put note is too long"));
        }

        let key = scope_key_for(actor, parsed.scope.scope);
        let mut inner = self.lock();

        // Relabel-only save (TS `relabelVaultItem`): no value, existing name.
        if parsed.value.is_none() {
            let Some(name) = dest.name.as_deref() else {
                return Err(bad_request("A new item needs its value"));
            };
            let Some(item) = inner
                .vault
                .iter_mut()
                .find(|item| item.scope_key == key && item.name == name)
            else {
                return Err(not_found("Credential not found"));
            };
            if parsed.title.is_some() {
                item.title = title.to_owned();
            }
            if parsed.note.is_some() {
                item.note = note.to_owned();
            }
            if let Some(policy) = parsed.policy {
                item.policy = policy;
            }
            apply_bots(item, parsed.all_bots, parsed.bot_ids.as_deref());
            if let Some(also_on) = parsed.also_on.clone() {
                item.also_on = also_on;
            }
            item.updated_at = next_iso(&item.updated_at.clone());
            let dto = vault_dto(item);
            return Self::to_value(dto);
        }

        let value = parsed.value.as_deref().expect("value checked above");
        let stored_plain = canonical_value(&dest.auth, value)?;
        if let Some(name) = dest.name.as_deref() {
            let name = name.to_owned();
            if let Some(item) = inner
                .vault
                .iter_mut()
                .find(|item| item.scope_key == key && item.name == name)
            {
                item.origin = dest.origin.clone();
                item.auth = dest.auth.clone();
                item.sealed = seal_value(
                    actor.space_id.as_str(),
                    actor.user_id.as_str(),
                    &key,
                    &name,
                    &stored_plain,
                );
                if parsed.title.is_some() {
                    item.title = title.to_owned();
                }
                if parsed.note.is_some() {
                    item.note = note.to_owned();
                }
                if let Some(policy) = parsed.policy {
                    item.policy = policy;
                }
                apply_bots(item, parsed.all_bots, parsed.bot_ids.as_deref());
                if let Some(also_on) = parsed.also_on.clone() {
                    item.also_on = also_on;
                }
                item.updated_at = next_iso(&item.updated_at.clone());
                let dto = vault_dto(item);
                return Self::to_value(dto);
            }
        }

        // New item: named from its title (TS `createVaultItem`).
        let count = inner
            .vault
            .iter()
            .filter(|item| item.scope_key == key)
            .count();
        if count >= VAULT_ITEM_LIMIT {
            return Err(conflict("Credential limit reached"));
        }
        let base = if title.is_empty() {
            origin_host(&dest.origin)
                .map(|host| host.strip_prefix("www.").unwrap_or(&host).to_owned())
                .filter(|host| !host.is_empty())
                .unwrap_or_else(|| dest.auth.type_str().to_owned())
        } else {
            title.to_owned()
        };
        let existing: HashSet<&str> = inner
            .vault
            .iter()
            .filter(|item| item.scope_key == key)
            .map(|item| item.name.as_str())
            .collect();
        // An explicit destination name is the new item's name (TS
        // `store(name, false)`); only unnamed items are named from title.
        let name = match dest.name.as_deref() {
            Some(explicit) => explicit.to_owned(),
            None => fresh_item_name(&existing, &base),
        };
        let now = now_iso();
        let mut item = VaultItem {
            scope_key: key.clone(),
            owner_user: actor.user_id.as_str().to_owned(),
            space_id: actor.space_id.as_str().to_owned(),
            name: name.clone(),
            origin: dest.origin.clone(),
            auth: dest.auth.clone(),
            title: title.to_owned(),
            note: note.to_owned(),
            policy: parsed.policy.unwrap_or_default(),
            all_bots: true,
            bot_ids: Vec::new(),
            also_on: parsed.also_on.clone().unwrap_or_default(),
            sealed: seal_value(
                actor.space_id.as_str(),
                actor.user_id.as_str(),
                &key,
                &name,
                &stored_plain,
            ),
            uses: Vec::new(),
            created_at: now.clone(),
            updated_at: now,
        };
        apply_bots(&mut item, parsed.all_bots, parsed.bot_ids.as_deref());
        let dto = vault_dto(&item);
        inner.vault.push(item);
        Self::to_value(dto)
    }

    fn vault_reveal(
        &self,
        actor: &rakazo_contracts::ids::Actor,
        input: &Value,
    ) -> Result<Value, RpcError> {
        let parsed: VaultRevealInput = parse(input, "vault.reveal")?;
        let key = scope_key_for(actor, parsed.scope.scope);
        let inner = self.lock();
        // TS: identity confirmation first, lookup second.
        self.require_identity(&inner, actor)?;
        let Some(item) = inner
            .vault
            .iter()
            .find(|item| item.scope_key == key && item.name == parsed.name)
        else {
            return Err(not_found("Credential not found"));
        };
        let Some(plaintext) = open_value(item) else {
            return Err(conflict("Credential was not saved"));
        };
        let revealed = match item.auth {
            BotSecretAuth::Login => match decode_login_secret(&plaintext) {
                Ok(login) => VaultRevealed::Fields {
                    fields: login
                        .fields
                        .iter()
                        .map(|field| LoginFieldInput {
                            label: field.label.clone(),
                            value: field.value.clone(),
                            hidden: field.hidden,
                        })
                        .collect(),
                    otp: login.otp.clone().filter(|otp| !otp.is_empty()),
                },
                Err(_) => VaultRevealed::Value { value: plaintext },
            },
            BotSecretAuth::Card => match decode_card_secret(&plaintext) {
                Ok(card) => VaultRevealed::Card { card },
                Err(_) => VaultRevealed::Value { value: plaintext },
            },
            _ => VaultRevealed::Value { value: plaintext },
        };
        Self::to_value(revealed)
    }

    fn vault_import(
        &self,
        actor: &rakazo_contracts::ids::Actor,
        input: &Value,
    ) -> Result<Value, RpcError> {
        let parsed: ContractsVaultImportInput = parse(input, "vault.import")?;
        if parsed.rows.is_empty() || parsed.rows.len() > VAULT_IMPORT_BATCH_LIMIT {
            return Err(bad_request(
                "vault.import rows must hold between 1 and 100 logins",
            ));
        }
        let import_scope = parsed.scope.map(|scope| match scope {
            rakazo_contracts::spaces::SettingsScope::Account => SettingsScope::Account,
            rakazo_contracts::spaces::SettingsScope::Space => SettingsScope::Space,
        });
        let key = scope_key_for(actor, import_scope);
        let mut inner = self.lock();
        let mut skipped = none_skipped();
        let mut not_saved: Vec<VaultImportNotSaved> = Vec::new();
        let mut added: i64 = 0;
        let mut full = false;
        let mut seen: HashSet<String> = HashSet::new();
        let skip = |skipped: &mut VaultImportSkipped,
                    not_saved: &mut Vec<VaultImportNotSaved>,
                    index: usize,
                    reason: VaultImportReason| {
            match reason {
                VaultImportReason::NotHttps => skipped.not_https += 1,
                VaultImportReason::NoPassword => skipped.no_password += 1,
                VaultImportReason::Duplicate => skipped.duplicate += 1,
                VaultImportReason::Invalid => skipped.invalid += 1,
                VaultImportReason::Limit => skipped.limit += 1,
            }
            not_saved.push(VaultImportNotSaved {
                index: index as i64,
                reason,
            });
        };

        for (index, row) in parsed.rows.iter().enumerate() {
            let VaultImportRow {
                title,
                origin,
                username,
                password,
            } = row;
            let Some(site) = vault_import_origin(origin) else {
                skip(
                    &mut skipped,
                    &mut not_saved,
                    index,
                    VaultImportReason::NotHttps,
                );
                continue;
            };
            if password.is_empty() {
                skip(
                    &mut skipped,
                    &mut not_saved,
                    index,
                    VaultImportReason::NoPassword,
                );
                continue;
            }
            if full {
                skip(
                    &mut skipped,
                    &mut not_saved,
                    index,
                    VaultImportReason::Limit,
                );
                continue;
            }
            let login_key = format!("{site}\n{}", username.trim());
            let duplicate = seen.contains(&login_key)
                || inner.vault.iter().any(|item| {
                    item.scope_key == key
                        && matches!(item.auth, BotSecretAuth::Login)
                        && (item.origin == site || item.also_on.iter().any(|site_| site_ == &site))
                        && item_preview(item)
                            .and_then(|preview| preview.username)
                            .map(|name| name.trim() == username.trim())
                            .unwrap_or(false)
                });
            if duplicate {
                skip(
                    &mut skipped,
                    &mut not_saved,
                    index,
                    VaultImportReason::Duplicate,
                );
                continue;
            }
            if title.chars().count() > 80
                || origin.chars().count() > 2048
                || username.chars().count() > 4096
                || password.chars().count() > 4096
            {
                skip(
                    &mut skipped,
                    &mut not_saved,
                    index,
                    VaultImportReason::Invalid,
                );
                continue;
            }
            let count = inner
                .vault
                .iter()
                .filter(|item| item.scope_key == key)
                .count();
            if count >= VAULT_ITEM_LIMIT {
                full = true;
                skip(
                    &mut skipped,
                    &mut not_saved,
                    index,
                    VaultImportReason::Limit,
                );
                continue;
            }
            let mut fields = Vec::new();
            if !username.trim().is_empty() {
                fields.push(rakazo_contracts::bots_secrets::LoginField {
                    label: "Username".into(),
                    value: username.clone(),
                    hidden: false,
                });
            }
            fields.push(rakazo_contracts::bots_secrets::LoginField {
                label: "Password".into(),
                value: password.clone(),
                hidden: true,
            });
            let login = LoginSecretValue { fields, otp: None };
            let plaintext = encode_login_secret(&login);
            if plaintext.len() > 16_384 {
                skip(
                    &mut skipped,
                    &mut not_saved,
                    index,
                    VaultImportReason::Invalid,
                );
                continue;
            }
            let base = {
                let trimmed = title.trim();
                if trimmed.is_empty() {
                    origin_host(&site)
                        .map(|host| host.strip_prefix("www.").unwrap_or(&host).to_owned())
                        .unwrap_or_else(|| "login".into())
                } else {
                    trimmed.to_owned()
                }
            };
            let existing: HashSet<&str> = inner
                .vault
                .iter()
                .filter(|item| item.scope_key == key)
                .map(|item| item.name.as_str())
                .collect();
            let name = fresh_item_name(&existing, &base);
            let now = now_iso();
            inner.vault.push(VaultItem {
                scope_key: key.clone(),
                owner_user: actor.user_id.as_str().to_owned(),
                space_id: actor.space_id.as_str().to_owned(),
                name: name.clone(),
                origin: site.clone(),
                auth: BotSecretAuth::Login,
                title: title.trim().to_owned(),
                note: String::new(),
                policy: VaultPolicy::Allow,
                all_bots: true,
                bot_ids: Vec::new(),
                also_on: Vec::new(),
                sealed: seal_value(
                    actor.space_id.as_str(),
                    actor.user_id.as_str(),
                    &key,
                    &name,
                    &plaintext,
                ),
                uses: Vec::new(),
                created_at: now.clone(),
                updated_at: now,
            });
            seen.insert(login_key);
            added += 1;
        }
        Self::to_value(VaultImportResult {
            added,
            skipped,
            not_saved,
        })
    }

    fn vault_activity(
        &self,
        actor: &rakazo_contracts::ids::Actor,
        input: &Value,
    ) -> Result<Value, RpcError> {
        let parsed: VaultNameScopeInput = parse(input, "vault.activity")?;
        let key = scope_key_for(actor, parsed.scope.scope);
        let inner = self.lock();
        let Some(item) = inner
            .vault
            .iter()
            .find(|item| item.scope_key == key && item.name == parsed.name)
        else {
            return Err(not_found("Credential not found"));
        };
        let uses: Vec<VaultUse> = item.uses.iter().take(20).cloned().collect();
        Self::to_value(uses)
    }

    fn vault_remove(
        &self,
        actor: &rakazo_contracts::ids::Actor,
        input: &Value,
    ) -> Result<Value, RpcError> {
        let parsed: VaultNameScopeInput = parse(input, "vault.remove")?;
        let key = scope_key_for(actor, parsed.scope.scope);
        let mut inner = self.lock();
        let before = inner.vault.len();
        inner
            .vault
            .retain(|item| !(item.scope_key == key && item.name == parsed.name));
        let removed = inner.vault.len() != before;
        Self::to_value(VaultRemoveOutput { ok: true, removed })
    }

    // -- groups ------------------------------------------------------------------

    fn group_dto(inner: &Inner, record: &GroupRecord, include_archived_bots: bool) -> Group {
        let members: Vec<GroupMember> = record
            .member_bot_ids
            .iter()
            .filter_map(|bot_id| inner.bots.iter().find(|bot| &bot.id == bot_id))
            .filter(|bot| include_archived_bots || !bot.archived)
            .map(|bot| GroupMember {
                bot_id: id_of(&bot.id),
                name: bot.name.clone(),
                color: bot.color.clone(),
                avatar_set: bot.avatar_set.clone(),
                status: Some("idle".into()),
            })
            .collect();
        Group {
            id: id_of(&record.id),
            space_id: id_of(&record.space_id),
            name: record.name.clone(),
            pinned: record.pinned,
            section_id: record.section_id.as_deref().map(id_of),
            archived_at: record.archived_at.clone(),
            members,
            thread_id: id_of(&record.thread_id),
            preview: record.preview.clone(),
            unread: record.unread,
            snoozed_until: None,
            updated_at: record.updated_at.clone(),
            created_at: record.created_at.clone(),
        }
    }

    fn active_member_count(inner: &Inner, record: &GroupRecord) -> usize {
        record
            .member_bot_ids
            .iter()
            .filter(|bot_id| {
                inner
                    .bots
                    .iter()
                    .any(|bot| &bot.id == *bot_id && !bot.archived)
            })
            .count()
    }

    fn validate_group_name(name: &str) -> Result<String, RpcError> {
        let trimmed = name.trim();
        if trimmed.is_empty() || trimmed.chars().count() > GROUP_NAME_MAX_LENGTH {
            return Err(bad_request(format!(
                "groups name must hold between 1 and {GROUP_NAME_MAX_LENGTH} characters"
            )));
        }
        Ok(trimmed.to_owned())
    }

    fn validate_group_bot_ids(bot_ids: &[String]) -> Result<(), RpcError> {
        if bot_ids.len() < GROUP_MEMBER_MIN || bot_ids.len() > GROUP_MEMBER_MAX {
            return Err(bad_request(format!(
                "groups require {GROUP_MEMBER_MIN} to {GROUP_MEMBER_MAX} distinct bots"
            )));
        }
        let unique: HashSet<&String> = bot_ids.iter().collect();
        if unique.len() != bot_ids.len() {
            return Err(bad_request("groups require distinct bots"));
        }
        Ok(())
    }

    /// TS `assertSpaceBots`: every bot active in the actor's space.
    fn assert_space_bots(
        inner: &Inner,
        space_id: &str,
        bot_ids: &[String],
    ) -> Result<Vec<String>, RpcError> {
        for bot_id in bot_ids {
            let found = inner
                .bots
                .iter()
                .any(|bot| bot.id == *bot_id && bot.space_id == space_id && !bot.archived);
            if !found {
                return Err(not_found("Resource not found"));
            }
        }
        Ok(bot_ids.to_vec())
    }

    fn find_group<'a>(inner: &'a Inner, space_id: &str, group_id: &str) -> Option<&'a GroupRecord> {
        inner
            .groups
            .iter()
            .find(|group| group.space_id == space_id && group.id == group_id)
    }

    fn group_create(
        &self,
        actor: &rakazo_contracts::ids::Actor,
        input: &Value,
    ) -> Result<Value, RpcError> {
        let parsed: CreateGroupInput = parse(input, "groups.create")?;
        let name = Self::validate_group_name(&parsed.name)?;
        let bot_ids: Vec<String> = parsed
            .bot_ids
            .iter()
            .map(|id| id.as_str().to_owned())
            .collect();
        Self::validate_group_bot_ids(&bot_ids)?;
        let mut inner = self.lock();
        let members = Self::assert_space_bots(&inner, actor.space_id.as_str(), &bot_ids)?;
        inner.group_counter += 1;
        let id = format!("group_seeded_{}", inner.group_counter);
        let now = now_iso();
        let record = GroupRecord {
            id: id.clone(),
            space_id: actor.space_id.as_str().to_owned(),
            name,
            pinned: false,
            section_id: None,
            archived_at: None,
            member_bot_ids: members,
            thread_id: format!("thread_{id}"),
            preview: String::new(),
            unread: false,
            created_at: now.clone(),
            updated_at: now,
        };
        let dto = Self::group_dto(&inner, &record, false);
        inner.groups.push(record);
        Self::to_value(dto)
    }

    fn group_list(
        &self,
        actor: &rakazo_contracts::ids::Actor,
        archived: bool,
    ) -> Result<Value, RpcError> {
        let inner = self.lock();
        let mut records: Vec<&GroupRecord> = inner
            .groups
            .iter()
            .filter(|group| group.space_id == actor.space_id.as_str())
            .filter(|group| {
                if archived {
                    group.archived_at.is_some()
                        || Self::active_member_count(&inner, group) < GROUP_MEMBER_MIN
                } else {
                    group.archived_at.is_none()
                        && Self::active_member_count(&inner, group) >= GROUP_MEMBER_MIN
                }
            })
            .collect();
        records.sort_by(|a, b| {
            b.pinned
                .cmp(&a.pinned)
                .then_with(|| b.updated_at.cmp(&a.updated_at))
                .then_with(|| a.id.cmp(&b.id))
        });
        let dtos: Vec<Group> = records
            .iter()
            .map(|record| Self::group_dto(&inner, record, archived))
            .collect();
        Self::to_value(dtos)
    }

    fn group_get(
        &self,
        actor: &rakazo_contracts::ids::Actor,
        input: &Value,
    ) -> Result<Value, RpcError> {
        let parsed: GroupIdInput = parse(input, "groups.get")?;
        let inner = self.lock();
        let Some(record) =
            Self::find_group(&inner, actor.space_id.as_str(), parsed.group_id.as_str())
        else {
            return Err(not_found("Resource not found"));
        };
        if record.archived_at.is_some()
            || Self::active_member_count(&inner, record) < GROUP_MEMBER_MIN
        {
            return Err(not_found("Resource not found"));
        }
        let dto = Self::group_dto(&inner, record, false);
        Self::to_value(GroupDetail {
            group: dto,
            messages: Some(Vec::new()),
        })
    }

    fn group_duplicate(
        &self,
        actor: &rakazo_contracts::ids::Actor,
        input: &Value,
    ) -> Result<Value, RpcError> {
        let parsed: GroupIdInput = parse(input, "groups.duplicate")?;
        let mut inner = self.lock();
        let Some(source) =
            Self::find_group(&inner, actor.space_id.as_str(), parsed.group_id.as_str()).cloned()
        else {
            return Err(not_found("Resource not found"));
        };
        if source.archived_at.is_some()
            || Self::active_member_count(&inner, &source) < GROUP_MEMBER_MIN
        {
            return Err(not_found("Resource not found"));
        }
        let label: String = source.name.trim().chars().take(75).collect();
        let dup_name = format!("{label} copy");
        let members =
            Self::assert_space_bots(&inner, actor.space_id.as_str(), &source.member_bot_ids)?;
        inner.group_counter += 1;
        let id = format!("group_seeded_{}", inner.group_counter);
        let now = now_iso();
        let record = GroupRecord {
            id: id.clone(),
            space_id: actor.space_id.as_str().to_owned(),
            name: dup_name,
            pinned: false,
            section_id: None,
            archived_at: None,
            member_bot_ids: members,
            thread_id: format!("thread_{id}"),
            preview: source.preview,
            unread: false,
            created_at: now.clone(),
            updated_at: now,
        };
        let dto = Self::group_dto(&inner, &record, false);
        inner.groups.push(record);
        Self::to_value(dto)
    }

    fn group_update(
        &self,
        actor: &rakazo_contracts::ids::Actor,
        input: &Value,
    ) -> Result<Value, RpcError> {
        let parsed: UpdateGroupInput = parse(input, "groups.update")?;
        let space_id = actor.space_id.as_str().to_owned();
        let group_id = parsed.group_id.as_str().to_owned();
        let new_name = match parsed.name.as_deref() {
            Some(name) => Some(Self::validate_group_name(name)?),
            None => None,
        };
        let new_bot_ids: Option<Vec<String>> = match parsed.bot_ids.as_deref() {
            Some(ids) => {
                let ids: Vec<String> = ids.iter().map(|id| id.as_str().to_owned()).collect();
                Self::validate_group_bot_ids(&ids)?;
                Some(ids)
            }
            None => None,
        };
        let mut inner = self.lock();
        if let Some(members) = new_bot_ids.as_deref() {
            Self::assert_space_bots(&inner, &space_id, members)?;
        }
        {
            let Some(record) = Self::find_group(&inner, &space_id, &group_id) else {
                return Err(not_found("Resource not found"));
            };
            if record.archived_at.is_some() {
                return Err(not_found("Resource not found"));
            }
            if let Some(expected) = parsed.expected_bot_ids.as_deref() {
                let expected: HashSet<String> =
                    expected.iter().map(|id| id.as_str().to_owned()).collect();
                let active: HashSet<String> = record
                    .member_bot_ids
                    .iter()
                    .filter(|bot_id| {
                        inner
                            .bots
                            .iter()
                            .any(|bot| &bot.id == *bot_id && !bot.archived)
                    })
                    .cloned()
                    .collect();
                if expected != active {
                    return Err(not_found("Group members changed. Refresh and try again."));
                }
            }
            if new_bot_ids.is_none() && Self::active_member_count(&inner, record) < GROUP_MEMBER_MIN
            {
                return Err(not_found("Resource not found"));
            }
            if let Some(Some(section_id)) = parsed.section_id.as_ref()
                && !inner.sections.iter().any(|s| s == section_id.as_str())
            {
                return Err(not_found("Resource not found"));
            }
        }
        let updated = {
            let Some(record) = inner
                .groups
                .iter_mut()
                .find(|group| group.space_id == space_id && group.id == group_id)
            else {
                return Err(not_found("Resource not found"));
            };
            if let Some(name) = new_name {
                record.name = name;
            }
            if let Some(ids) = new_bot_ids {
                record.member_bot_ids = ids;
            }
            if let Some(pinned) = parsed.pinned {
                record.pinned = pinned;
            }
            if let Some(section) = parsed.section_id.as_ref() {
                record.section_id = section.as_ref().map(|id| id.as_str().to_owned());
            }
            record.updated_at = next_iso(&record.updated_at.clone());
            record.clone()
        };
        let dto = Self::group_dto(&inner, &updated, false);
        Self::to_value(dto)
    }

    fn group_archive(
        &self,
        actor: &rakazo_contracts::ids::Actor,
        input: &Value,
    ) -> Result<Value, RpcError> {
        let parsed: GroupIdInput = parse(input, "groups.archive")?;
        let mut inner = self.lock();
        let Some(record) = inner.groups.iter_mut().find(|group| {
            group.space_id == actor.space_id.as_str() && group.id == parsed.group_id.as_str()
        }) else {
            return Err(not_found("Resource not found"));
        };
        if record.archived_at.is_none() {
            record.archived_at = Some(now_iso());
            record.pinned = false;
            record.updated_at = next_iso(&record.updated_at.clone());
        }
        Self::to_value(OkOutput { ok: true })
    }

    fn group_restore(
        &self,
        actor: &rakazo_contracts::ids::Actor,
        input: &Value,
    ) -> Result<Value, RpcError> {
        let parsed: GroupIdInput = parse(input, "groups.restore")?;
        let mut inner = self.lock();
        let Some(record) = inner.groups.iter_mut().find(|group| {
            group.space_id == actor.space_id.as_str() && group.id == parsed.group_id.as_str()
        }) else {
            return Err(not_found("Resource not found"));
        };
        let member_ids = record.member_bot_ids.clone();
        record.archived_at = None;
        record.updated_at = next_iso(&record.updated_at.clone());
        for bot in inner.bots.iter_mut() {
            if member_ids.contains(&bot.id) {
                bot.archived = false;
            }
        }
        Self::to_value(OkOutput { ok: true })
    }

    fn group_remove(
        &self,
        actor: &rakazo_contracts::ids::Actor,
        input: &Value,
    ) -> Result<Value, RpcError> {
        let parsed: GroupIdInput = parse(input, "groups.remove")?;
        let mut inner = self.lock();
        let before = inner.groups.len();
        inner.groups.retain(|group| {
            !(group.space_id == actor.space_id.as_str() && group.id == parsed.group_id.as_str())
        });
        if inner.groups.len() == before {
            return Err(not_found("Resource not found"));
        }
        Self::to_value(OkOutput { ok: true })
    }
}

/// TS `saveItemBots` choice update: both fields omitted keeps the choice.
fn apply_bots(item: &mut VaultItem, all_bots: Option<bool>, bot_ids: Option<&[String]>) {
    if all_bots == Some(true) {
        item.all_bots = true;
        item.bot_ids = Vec::new();
    } else if let Some(ids) = bot_ids {
        item.all_bots = false;
        item.bot_ids = ids.to_vec();
    } else if all_bots == Some(false) {
        item.all_bots = false;
    }
}

// -- HTTP wiring --------------------------------------------------------------

/// Axum state for the vault/groups router.
#[derive(Clone)]
pub struct Vault2State {
    pub store: Arc<Vault2Store>,
}

/// Router with a freshly seeded store (unguarded legacy mount; fixture actor).
pub fn router() -> Router {
    router_with_store(Arc::new(Vault2Store::new_seeded()))
}

/// Router over a caller-supplied store.
pub fn router_with_store(store: Arc<Vault2Store>) -> Router {
    build_router(store, None, true, true)
}

/// Router with the `signedIn` guard layered over these procedures.
pub fn router_with_guard(store: Arc<Vault2Store>, guard: SignedInGuard) -> Router {
    build_router(store, Some(guard), true, true)
}

/// Router without the group routes: in Postgres mode the
/// groups mount serves its procedures over the real
/// tables (ORG-10), so the seeded group routes must not
/// shadow them.
pub fn router_without_groups() -> Router {
    build_router(Arc::new(Vault2Store::new_seeded()), None, false, true)
}

/// Router without the group routes and without the
/// four core vault procedures: in Postgres mode the
/// vault mount serves those over the real tables
/// (ORG-16), so the seeded routes must not shadow them.
pub fn router_without_groups_and_core_vault() -> Router {
    build_router(Arc::new(Vault2Store::new_seeded()), None, false, false)
}

fn build_router(
    store: Arc<Vault2Store>,
    guard: Option<SignedInGuard>,
    include_groups: bool,
    include_core_vault: bool,
) -> Router {
    let mut router = Router::new();
    let procedures: &[&str] = if include_core_vault {
        &["list", "bots", "put", "reveal", "import", "activity", "remove"]
    } else {
        &["reveal", "import", "activity"]
    };
    for procedure in procedures {
        let path = format!("/rpc/vault/{procedure}");
        router = router.route(&path, procedure_route("vault", procedure));
    }
    if include_groups {
        for procedure in [
            "create",
            "list",
            "listArchived",
            "get",
            "duplicate",
            "update",
            "archive",
            "restore",
            "remove",
        ] {
            let path = format!("/rpc/groups/{procedure}");
            router = router.route(&path, procedure_route("groups", procedure));
        }
    }
    let router = router.with_state(Vault2State { store });
    match guard {
        Some(guard) => router.layer(middleware::from_fn_with_state(guard, signed_in_guard)),
        None => router,
    }
}

/// One static procedure route. Static segments win over the generic
/// `/rpc/{domain}/{procedure}` route in rpc.rs (matchit priority).
fn procedure_route(domain: &'static str, procedure: &'static str) -> MethodRouter<Vault2State> {
    post(
        move |State(state): State<Vault2State>,
              actor: Option<Extension<ActorContext>>,
              body: Bytes| async move {
            let actor = actor
                .map(|Extension(ctx)| ctx.actor)
                .unwrap_or_else(fixture_actor);
            handle_envelope(&state.store, &actor, domain, procedure, body)
        },
    )
}

fn handle_envelope(
    store: &Arc<Vault2Store>,
    actor: &rakazo_contracts::ids::Actor,
    domain: &str,
    procedure: &str,
    body: Bytes,
) -> Response {
    let input: Value = if body.is_empty() {
        Value::Null
    } else {
        match serde_json::from_slice::<Value>(&body) {
            Ok(value) => value.get("json").cloned().unwrap_or(value),
            Err(err) => {
                return error_response(RpcError::bad_request(format!(
                    "Request body is not valid JSON: {err}"
                )));
            }
        }
    };
    match store.dispatch(actor, domain, procedure, &input) {
        Ok(output) => Json(json!({ "json": output })).into_response(),
        Err(err) => error_response(err),
    }
}

fn error_response(err: RpcError) -> Response {
    let status = StatusCode::from_u16(err.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (
        status,
        Json(json!({
            "code": err.code,
            "message": err.message,
            "status": err.status,
        })),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    fn actor(user: &str, space: &str) -> rakazo_contracts::ids::Actor {
        rakazo_contracts::ids::Actor {
            user_id: id_of(user),
            space_id: id_of(space),
            email: format!("{user}@example.com"),
            is_deployment_owner: false,
        }
    }

    fn fixture() -> rakazo_contracts::ids::Actor {
        actor(FIXTURE_USER, FIXTURE_SPACE)
    }

    fn call(
        store: &Vault2Store,
        who: &rakazo_contracts::ids::Actor,
        domain: &str,
        procedure: &str,
        input: Value,
    ) -> Value {
        store
            .dispatch(who, domain, procedure, &input)
            .expect("procedure succeeds")
    }

    fn call_err(
        store: &Vault2Store,
        who: &rakazo_contracts::ids::Actor,
        domain: &str,
        procedure: &str,
        input: Value,
    ) -> RpcError {
        store
            .dispatch(who, domain, procedure, &input)
            .expect_err("procedure fails")
    }

    fn seeded_login_value(username: &str, password: &str) -> String {
        encode_login_secret(&LoginSecretValue {
            fields: vec![
                rakazo_contracts::bots_secrets::LoginField {
                    label: "Username".into(),
                    value: username.into(),
                    hidden: false,
                },
                rakazo_contracts::bots_secrets::LoginField {
                    label: "Password".into(),
                    value: password.into(),
                    hidden: true,
                },
            ],
            otp: None,
        })
    }

    #[test]
    fn vault_list_seeded_never_echoes_secrets() {
        let store = Vault2Store::new_seeded();
        let out = call(&store, &fixture(), "vault", "list", json!({}));
        let text = out.to_string();
        assert!(!text.contains("seed-password-do-not-echo"), "{text}");
        assert!(!text.contains("sk-seed-secret-do-not-echo"), "{text}");
        assert!(!text.contains("4242424242424242"), "{text}");
        let names: Vec<&str> = out
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, vec!["deploy-key", "github-login", "work-card"]);
        let login = out
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["name"] == "github-login")
            .unwrap();
        assert_eq!(login["preview"]["username"], "octocat");
        let card = out
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["name"] == "work-card")
            .unwrap();
        assert_eq!(card["preview"]["card"]["last4"], "4242");
        assert_eq!(card["title"], "Visa ·· 4242");
        // Null input (void-ish clients) also works.
        let out = call(&store, &fixture(), "vault", "list", Value::Null);
        assert_eq!(out.as_array().unwrap().len(), 3);
    }

    #[test]
    fn vault_put_stores_sealed_and_never_echoes() {
        let store = Vault2Store::new_seeded();
        let secret = "sk-live-secret-12345";
        let out = call(
            &store,
            &fixture(),
            "vault",
            "put",
            json!({
                "destination": {"origin": "https://api.example.com", "auth": {"type": "bearer"}},
                "value": secret,
                "title": "Live Key"
            }),
        );
        assert!(!out.to_string().contains(secret), "{out}");
        assert_eq!(out["name"], "live-key");
        assert_eq!(out["title"], "Live Key");
        let inner = store.lock();
        let item = inner
            .vault
            .iter()
            .find(|item| item.name == "live-key")
            .expect("stored");
        assert!(item.sealed.starts_with("rkz1:"), "{}", item.sealed);
        assert!(!item.sealed.contains(secret));
        drop(inner);
        // Reveal (confirmed fixture) is the one TS path that opens it.
        let revealed = call(
            &store,
            &fixture(),
            "vault",
            "reveal",
            json!({"name": "live-key"}),
        );
        assert_eq!(revealed["value"], secret);
    }

    #[test]
    fn vault_put_relabel_and_errors() {
        let store = Vault2Store::new_seeded();
        // New item without value.
        let err = call_err(
            &store,
            &fixture(),
            "vault",
            "put",
            json!({"destination": {"origin": "https://x.example.com", "auth": {"type": "bearer"}}}),
        );
        assert_eq!(err.code, "BAD_REQUEST");
        assert_eq!(err.message, "A new item needs its value");
        // Relabel missing item.
        let err = call_err(
            &store,
            &fixture(),
            "vault",
            "put",
            json!({
                "destination": {"name": "nope", "origin": "https://github.com", "auth": {"type": "login"}},
                "title": "Nope"
            }),
        );
        assert_eq!(err.code, "NOT_FOUND");
        // Relabel seeded item: title changes, value kept.
        let out = call(
            &store,
            &fixture(),
            "vault",
            "put",
            json!({
                "destination": {"name": "github-login", "origin": "https://github.com", "auth": {"type": "login"}},
                "title": "GitHub Work",
                "policy": "ask",
                "botIds": ["bot_fixture_chief"]
            }),
        );
        assert_eq!(out["title"], "GitHub Work");
        assert_eq!(out["policy"], "ask");
        assert_eq!(out["allBots"], false);
        assert_eq!(out["botIds"], json!(["bot_fixture_chief"]));
        let revealed = call(
            &store,
            &fixture(),
            "vault",
            "reveal",
            json!({"name": "github-login"}),
        );
        assert_eq!(revealed["fields"][0]["value"], "octocat");
        assert_eq!(revealed["fields"][1]["value"], "seed-password-do-not-echo");
    }

    #[test]
    fn vault_put_destination_rules() {
        let store = Vault2Store::new_seeded();
        // Siteless auth with a site.
        let err = call_err(
            &store,
            &fixture(),
            "vault",
            "put",
            json!({
                "destination": {"name": "my-card", "origin": "https://x.example.com", "auth": {"type": "card"}},
                "value": "{}"
            }),
        );
        assert_eq!(err.code, "BAD_REQUEST");
        // Login over plain HTTP.
        let err = call_err(
            &store,
            &fixture(),
            "vault",
            "put",
            json!({
                "destination": {"origin": "http://bank.example.com", "auth": {"type": "login"}},
                "value": seeded_login_value("u", "p")
            }),
        );
        assert_eq!(err.code, "BAD_REQUEST");
        // Reserved command variable name.
        let err = call_err(
            &store,
            &fixture(),
            "vault",
            "put",
            json!({
                "destination": {"name": "path", "auth": {"type": "command"}},
                "value": "/evil"
            }),
        );
        assert_eq!(err.code, "BAD_REQUEST");
        assert!(err.message.contains("reserved"), "{}", err.message);
        // Bad card value: fixed message, never echoes the number.
        let err = call_err(
            &store,
            &fixture(),
            "vault",
            "put",
            json!({
                "destination": {"name": "bad-card", "auth": {"type": "card"}},
                "value": "{\"number\":\"1234\",\"expMonth\":13,\"expYear\":2030}"
            }),
        );
        assert_eq!(err.code, "BAD_REQUEST");
        assert!(!err.message.contains("1234"));
    }

    #[test]
    fn vault_reveal_requires_identity_confirmation() {
        let store = Vault2Store::new_seeded();
        let stranger = actor("user_stranger", FIXTURE_SPACE);
        let err = call_err(
            &store,
            &stranger,
            "vault",
            "reveal",
            json!({"name": "deploy-key"}),
        );
        assert_eq!(err.code, "IDENTITY_CONFIRMATION_REQUIRED");
        assert_eq!(err.status, 403);
        // Confirmed fixture revealing a missing item is a typed 404.
        let err = call_err(
            &store,
            &fixture(),
            "vault",
            "reveal",
            json!({"name": "nope"}),
        );
        assert_eq!(err.code, "NOT_FOUND");
        assert_eq!(err.message, "Credential not found");
    }

    #[test]
    fn vault_import_counts_and_never_echoes() {
        let store = Vault2Store::new_seeded();
        let out = call(
            &store,
            &fixture(),
            "vault",
            "import",
            json!({
                "rows": [
                    {"title": "Bank", "origin": "https://bank.example.com", "username": "alice", "password": "bank-pass-secret"},
                    {"title": "Plain", "origin": "http://plain.example.com", "username": "bob", "password": "pw2"},
                    {"title": "Empty", "origin": "https://empty.example.com", "username": "carol", "password": ""},
                    {"title": "Dup", "origin": "https://github.com", "username": "octocat", "password": "whatever"},
                    {"title": "Bank Again", "origin": "bank.example.com", "username": "alice", "password": "bank-pass-secret"}
                ]
            }),
        );
        assert!(!out.to_string().contains("bank-pass-secret"), "{out}");
        assert_eq!(out["added"], 1);
        assert_eq!(out["skipped"]["notHttps"], 1);
        assert_eq!(out["skipped"]["noPassword"], 1);
        assert_eq!(out["skipped"]["duplicate"], 2);
        let not_saved: Vec<(i64, &str)> = out["notSaved"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| {
                (
                    entry["index"].as_i64().unwrap(),
                    entry["reason"].as_str().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            not_saved,
            vec![
                (1, "notHttps"),
                (2, "noPassword"),
                (3, "duplicate"),
                (4, "duplicate")
            ]
        );
        let list = call(&store, &fixture(), "vault", "list", json!({}));
        let names: Vec<&str> = list
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["name"].as_str().unwrap())
            .collect();
        assert!(names.contains(&"bank"), "{names:?}");
    }

    #[test]
    fn vault_activity_and_remove() {
        let store = Vault2Store::new_seeded();
        let out = call(
            &store,
            &fixture(),
            "vault",
            "activity",
            json!({"name": "github-login"}),
        );
        assert_eq!(out.as_array().unwrap().len(), 1);
        assert_eq!(out[0]["botName"], "Chief");
        let err = call_err(
            &store,
            &fixture(),
            "vault",
            "activity",
            json!({"name": "nope"}),
        );
        assert_eq!(err.code, "NOT_FOUND");

        let out = call(
            &store,
            &fixture(),
            "vault",
            "remove",
            json!({"name": "deploy-key"}),
        );
        assert_eq!(out, json!({"ok": true, "removed": true}));
        let out = call(
            &store,
            &fixture(),
            "vault",
            "remove",
            json!({"name": "deploy-key"}),
        );
        assert_eq!(out, json!({"ok": true, "removed": false}));
    }

    #[test]
    fn vault_bots_lists_space_bots() {
        let store = Vault2Store::new_seeded();
        let out = call(&store, &fixture(), "vault", "bots", Value::Null);
        let bots = out.as_array().unwrap();
        assert!(bots.iter().any(|bot| bot["id"] == "bot_fixture_chief"));
        assert!(bots.iter().all(|bot| bot["spaceId"] == FIXTURE_SPACE));
        assert!(!bots.iter().any(|bot| bot["id"] == "bot_other_space"));
    }

    #[test]
    fn vault_scope_separates_account_and_space() {
        let store = Vault2Store::new_seeded();
        call(
            &store,
            &fixture(),
            "vault",
            "put",
            json!({
                "scope": "space",
                "destination": {"name": "space-only", "origin": "https://space.example.com", "auth": {"type": "bearer"}},
                "value": "space-secret"
            }),
        );
        let account = call(&store, &fixture(), "vault", "list", json!({}));
        assert!(!account.to_string().contains("space-only"));
        let space = call(
            &store,
            &fixture(),
            "vault",
            "list",
            json!({"scope": "space"}),
        );
        assert!(space.to_string().contains("space-only"));
        assert!(!space.to_string().contains("space-secret"));
    }

    #[test]
    fn groups_create_bounds_and_membership() {
        let store = Vault2Store::new_seeded();
        // Too few (1) and too many (11).
        let err = call_err(
            &store,
            &fixture(),
            "groups",
            "create",
            json!({"name": "Solo", "botIds": ["bot_fixture_chief"]}),
        );
        assert_eq!(err.code, "BAD_REQUEST");
        let eleven: Vec<String> = (0..11).map(|n| format!("bot_{n}")).collect();
        let err = call_err(
            &store,
            &fixture(),
            "groups",
            "create",
            json!({"name": "Many", "botIds": eleven}),
        );
        assert_eq!(err.code, "BAD_REQUEST");
        // Duplicates within bounds.
        let err = call_err(
            &store,
            &fixture(),
            "groups",
            "create",
            json!({"name": "Dup", "botIds": ["bot_fixture_chief", "bot_fixture_chief"]}),
        );
        assert_eq!(err.code, "BAD_REQUEST");
        // Blank name.
        let err = call_err(
            &store,
            &fixture(),
            "groups",
            "create",
            json!({"name": "  ", "botIds": ["bot_fixture_chief", "bot_fixture_helper"]}),
        );
        assert_eq!(err.code, "BAD_REQUEST");
        // Unknown, archived, and other-space bots are typed 404s.
        for bad in ["bot_missing", "bot_fixture_archived", "bot_other_space"] {
            let err = call_err(
                &store,
                &fixture(),
                "groups",
                "create",
                json!({"name": "Bad", "botIds": ["bot_fixture_chief", bad]}),
            );
            assert_eq!(err.code, "NOT_FOUND", "{bad}");
        }
        // Happy path preserves pick order.
        let out = call(
            &store,
            &fixture(),
            "groups",
            "create",
            json!({"name": "Research", "botIds": ["bot_fixture_writer", "bot_fixture_chief", "bot_fixture_reviewer"]}),
        );
        assert_eq!(out["name"], "Research");
        let member_ids: Vec<&str> = out["members"]
            .as_array()
            .unwrap()
            .iter()
            .map(|member| member["botId"].as_str().unwrap())
            .collect();
        assert_eq!(
            member_ids,
            vec![
                "bot_fixture_writer",
                "bot_fixture_chief",
                "bot_fixture_reviewer"
            ]
        );
        assert_eq!(out["archivedAt"], Value::Null);
    }

    #[test]
    fn groups_list_get_duplicate_update() {
        let store = Vault2Store::new_seeded();
        let list = call(&store, &fixture(), "groups", "list", Value::Null);
        let names: Vec<&str> = list
            .as_array()
            .unwrap()
            .iter()
            .map(|group| group["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, vec!["Planning"]);
        let archived = call(&store, &fixture(), "groups", "listArchived", Value::Null);
        let names: Vec<&str> = archived
            .as_array()
            .unwrap()
            .iter()
            .map(|group| group["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, vec!["Old Crew"]);

        let detail = call(
            &store,
            &fixture(),
            "groups",
            "get",
            json!({"groupId": "group_fixture_1"}),
        );
        assert_eq!(detail["name"], "Planning");
        assert_eq!(detail["messages"], json!([]));
        // Archived group cannot be opened.
        let err = call_err(
            &store,
            &fixture(),
            "groups",
            "get",
            json!({"groupId": "group_fixture_archived"}),
        );
        assert_eq!(err.code, "NOT_FOUND");

        let dup = call(
            &store,
            &fixture(),
            "groups",
            "duplicate",
            json!({"groupId": "group_fixture_1"}),
        );
        assert_eq!(dup["name"], "Planning copy");
        assert_eq!(dup["members"].as_array().unwrap().len(), 2);

        // Expected-roster mismatch is the TS typed 404 message.
        let err = call_err(
            &store,
            &fixture(),
            "groups",
            "update",
            json!({
                "groupId": "group_fixture_1",
                "expectedBotIds": ["bot_fixture_chief"],
                "name": "Renamed"
            }),
        );
        assert_eq!(err.code, "NOT_FOUND");
        assert_eq!(err.message, "Group members changed. Refresh and try again.");

        let out = call(
            &store,
            &fixture(),
            "groups",
            "update",
            json!({
                "groupId": "group_fixture_1",
                "expectedBotIds": ["bot_fixture_helper", "bot_fixture_chief"],
                "name": "Planning Crew",
                "pinned": false,
                "sectionId": "section_fixture_1"
            }),
        );
        assert_eq!(out["name"], "Planning Crew");
        assert_eq!(out["pinned"], false);
        assert_eq!(out["sectionId"], "section_fixture_1");

        // Unknown section is a typed 404; null clears it.
        let err = call_err(
            &store,
            &fixture(),
            "groups",
            "update",
            json!({"groupId": "group_fixture_1", "sectionId": "section_missing"}),
        );
        assert_eq!(err.code, "NOT_FOUND");
        let out = call(
            &store,
            &fixture(),
            "groups",
            "update",
            json!({"groupId": "group_fixture_1", "sectionId": null}),
        );
        assert_eq!(out["sectionId"], Value::Null);

        // Roster replacement keeps caller order.
        let out = call(
            &store,
            &fixture(),
            "groups",
            "update",
            json!({
                "groupId": "group_fixture_1",
                "botIds": ["bot_fixture_reviewer", "bot_fixture_writer"]
            }),
        );
        let member_ids: Vec<&str> = out["members"]
            .as_array()
            .unwrap()
            .iter()
            .map(|member| member["botId"].as_str().unwrap())
            .collect();
        assert_eq!(
            member_ids,
            vec!["bot_fixture_reviewer", "bot_fixture_writer"]
        );
    }

    #[test]
    fn groups_archive_restore_remove() {
        let store = Vault2Store::new_seeded();
        let out = call(
            &store,
            &fixture(),
            "groups",
            "archive",
            json!({"groupId": "group_fixture_1"}),
        );
        assert_eq!(out, json!({"ok": true}));
        // Re-archive is idempotent in TS.
        let out = call(
            &store,
            &fixture(),
            "groups",
            "archive",
            json!({"groupId": "group_fixture_1"}),
        );
        assert_eq!(out, json!({"ok": true}));
        let list = call(&store, &fixture(), "groups", "list", Value::Null);
        assert_eq!(list.as_array().unwrap().len(), 0);
        let archived = call(&store, &fixture(), "groups", "listArchived", Value::Null);
        assert_eq!(archived.as_array().unwrap().len(), 2);

        let out = call(
            &store,
            &fixture(),
            "groups",
            "restore",
            json!({"groupId": "group_fixture_1"}),
        );
        assert_eq!(out, json!({"ok": true}));
        let list = call(&store, &fixture(), "groups", "list", Value::Null);
        assert_eq!(list.as_array().unwrap().len(), 1);
        assert_eq!(list[0]["pinned"], false);

        let err = call_err(
            &store,
            &fixture(),
            "groups",
            "archive",
            json!({"groupId": "group_missing"}),
        );
        assert_eq!(err.code, "NOT_FOUND");

        let out = call(
            &store,
            &fixture(),
            "groups",
            "remove",
            json!({"groupId": "group_fixture_1"}),
        );
        assert_eq!(out, json!({"ok": true}));
        let err = call_err(
            &store,
            &fixture(),
            "groups",
            "remove",
            json!({"groupId": "group_fixture_1"}),
        );
        assert_eq!(err.code, "NOT_FOUND");
    }

    #[test]
    fn groups_are_space_scoped() {
        let store = Vault2Store::new_seeded();
        let other = actor(FIXTURE_USER, "space_other");
        let list = call(&store, &other, "groups", "list", Value::Null);
        assert_eq!(list.as_array().unwrap().len(), 0);
        let err = call_err(
            &store,
            &other,
            "groups",
            "get",
            json!({"groupId": "group_fixture_1"}),
        );
        assert_eq!(err.code, "NOT_FOUND");
    }

    #[tokio::test]
    async fn http_envelope_round_trip() {
        let app = router();
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/rpc/vault/list")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"json":{}}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert!(body["json"].is_array());
        assert!(!body.to_string().contains("seed-password-do-not-echo"));

        let app = router();
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/rpc/groups/create")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        r#"{"json":{"name":"Via HTTP","botIds":["bot_fixture_chief","bot_fixture_helper"]}}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
    }

    #[tokio::test]
    async fn http_unknown_procedure_inside_domain_is_typed_404() {
        // Unknown vault procedures fall through to the generic rpc.rs
        // dispatch (typed 404); known ones are statically routed above.
        let app = crate::app::router(crate::app::AppState::without_database());
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/rpc/vault/nope")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"json":{}}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), 404);
    }
}
