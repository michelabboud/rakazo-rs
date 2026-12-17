//! Wave 9 organizations + spaces procedures (missing client-called rows
//! from `docs/wave7-contract-gaps.md` sections `organizations` (18) and
//! `spaces` (9 of 11; `spaces.list`/`spaces.create` already live in
//! `rpc_bts`).
//!
//! TS sources (behavior read per procedure before porting):
//! - Contracts: `packages/contracts/src/spaces/spaces-rpc.ts` and
//!   `integrations/organization-vault.ts` (+ `-problems.ts` messages).
//! - Routes: `apps/api/src/routes/organizations.ts`,
//!   `routes/organization-vault.ts`, `routes/spaces.ts` (spaces.* halves).
//! - DB semantics: `packages/db/src/spaces/{organizations,
//!   organization-members,space-members,space-invites,spaces}.ts` and
//!   `packages/core/src/account/organization-domains.ts`.
//!
//! Implemented procedures (27 assigned + 3 contract extras):
//! - organizations: list / create / rename / remove,
//!   members.list / setRole / remove / addAllowedDomain /
//!   removeAllowedDomain, invitations.create / cancel / preview* /
//!   accept, vault.settings / signIn / revokeSession / list* / create /
//!   setAgents / remove.
//! - spaces: rename / remove, members.list / add / remove / leave,
//!   invites.create / preview* / accept / cancel.
//!   (`*` = in the TS contract but not client-called in the gaps table;
//!   routed anyway because the preview half shares the find logic.)
//!
//! Not here: `groups.*`, `spacePolicy.*`, `spaceSettings.*` (separate
//! gaps-doc sections, own batches), `spaces.list/create` (rpc_bts).
//!
//! Store: module-scoped in-memory [`OrgsStore`] seeded like the rpc_rrsm
//! sibling (TODO(wave-8+): swap for Postgres behind the same pub seams).
//! It is deliberately separate from the `rpc_bts` store, so a space
//! created through `spaces.create` (rpc_bts) is not visible here yet —
//! the integrator merges the stores when the Postgres swap lands.
//! Offline simplifications (documented, TS behavior noted): no email
//! delivery (invitations report `emailed: false`), no protected browser
//! (`vault.signIn` answers the TS `unavailable` BAD_REQUEST after the
//! login lookup), no daily email rate limits, space-invite tokens are
//! kept in memory instead of SHA-256-hashed, org-member removal leaves
//! the org's spaces immediately (with ownership handover) instead of
//! TS's guest-then-depart sequence, and link URLs use a seeded local
//! origin seam ([`WEB_ORIGIN`]) instead of `deps.env.webOrigin`.
//!
//! Auth: like `rpc_bts`, handlers require the `auth_guard` actor
//! extension (401 without it) and role checks run against the seeded
//! memberships. Mount unguarded with [`router`] (pre-resolver legacy
//! posture, everything 401) or guarded with [`router_with_guard`].

use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};

use axum::{
    Json, Router,
    body::Bytes,
    extract::{Extension, State},
    http::StatusCode,
    middleware,
    response::{IntoResponse, Response},
    routing::post,
};
use rakazo_contracts::{
    ids::{Actor, Id},
    integrations::{
        OrgLoginIdInput, OrgVaultAgent, OrgVaultCreateLoginInput, OrgVaultSetAgentsInput,
        OrgVaultSettings, OrgVaultSignInInput, OrganizationLogin,
    },
    spaces::{
        AcceptInviteOutput, AllowedDomainInput, AllowedDomainsOutput, CreateOrganizationOutput,
        IdNameOutput, InvitationIdInput, InviteCreateInput, InviteTokenInput, OkOutput,
        OrganizationIdInput, OrganizationInvitation, OrganizationInvitationInput,
        OrganizationInvitationPreview, OrganizationInviteCreateInput,
        OrganizationInviteCreateOutput, OrganizationList, OrganizationListEntry,
        OrganizationMember, OrganizationMembers, OrganizationRole, OrganizationRoleNonOwner,
        Person, RemoveSpaceOutput, RenameOrganizationInput, RenameSpaceInput,
        SetOrganizationRoleInput, SpaceIdInput, SpaceInviteLink, SpaceInvitePreview, SpaceMember,
        SpaceMemberInput, SpaceMembers, SpaceRole,
    },
};
use serde_json::{Value, json};

use crate::{
    auth_guard::{ActorContext, SignedInGuard, signed_in_guard},
    rpc::{ClientErrorKind, RpcError, client_error_status},
};

/// Seeded link origin (TS `deps.env.webOrigin` seam; offline stand-in).
pub const WEB_ORIGIN: &str = "http://localhost:3000";

const ORG_INVITE_TTL_SECS: i64 = 7 * 24 * 60 * 60;
const MAX_PENDING_INVITATIONS: usize = 50;
const MAX_OPEN_SPACE_INVITES: usize = 20;
const MAX_ALLOWED_DOMAINS: usize = 20;
const MAX_SPACES_PER_MEMBER: usize = 32;
const MAX_ORGANIZATIONS_PER_USER: usize = 10;
const MAX_NAME_CHARS: usize = 60;

fn now_secs() -> i64 {
    chrono::Utc::now().timestamp()
}

fn iso(secs: i64) -> String {
    chrono::DateTime::from_timestamp(secs, 0)
        .map(|dt| dt.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string())
        .unwrap_or_else(|| "1970-01-01T00:00:00.000Z".into())
}

fn id_of(value: &str) -> Id {
    Id::new(value.to_owned()).unwrap_or_else(|_| Id::new("unknown").expect("non-empty"))
}

pub(crate) fn bad_request(message: impl Into<String>) -> RpcError {
    RpcError::bad_request(message)
}

fn not_found(message: impl Into<String>) -> RpcError {
    RpcError {
        code: "NOT_FOUND",
        message: message.into(),
        status: client_error_status(ClientErrorKind::NotFound),
    }
}

fn forbidden(message: impl Into<String>) -> RpcError {
    RpcError {
        code: "FORBIDDEN",
        message: message.into(),
        status: client_error_status(ClientErrorKind::Forbidden),
    }
}

fn conflict(message: impl Into<String>) -> RpcError {
    RpcError {
        code: "CONFLICT",
        message: message.into(),
        status: client_error_status(ClientErrorKind::Conflict),
    }
}

/// TS `OrganizationAdminRequiredError`.
fn admin_required() -> RpcError {
    forbidden("Only the organization's owner and admins can do that")
}

/// TS `SpaceOwnerRequiredError`.
fn space_owner_required() -> RpcError {
    forbidden("Only the space owner can do that")
}

/// Stored org membership (TS `member.role`, guests included).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OrgRole {
    Owner,
    Admin,
    Member,
    Guest,
}

impl OrgRole {
    fn full(self) -> Option<OrganizationRole> {
        match self {
            OrgRole::Owner => Some(OrganizationRole::Owner),
            OrgRole::Admin => Some(OrganizationRole::Admin),
            OrgRole::Member => Some(OrganizationRole::Member),
            OrgRole::Guest => None,
        }
    }
    fn manages(self) -> bool {
        matches!(self, OrgRole::Owner | OrgRole::Admin)
    }
}

#[derive(Clone, Debug)]
struct UserRecord {
    name: String,
    email: String,
    image: Option<String>,
}

#[derive(Clone, Debug)]
struct OrgRecord {
    id: String,
    name: String,
    allowed_domains: Vec<String>,
    members: BTreeMap<String, OrgRole>,
    seq: u64,
}

#[derive(Clone, Debug)]
struct SpaceRecord {
    id: String,
    name: String,
    org_id: String,
    is_default: bool,
    members: BTreeMap<String, SpaceRole>,
    seq: u64,
}

#[derive(Clone, Debug)]
struct OrgInvitationRecord {
    id: String,
    org_id: String,
    email: String,
    inviter_id: String,
    expires_at: i64,
    status: &'static str, // "pending" | "accepted" | "canceled"
}

#[derive(Clone, Debug)]
struct SpaceInviteRecord {
    token: String,
    space_id: String,
    created_by: String,
    expires_at: i64,
    accepted_by: Option<String>,
}

#[derive(Clone, Debug)]
struct VaultLoginRecord {
    id: String,
    org_id: String,
    origin: String,
    name: String,
    bot_ids: Vec<String>,
    has_session: bool,
}

#[derive(Clone, Debug)]
struct BotRecord {
    id: String,
    name: String,
    space_id: String,
}

#[derive(Default)]
struct Inner {
    users: BTreeMap<String, UserRecord>,
    orgs: BTreeMap<String, OrgRecord>,
    spaces: BTreeMap<String, SpaceRecord>,
    org_invitations: Vec<OrgInvitationRecord>,
    space_invites: Vec<SpaceInviteRecord>,
    vault_logins: Vec<VaultLoginRecord>,
    bots: Vec<BotRecord>,
    counter: u64,
}

/// In-memory organizations/spaces store. TODO(wave-8+): Postgres swap.
pub struct OrgsStore {
    inner: Mutex<Inner>,
}

impl Default for OrgsStore {
    fn default() -> Self {
        Self::new_seeded()
    }
}

fn user(name: &str, email: &str) -> UserRecord {
    UserRecord {
        name: name.into(),
        email: email.into(),
        image: None,
    }
}

impl OrgsStore {
    /// Seeded store: org_fixture (owner/admin/member/guest) with a
    /// default space plus two shared spaces, a second org owned by
    /// user_owner (so last-org rules are reachable), user_outsider's
    /// own org, one pending org invitation and one open space invite,
    /// fixture bots and one vault login.
    pub fn new_seeded() -> Self {
        let mut inner = Inner {
            users: BTreeMap::from([
                (
                    "user_owner".into(),
                    user("Olivia Owner", "olivia@example.com"),
                ),
                ("user_admin".into(), user("Ada Admin", "ada@example.com")),
                ("user_member".into(), user("Mia Member", "mia@example.com")),
                ("user_guest".into(), user("Gina Guest", "gina@example.com")),
                (
                    "user_outsider".into(),
                    user("Omar Outsider", "omar@other.test"),
                ),
                ("user_newbie".into(), user("Newbie", "invitee@invite.test")),
            ]),
            counter: 100,
            ..Default::default()
        };
        let org = |id: &str, name: &str, seq: u64, members: Vec<(&str, OrgRole)>| OrgRecord {
            id: id.into(),
            name: name.into(),
            allowed_domains: Vec::new(),
            members: members
                .into_iter()
                .map(|(u, r)| (u.to_owned(), r))
                .collect(),
            seq,
        };
        inner.orgs.insert(
            "org_fixture".into(),
            org(
                "org_fixture",
                "Acme",
                1,
                vec![
                    ("user_owner", OrgRole::Owner),
                    ("user_admin", OrgRole::Admin),
                    ("user_member", OrgRole::Member),
                    ("user_guest", OrgRole::Guest),
                ],
            ),
        );
        inner.orgs.insert(
            "org_second".into(),
            org(
                "org_second",
                "Second",
                2,
                vec![("user_owner", OrgRole::Owner)],
            ),
        );
        inner.orgs.insert(
            "org_third".into(),
            org(
                "org_third",
                "Omar Org",
                3,
                vec![("user_outsider", OrgRole::Owner)],
            ),
        );
        let space = |id: &str,
                     name: &str,
                     org_id: &str,
                     is_default: bool,
                     seq: u64,
                     members: Vec<(&str, SpaceRole)>|
         -> SpaceRecord {
            SpaceRecord {
                id: id.into(),
                name: name.into(),
                org_id: org_id.into(),
                is_default,
                members: members
                    .into_iter()
                    .map(|(u, r)| (u.to_owned(), r))
                    .collect(),
                seq,
            }
        };
        inner.spaces.insert(
            "space_fixture".into(),
            space(
                "space_fixture",
                "Work",
                "org_fixture",
                true,
                1,
                vec![
                    ("user_owner", SpaceRole::Owner),
                    ("user_admin", SpaceRole::Member),
                    ("user_member", SpaceRole::Member),
                    ("user_guest", SpaceRole::Member),
                ],
            ),
        );
        inner.spaces.insert(
            "space_shared".into(),
            space(
                "space_shared",
                "Shared",
                "org_fixture",
                false,
                2,
                vec![
                    ("user_owner", SpaceRole::Owner),
                    ("user_member", SpaceRole::Member),
                ],
            ),
        );
        inner.spaces.insert(
            "space_guest".into(),
            space(
                "space_guest",
                "Guest space",
                "org_fixture",
                false,
                3,
                vec![
                    ("user_owner", SpaceRole::Owner),
                    ("user_guest", SpaceRole::Member),
                ],
            ),
        );
        inner.spaces.insert(
            "org_second".into(),
            space(
                "org_second",
                "Second",
                "org_second",
                true,
                4,
                vec![("user_owner", SpaceRole::Owner)],
            ),
        );
        inner.spaces.insert(
            "org_third".into(),
            space(
                "org_third",
                "Omar Org",
                "org_third",
                true,
                5,
                vec![("user_outsider", SpaceRole::Owner)],
            ),
        );
        let now = now_secs();
        inner.org_invitations.push(OrgInvitationRecord {
            id: "inv_seed".into(),
            org_id: "org_fixture".into(),
            email: "invitee@invite.test".into(),
            inviter_id: "user_owner".into(),
            expires_at: now + ORG_INVITE_TTL_SECS,
            status: "pending",
        });
        inner.space_invites.push(SpaceInviteRecord {
            token: "invite_seed_token".into(),
            space_id: "space_shared".into(),
            created_by: "user_owner".into(),
            expires_at: now + ORG_INVITE_TTL_SECS,
            accepted_by: None,
        });
        inner.bots = vec![
            BotRecord {
                id: "bot_fixture_chief".into(),
                name: "Chief".into(),
                space_id: "space_fixture".into(),
            },
            BotRecord {
                id: "bot_fixture_helper".into(),
                name: "Helper".into(),
                space_id: "space_fixture".into(),
            },
            BotRecord {
                id: "bot_second".into(),
                name: "Solo".into(),
                space_id: "org_second".into(),
            },
        ];
        inner.vault_logins.push(VaultLoginRecord {
            id: "login_fixture".into(),
            org_id: "org_fixture".into(),
            origin: "https://example.com".into(),
            name: "Example".into(),
            bot_ids: vec!["bot_fixture_chief".into()],
            has_session: false,
        });
        Self {
            inner: Mutex::new(inner),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Seed/upsert a user directory row (tests, scripted boot).
    pub fn seed_user(&self, user_id: &str, name: &str, email: &str) {
        self.lock().users.insert(
            user_id.into(),
            UserRecord {
                name: name.into(),
                email: email.into(),
                image: None,
            },
        );
    }
}

pub(crate) fn parse<T>(input: &Value, procedure: &str) -> Result<T, RpcError>
where
    T: serde::de::DeserializeOwned,
{
    serde_json::from_value(input.clone())
        .map_err(|err| bad_request(format!("{procedure} input is invalid: {err}")))
}

fn to_value<T: serde::Serialize>(value: &T) -> Value {
    serde_json::to_value(value).expect("contracts types serialize")
}

/// TS `normalizeSpaceName` + contract `spaceName` (trim, 1..=60 chars,
/// readable: contains a letter/number and is not an opaque id).
fn valid_name(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().count() > MAX_NAME_CHARS {
        return None;
    }
    if !trimmed.chars().any(|c| c.is_alphanumeric()) {
        return None;
    }
    let opaque = trimmed.len() >= 16 && trimmed.chars().all(|c| c.is_ascii_hexdigit() || c == '-');
    if opaque {
        return None;
    }
    Some(trimmed.to_owned())
}

fn valid_space_name(raw: &str) -> Result<String, RpcError> {
    valid_name(raw)
        .ok_or_else(|| bad_request("Space name must be readable and between 1 and 60 characters"))
}

fn valid_org_name(raw: &str) -> Result<String, RpcError> {
    valid_name(raw).ok_or_else(|| {
        bad_request("Organization name must be readable and between 1 and 60 characters")
    })
}

fn normalize_email(raw: &str) -> String {
    raw.trim().to_lowercase()
}

/// Plain host labels (TS `DOMAIN` in organization-domains.ts).
fn valid_host_labels(domain: &str) -> bool {
    if domain.is_empty() || domain.len() > 200 {
        return false;
    }
    let labels: Vec<&str> = domain.split('.').collect();
    labels.len() >= 2
        && labels.iter().all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        })
}

/// TS `normalizeAllowedDomain` (messaging.invalid is refused there too).
fn normalize_allowed_domain(raw: &str) -> Option<String> {
    let lowered = raw.trim().to_lowercase();
    let domain = lowered.strip_prefix('@').unwrap_or(&lowered);
    if domain == "messaging.invalid" || !valid_host_labels(domain) {
        return None;
    }
    Some(domain.to_owned())
}

/// TS `emailMatchesAllowedDomains`: empty list allows anyone; else the
/// address's whole domain must be listed.
fn email_matches_domains(email: &str, allowed: &[String]) -> bool {
    if allowed.is_empty() {
        return true;
    }
    let normalized = normalize_email(email);
    let Some((local, domain)) = normalized.split_once('@') else {
        return false;
    };
    !local.is_empty() && !domain.contains('@') && allowed.iter().any(|d| d == domain)
}

pub(crate) fn valid_email(raw: &str) -> Option<String> {
    let email = normalize_email(raw);
    let (local, domain) = email.split_once('@')?;
    if local.is_empty()
        || local.len() > 64
        || domain.contains('@')
        || local.chars().any(|c| c.is_whitespace())
        || !valid_host_labels(domain)
    {
        return None;
    }
    Some(email)
}

/// TS `signInPage` + `OrganizationLoginOrigin`: https on port 443, no
/// credentials; returns the bare origin. `None` = contract validation
/// failure (caller maps to a generic BAD_REQUEST like zod).
fn https_origin(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.len() > 2048 {
        return None;
    }
    let rest = trimmed.strip_prefix("https://")?;
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if authority.is_empty()
        || authority.contains('@')
        || authority.contains(':')
        || authority.contains('*')
        || authority.chars().any(|c| c.is_whitespace())
    {
        return None;
    }
    Some(format!("https://{}", authority.to_lowercase()))
}

impl Inner {
    fn next_id(&mut self, prefix: &str) -> String {
        self.counter += 1;
        format!("{prefix}_mem_{}", self.counter)
    }

    fn next_seq(&mut self) -> u64 {
        self.counter += 1;
        self.counter
    }

    fn person(&self, user_id: &str) -> Person {
        match self.users.get(user_id) {
            Some(u) => Person {
                user_id: id_of(user_id),
                name: u.name.clone(),
                email: u.email.clone(),
                image: u.image.clone(),
            },
            None => Person {
                user_id: id_of(user_id),
                name: user_id.to_owned(),
                email: format!("{user_id}@example.com"),
                image: None,
            },
        }
    }

    fn user_email(&self, user_id: &str) -> Option<String> {
        self.users.get(user_id).map(|u| u.email.clone())
    }

    fn org_role(&self, org_id: &str, user_id: &str) -> Option<OrgRole> {
        self.orgs
            .get(org_id)
            .and_then(|o| o.members.get(user_id).copied())
    }

    /// TS `requireManager`: non-member/guest -> NOT_FOUND (isolation),
    /// plain member -> FORBIDDEN admin-required.
    fn require_manager(&self, org_id: &str, user_id: &str) -> Result<OrgRole, RpcError> {
        let role = self
            .org_role(org_id, user_id)
            .filter(|r| *r != OrgRole::Guest)
            .ok_or_else(|| not_found("Organization not found"))?;
        if !role.manages() {
            return Err(admin_required());
        }
        Ok(role)
    }

    fn require_space_member(&self, space_id: &str, user_id: &str) -> Result<(), RpcError> {
        self.spaces
            .get(space_id)
            .filter(|s| s.members.contains_key(user_id))
            .map(|_| ())
            .ok_or_else(|| not_found("Space not found"))
    }

    fn space_role(&self, space_id: &str, user_id: &str) -> Option<SpaceRole> {
        self.spaces
            .get(space_id)
            .and_then(|s| s.members.get(user_id).copied())
    }

    fn require_space_owner(&self, space_id: &str, user_id: &str) -> Result<(), RpcError> {
        self.require_space_member(space_id, user_id)?;
        match self.space_role(space_id, user_id) {
            Some(SpaceRole::Owner) => Ok(()),
            _ => Err(space_owner_required()),
        }
    }

    /// Org of the actor's current space when they fully belong to it,
    /// else their oldest owned org (TS `homeOrganizationId` offline cut).
    fn active_org_id(&self, actor: &Actor) -> Result<String, RpcError> {
        let user = actor.user_id.as_str();
        if let Some(space) = self.spaces.get(actor.space_id.as_str())
            && self
                .org_role(&space.org_id, user)
                .is_some_and(|r| r != OrgRole::Guest)
        {
            return Ok(space.org_id.clone());
        }
        let mut owned: Vec<&OrgRecord> = self
            .orgs
            .values()
            .filter(|o| o.members.get(user) == Some(&OrgRole::Owner))
            .collect();
        owned.sort_by_key(|o| o.seq);
        owned
            .first()
            .map(|o| o.id.clone())
            .ok_or_else(|| not_found("Organization not found"))
    }

    /// TS `fallbackSpaceForMember`: own default space, then oldest
    /// owned, then oldest membership.
    fn fallback_space(&self, user_id: &str) -> Option<String> {
        let mut mine: Vec<&SpaceRecord> = self
            .spaces
            .values()
            .filter(|s| s.members.contains_key(user_id))
            .collect();
        mine.sort_by_key(|s| s.seq);
        let owned: Vec<&SpaceRecord> = mine
            .iter()
            .copied()
            .filter(|s| s.members.get(user_id) == Some(&SpaceRole::Owner))
            .collect();
        owned
            .iter()
            .find(|s| s.is_default)
            .copied()
            .or_else(|| owned.first().copied())
            .or_else(|| mine.first().copied())
            .map(|s| s.id.clone())
    }

    /// If `departed` owned the space, hand it to the longest-standing
    /// remaining full org member, else any remaining member, else the
    /// remover (TS `handOwnership` cut). Space must still exist.
    fn hand_over_space(&mut self, space_id: &str, departed: &str, fallback_owner: Option<&str>) {
        let (org_id, taken) = match self.spaces.get_mut(space_id) {
            Some(s) if s.members.get(departed) == Some(&SpaceRole::Owner) => {
                let org_id = s.org_id.clone();
                s.members.remove(departed);
                (org_id, true)
            }
            _ => (String::new(), false),
        };
        if !taken {
            return;
        }
        let successor = {
            let space = &self.spaces[space_id];
            let mut members: Vec<&String> = space.members.keys().collect();
            members.sort_by_key(|u| {
                let full = self
                    .org_role(&org_id, u)
                    .is_some_and(|r| r != OrgRole::Guest);
                (!full, self.spaces[space_id].seq)
            });
            members.sort_by_key(|u| {
                let full = self
                    .org_role(&org_id, u)
                    .is_some_and(|r| r != OrgRole::Guest);
                !full
            });
            members.first().map(|u| (*u).clone())
        };
        let successor = successor.or_else(|| fallback_owner.map(str::to_owned));
        if let (Some(space), Some(who)) = (self.spaces.get_mut(space_id), successor) {
            space.members.insert(who, SpaceRole::Owner);
        }
    }
}

impl OrgsStore {
    /// Dispatch one procedure by its slash path (`organizations/list`,
    /// `spaces/members/add`, `organizations/vault/settings`, ...).
    /// Typed codes mirror the TS ClientErrors: BAD_REQUEST (400),
    /// FORBIDDEN (403), NOT_FOUND (404), CONFLICT (409).
    pub fn dispatch(&self, actor: &Actor, path: &str, input: &Value) -> Result<Value, RpcError> {
        match path {
            "organizations/list" => self.orgs_list(actor),
            "organizations/create" => self.orgs_create(actor, input),
            "organizations/rename" => self.orgs_rename(actor, input),
            "organizations/remove" => self.orgs_remove(actor, input),
            "organizations/members/list" => self.org_members_list(actor, input),
            "organizations/members/setRole" => self.org_members_set_role(actor, input),
            "organizations/members/remove" => self.org_members_remove(actor, input),
            "organizations/members/addAllowedDomain" => self.org_allowed_domain(actor, input, true),
            "organizations/members/removeAllowedDomain" => {
                self.org_allowed_domain(actor, input, false)
            }
            "organizations/invitations/create" => self.org_invites_create(actor, input),
            "organizations/invitations/cancel" => self.org_invites_cancel(actor, input),
            "organizations/invitations/preview" => self.org_invites_preview(actor, input),
            "organizations/invitations/accept" => self.org_invites_accept(actor, input),
            "organizations/vault/settings" => self.vault_settings(actor),
            "organizations/vault/list" => self.vault_list(actor),
            "organizations/vault/create" => self.vault_create(actor, input),
            "organizations/vault/setAgents" => self.vault_set_agents(actor, input),
            "organizations/vault/remove" => self.vault_remove(actor, input),
            "organizations/vault/revokeSession" => self.vault_revoke_session(actor, input),
            "organizations/vault/signIn" => self.vault_sign_in(actor, input),
            "spaces/rename" => self.spaces_rename(actor, input),
            "spaces/remove" => self.spaces_remove(actor, input),
            "spaces/members/list" => self.space_members_list(actor, input),
            "spaces/members/add" => self.space_members_add(actor, input),
            "spaces/members/remove" => self.space_members_remove(actor, input),
            "spaces/members/leave" => self.space_members_leave(actor, input),
            "spaces/invites/create" => self.space_invites_create(actor, input),
            "spaces/invites/preview" => self.space_invites_preview(actor, input),
            "spaces/invites/accept" => self.space_invites_accept(actor, input),
            "spaces/invites/cancel" => self.space_invites_cancel(actor, input),
            _ => Err(RpcError::not_found(path)),
        }
    }

    fn orgs_list(&self, actor: &Actor) -> Result<Value, RpcError> {
        let inner = self.lock();
        let user = actor.user_id.as_str();
        let active = inner.active_org_id(actor)?;
        let mut orgs: Vec<&OrgRecord> = inner
            .orgs
            .values()
            .filter(|o| o.members.get(user).is_some_and(|r| *r != OrgRole::Guest))
            .collect();
        orgs.sort_by_key(|o| o.seq);
        let organizations = orgs
            .iter()
            .map(|org| {
                let role = org.members[user].full().expect("full member");
                let mut mine: Vec<&SpaceRecord> = inner
                    .spaces
                    .values()
                    .filter(|s| s.org_id == org.id && s.members.contains_key(user))
                    .collect();
                mine.sort_by_key(|s| s.seq);
                // TS: own default-space membership, else owned space,
                // else first membership, else the org's default space.
                let default_space_id = mine
                    .iter()
                    .find(|s| s.is_default)
                    .or_else(|| {
                        mine.iter()
                            .find(|s| s.members.get(user) == Some(&SpaceRole::Owner))
                    })
                    .or_else(|| mine.first())
                    .map(|s| s.id.clone())
                    .unwrap_or_else(|| org_default_space(&inner, &org.id));
                let space_ids = mine.iter().map(|s| id_of(&s.id)).collect();
                OrganizationListEntry {
                    id: id_of(&org.id),
                    name: org.name.clone(),
                    default_space_id: id_of(&default_space_id),
                    space_ids,
                    can_manage: role == OrganizationRole::Owner,
                    role,
                    member_count: org
                        .members
                        .values()
                        .filter(|r| **r != OrgRole::Guest)
                        .count() as i64,
                    has_unread: Some(false),
                }
            })
            .collect();
        Ok(to_value(&OrganizationList {
            active_organization_id: id_of(&active),
            organizations,
        }))
    }

    fn orgs_create(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        let parsed: CreateOrgInput = parse(input, "organizations.create")?;
        let name = valid_org_name(&parsed.name)?;
        let user = actor.user_id.as_str();
        let mut inner = self.lock();
        let owned = inner
            .orgs
            .values()
            .filter(|o| o.members.get(user) == Some(&OrgRole::Owner))
            .count();
        if owned >= MAX_ORGANIZATIONS_PER_USER {
            return Err(bad_request(format!(
                "You can have up to {MAX_ORGANIZATIONS_PER_USER} organizations."
            )));
        }
        let org_id = inner.next_id("org");
        let seq = inner.next_seq();
        // TS returns defaultSpaceId == org id (bootstrap-user creates
        // the default space under the org id).
        let mut members = BTreeMap::new();
        members.insert(user.to_owned(), OrgRole::Owner);
        inner.orgs.insert(
            org_id.clone(),
            OrgRecord {
                id: org_id.clone(),
                name: name.clone(),
                allowed_domains: Vec::new(),
                members,
                seq,
            },
        );
        let mut space_members = BTreeMap::new();
        space_members.insert(user.to_owned(), SpaceRole::Owner);
        inner.spaces.insert(
            org_id.clone(),
            SpaceRecord {
                id: org_id.clone(),
                name: name.clone(),
                org_id: org_id.clone(),
                is_default: true,
                members: space_members,
                seq,
            },
        );
        Ok(to_value(&CreateOrganizationOutput {
            id: id_of(&org_id),
            name,
            default_space_id: id_of(&org_id),
        }))
    }

    fn orgs_rename(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        let parsed: RenameOrganizationInput = parse(input, "organizations.rename")?;
        let name = valid_org_name(&parsed.name)?;
        let org_id = parsed.organization_id.as_str();
        let user = actor.user_id.as_str();
        let mut inner = self.lock();
        // TS: owner-only updateMany; anyone else is isolation NOT_FOUND.
        match inner.orgs.get_mut(org_id) {
            Some(org) if org.members.get(user) == Some(&OrgRole::Owner) => {
                org.name = name.clone();
            }
            _ => return Err(not_found("Organization not found")),
        }
        Ok(to_value(&IdNameOutput {
            id: id_of(org_id),
            name,
        }))
    }

    fn orgs_remove(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        let parsed: OrganizationIdInput = parse(input, "organizations.remove")?;
        let org_id = parsed.organization_id.as_str().to_owned();
        let user = actor.user_id.as_str().to_owned();
        let mut inner = self.lock();
        let role = inner.org_role(&org_id, &user);
        if role != Some(OrgRole::Owner) {
            return Err(not_found("Organization not found"));
        }
        let others = inner.orgs[&org_id]
            .members
            .values()
            .filter(|r| **r != OrgRole::Guest)
            .count()
            .saturating_sub(1);
        if others > 0 {
            return Err(bad_request(
                "An organization with other members cannot be deleted",
            ));
        }
        let other_owned = inner
            .orgs
            .values()
            .filter(|o| o.id != org_id && o.members.get(&user) == Some(&OrgRole::Owner))
            .count();
        if other_owned == 0 {
            return Err(bad_request("Your only organization cannot be deleted"));
        }
        inner.orgs.remove(&org_id);
        inner.spaces.retain(|_, s| s.org_id != org_id);
        inner.org_invitations.retain(|i| i.org_id != org_id);
        inner.vault_logins.retain(|l| l.org_id != org_id);
        let active = inner
            .fallback_space(&user)
            .ok_or_else(|| not_found("Organization not found"))?;
        Ok(to_value(&RemoveSpaceOutput {
            ok: true,
            active_space_id: id_of(&active),
        }))
    }
}

#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct CreateOrgInput {
    name: String,
}

fn org_default_space(inner: &Inner, org_id: &str) -> String {
    inner
        .spaces
        .values()
        .filter(|s| s.org_id == org_id)
        .min_by_key(|s| (!s.is_default, s.seq))
        .map(|s| s.id.clone())
        .unwrap_or_else(|| org_id.to_owned())
}

impl OrgsStore {
    fn org_members_list(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        let parsed: OrganizationIdInput = parse(input, "organizations.members.list")?;
        let org_id = parsed.organization_id.as_str();
        let user = actor.user_id.as_str();
        let inner = self.lock();
        let role = inner
            .org_role(org_id, user)
            .filter(|r| *r != OrgRole::Guest)
            .ok_or_else(|| not_found("Organization not found"))?;
        let can_manage = role.manages();
        let org = inner.orgs.get(org_id).expect("org exists");
        let now = now_secs();
        // TS lists full members plus guests who still own a space
        // (a removal stopped part way), shown with their mapped role.
        let mut rows: Vec<(u8, String, OrganizationMember)> = org
            .members
            .iter()
            .filter(|(uid, r)| {
                **r != OrgRole::Guest
                    || inner
                        .spaces
                        .values()
                        .any(|s| s.members.get(*uid) == Some(&SpaceRole::Owner))
            })
            .map(|(uid, stored)| {
                let shown = stored.full().unwrap_or(OrganizationRole::Member);
                let rank = match shown {
                    OrganizationRole::Owner => 0,
                    OrganizationRole::Admin => 1,
                    OrganizationRole::Member => 2,
                };
                let manageable =
                    can_manage && shown != OrganizationRole::Owner && uid.as_str() != user;
                (
                    rank,
                    uid.clone(),
                    OrganizationMember {
                        person: inner.person(uid),
                        role: shown,
                        manageable,
                        role_changeable: manageable && *stored != OrgRole::Guest,
                    },
                )
            })
            .collect();
        rows.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)));
        let invitations = if can_manage {
            inner
                .org_invitations
                .iter()
                .filter(|i| i.org_id == org_id && i.status == "pending" && i.expires_at > now)
                .map(|i| OrganizationInvitation {
                    id: id_of(&i.id),
                    email: i.email.clone(),
                    url: format!("{WEB_ORIGIN}/join/{}", i.id),
                    expires_at: iso(i.expires_at),
                })
                .collect()
        } else {
            Vec::new()
        };
        Ok(to_value(&OrganizationMembers {
            members: rows.into_iter().map(|(_, _, m)| m).collect(),
            invitations,
            can_manage,
            allowed_domains: org.allowed_domains.clone(),
        }))
    }

    fn org_members_set_role(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        let parsed: SetOrganizationRoleInput = parse(input, "organizations.members.setRole")?;
        let org_id = parsed.organization_id.as_str().to_owned();
        let target = parsed.user_id.as_str().to_owned();
        let user = actor.user_id.as_str().to_owned();
        let mut inner = self.lock();
        inner.require_manager(&org_id, &user)?;
        let target_role = inner
            .org_role(&org_id, &target)
            .filter(|r| *r != OrgRole::Guest)
            .ok_or_else(|| not_found("Member not found"))?;
        if target_role == OrgRole::Owner {
            return Err(bad_request(
                "The organization's owner cannot be removed or given another role",
            ));
        }
        let new_role = match parsed.role {
            OrganizationRoleNonOwner::Admin => OrgRole::Admin,
            OrganizationRoleNonOwner::Member => OrgRole::Member,
        };
        if let Some(org) = inner.orgs.get_mut(&org_id) {
            org.members.insert(target.clone(), new_role);
        }
        // TS: someone demoted to member leaves no invitation of theirs open.
        if new_role == OrgRole::Member {
            for inv in inner
                .org_invitations
                .iter_mut()
                .filter(|i| i.org_id == org_id && i.inviter_id == target && i.status == "pending")
            {
                inv.status = "canceled";
            }
        }
        Ok(to_value(&OkOutput { ok: true }))
    }

    fn org_members_remove(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        #[derive(Debug, serde::Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct OrgMemberRemoveInput {
            organization_id: Id,
            user_id: Id,
        }
        let parsed: OrgMemberRemoveInput = parse(input, "organizations.members.remove")?;
        let org_id = parsed.organization_id.as_str().to_owned();
        let target = parsed.user_id.as_str().to_owned();
        let user = actor.user_id.as_str().to_owned();
        let mut inner = self.lock();
        inner.require_manager(&org_id, &user)?;
        if target == user {
            return Err(admin_required());
        }
        let target_role = inner
            .org_role(&org_id, &target)
            .ok_or_else(|| not_found("Member not found"))?;
        if target_role == OrgRole::Owner {
            return Err(bad_request(
                "The organization's owner cannot be removed or given another role",
            ));
        }
        // Offline cut of leaveOrganizationSpaces: hand owned spaces to
        // the longest-standing remaining member (else the remover),
        // then drop the membership entirely.
        let space_ids: Vec<String> = inner
            .spaces
            .values()
            .filter(|s| s.org_id == org_id && s.members.contains_key(&target))
            .map(|s| s.id.clone())
            .collect();
        for space_id in &space_ids {
            if inner.space_role(space_id, &target) == Some(SpaceRole::Owner) {
                inner.hand_over_space(space_id, &target, Some(&user));
            } else if let Some(s) = inner.spaces.get_mut(space_id) {
                s.members.remove(&target);
            }
        }
        if let Some(org) = inner.orgs.get_mut(&org_id) {
            org.members.remove(&target);
        }
        let target_email = inner.user_email(&target);
        for inv in inner.org_invitations.iter_mut().filter(|i| {
            i.org_id == org_id
                && i.status == "pending"
                && (i.inviter_id == target || target_email.as_deref() == Some(i.email.as_str()))
        }) {
            inv.status = "canceled";
        }
        Ok(to_value(&OkOutput { ok: true }))
    }

    fn org_allowed_domain(
        &self,
        actor: &Actor,
        input: &Value,
        add: bool,
    ) -> Result<Value, RpcError> {
        let parsed: AllowedDomainInput = parse(input, "organizations.members.allowedDomain")?;
        if parsed.domain.len() > 300 {
            return Err(bad_request(
                "organizations.members.allowedDomain input is invalid: domain too long",
            ));
        }
        let org_id = parsed.organization_id.as_str();
        let user = actor.user_id.as_str();
        let mut inner = self.lock();
        inner.require_manager(org_id, user)?;
        let domain = if add {
            match normalize_allowed_domain(&parsed.domain) {
                Some(d) => d,
                None => {
                    return Err(bad_request("Enter a domain such as example.com"));
                }
            }
        } else {
            normalize_allowed_domain(&parsed.domain)
                .unwrap_or_else(|| parsed.domain.trim().to_lowercase())
        };
        let org = inner.orgs.get_mut(org_id).expect("org exists");
        if add {
            if !org.allowed_domains.contains(&domain) {
                if org.allowed_domains.len() >= MAX_ALLOWED_DOMAINS {
                    return Err(bad_request(format!(
                        "Add at most {MAX_ALLOWED_DOMAINS} allowed domains"
                    )));
                }
                org.allowed_domains.push(domain);
            }
        } else {
            org.allowed_domains.retain(|d| d != &domain);
        }
        Ok(to_value(&AllowedDomainsOutput {
            allowed_domains: org.allowed_domains.clone(),
        }))
    }

    fn org_invites_create(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        let parsed: OrganizationInviteCreateInput =
            parse(input, "organizations.invitations.create")?;
        let email = valid_email(&parsed.email).ok_or_else(|| {
            bad_request("organizations.invitations.create input is invalid: email")
        })?;
        let org_id = parsed.organization_id.as_str().to_owned();
        let user = actor.user_id.as_str().to_owned();
        let mut inner = self.lock();
        inner.require_manager(&org_id, &user)?;
        // Already a full member (by address) -> CONFLICT.
        let already = inner.orgs[&org_id]
            .members
            .keys()
            .filter(|uid| {
                inner
                    .org_role(&org_id, uid)
                    .is_some_and(|r| r != OrgRole::Guest)
            })
            .any(|uid| {
                inner
                    .user_email(uid)
                    .is_some_and(|e| normalize_email(&e) == email)
            });
        if already {
            return Err(conflict("They are already a member"));
        }
        let org = inner.orgs.get(&org_id).expect("org exists");
        if !email_matches_domains(&email, &org.allowed_domains) {
            return Err(forbidden(
                "Only email addresses on this organization's allowed domains can be invited",
            ));
        }
        let now = now_secs();
        let open = inner
            .org_invitations
            .iter()
            .filter(|i| i.org_id == org_id && i.status == "pending" && i.expires_at > now)
            .count();
        let has_pending_same = inner.org_invitations.iter().any(|i| {
            i.org_id == org_id && i.email == email && i.status == "pending" && i.expires_at > now
        });
        if !has_pending_same && open >= MAX_PENDING_INVITATIONS {
            return Err(bad_request(
                "Too many pending invitations; cancel some or wait for them to expire",
            ));
        }
        // Re-inviting renews: old pending links for the address die.
        for inv in inner
            .org_invitations
            .iter_mut()
            .filter(|i| i.org_id == org_id && i.email == email && i.status == "pending")
        {
            inv.status = "canceled";
        }
        let inv_id = inner.next_id("inv");
        inner.org_invitations.push(OrgInvitationRecord {
            id: inv_id.clone(),
            org_id: org_id.clone(),
            email: email.clone(),
            inviter_id: user.clone(),
            expires_at: now + ORG_INVITE_TTL_SECS,
            status: "pending",
        });
        Ok(to_value(&OrganizationInviteCreateOutput {
            url: format!("{WEB_ORIGIN}/join/{inv_id}"),
            // Offline: no email delivery wired (TS sendsEmail=false).
            emailed: false,
        }))
    }

    fn org_invites_cancel(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        let parsed: OrganizationInvitationInput = parse(input, "organizations.invitations.cancel")?;
        let org_id = parsed.organization_id.as_str();
        let inv_id = parsed.invitation_id.as_str();
        let user = actor.user_id.as_str();
        let mut inner = self.lock();
        inner.require_manager(org_id, user)?;
        for inv in inner
            .org_invitations
            .iter_mut()
            .filter(|i| i.org_id == org_id && i.id == inv_id && i.status == "pending")
        {
            inv.status = "canceled";
        }
        Ok(to_value(&OkOutput { ok: true }))
    }

    /// Shared find for preview/accept (TS `findInvitation`): pending +
    /// unexpired, signed-in address must be the invited one, allowed
    /// domains must match. Verified-email proof is off offline.
    fn find_org_invitation(
        inner: &Inner,
        actor: &Actor,
        invitation_id: &str,
    ) -> Result<OrgInvitationRecord, RpcError> {
        let now = now_secs();
        let inv = inner
            .org_invitations
            .iter()
            .find(|i| i.id == invitation_id && i.status == "pending" && i.expires_at > now)
            .cloned()
            .ok_or_else(|| not_found("This invitation is invalid or has expired"))?;
        if normalize_email(&actor.email) != inv.email {
            return Err(forbidden(
                "Sign in with the email address this invitation was sent to",
            ));
        }
        let org = inner
            .orgs
            .get(&inv.org_id)
            .ok_or_else(|| not_found("This invitation is invalid or has expired"))?;
        if !email_matches_domains(&actor.email, &org.allowed_domains) {
            return Err(forbidden(
                "Your email domain is not allowed to join this organization",
            ));
        }
        Ok(inv)
    }

    fn org_invites_preview(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        let parsed: InvitationIdInput = parse(input, "organizations.invitations.preview")?;
        let inner = self.lock();
        let inv = Self::find_org_invitation(&inner, actor, parsed.invitation_id.as_str())?;
        let org = inner.orgs.get(&inv.org_id).expect("org exists");
        Ok(to_value(&OrganizationInvitationPreview {
            organization_name: org.name.clone(),
            inviter_name: inner.person(&inv.inviter_id).name,
        }))
    }

    fn org_invites_accept(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        let parsed: InvitationIdInput = parse(input, "organizations.invitations.accept")?;
        let inv_id = parsed.invitation_id.as_str().to_owned();
        let user = actor.user_id.as_str().to_owned();
        let mut inner = self.lock();
        let inv = Self::find_org_invitation(&inner, actor, &inv_id)?;
        let org_id = inv.org_id.clone();
        if inner
            .org_role(&org_id, &user)
            .is_some_and(|r| r != OrgRole::Guest)
        {
            return Err(conflict("They are already a member"));
        }
        for existing in inner
            .org_invitations
            .iter_mut()
            .filter(|i| i.id == inv_id && i.status == "pending")
        {
            existing.status = "accepted";
        }
        if let Some(org) = inner.orgs.get_mut(&org_id) {
            org.members.insert(user.clone(), OrgRole::Member);
        }
        // Land in a fresh own space (TS "Personal"), or the first space
        // they belong to when already in as many as allowed.
        let mine_count = inner
            .spaces
            .values()
            .filter(|s| s.org_id == org_id && s.members.contains_key(&user))
            .count();
        let space_id = if mine_count >= MAX_SPACES_PER_MEMBER {
            inner
                .spaces
                .values()
                .filter(|s| s.org_id == org_id && s.members.contains_key(&user))
                .min_by_key(|s| s.seq)
                .map(|s| s.id.clone())
                .unwrap_or_else(|| org_id.clone())
        } else {
            let space_id = inner.next_id("space");
            let seq = inner.next_seq();
            let mut members = BTreeMap::new();
            members.insert(user.clone(), SpaceRole::Owner);
            inner.spaces.insert(
                space_id.clone(),
                SpaceRecord {
                    id: space_id.clone(),
                    name: "Personal".into(),
                    org_id: org_id.clone(),
                    is_default: false,
                    members,
                    seq,
                },
            );
            space_id
        };
        Ok(to_value(&AcceptInviteOutput {
            space_id: id_of(&space_id),
        }))
    }

    fn spaces_rename(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        let parsed: RenameSpaceInput = parse(input, "spaces.rename")?;
        let name = valid_space_name(&parsed.name)?;
        let space_id = parsed.space_id.as_str();
        let user = actor.user_id.as_str();
        let mut inner = self.lock();
        inner.require_space_member(space_id, user)?;
        if inner.space_role(space_id, user) != Some(SpaceRole::Owner) {
            return Err(forbidden("Only the space owner can rename it"));
        }
        if let Some(space) = inner.spaces.get_mut(space_id) {
            space.name = name.clone();
        }
        Ok(to_value(&IdNameOutput {
            id: id_of(space_id),
            name,
        }))
    }

    fn spaces_remove(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        let parsed: SpaceIdInput = parse(input, "spaces.remove")?;
        let space_id = parsed.space_id.as_str().to_owned();
        let user = actor.user_id.as_str().to_owned();
        let mut inner = self.lock();
        inner.require_space_member(&space_id, &user)?;
        if inner.space_role(&space_id, &user) != Some(SpaceRole::Owner) {
            return Err(forbidden("Only the space owner can delete it"));
        }
        let (org_id, is_default) = {
            let s = inner.spaces.get(&space_id).expect("space exists");
            (s.org_id.clone(), s.is_default)
        };
        if is_default {
            return Err(bad_request("The default space cannot be deleted"));
        }
        let mine_in_org = inner
            .spaces
            .values()
            .filter(|s| s.org_id == org_id && s.members.contains_key(&user))
            .count();
        if mine_in_org <= 1 {
            return Err(bad_request("The last remaining space cannot be deleted"));
        }
        let was_current = actor.space_id.as_str() == space_id;
        inner.spaces.remove(&space_id);
        inner.space_invites.retain(|i| i.space_id != space_id);
        let active = if was_current {
            inner
                .fallback_space(&user)
                .ok_or_else(|| not_found("Space not found"))?
        } else {
            actor.space_id.as_str().to_owned()
        };
        Ok(to_value(&RemoveSpaceOutput {
            ok: true,
            active_space_id: id_of(&active),
        }))
    }

    fn space_members_list(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        let parsed: SpaceIdInput = parse(input, "spaces.members.list")?;
        let space_id = parsed.space_id.as_str();
        let user = actor.user_id.as_str();
        let inner = self.lock();
        inner.require_space_member(space_id, user)?;
        let space = inner.spaces.get(space_id).expect("space exists");
        let org_id = space.org_id.clone();
        let self_role = space.members[user];
        let can_manage = self_role == SpaceRole::Owner;
        let mut members: Vec<SpaceMember> = space
            .members
            .iter()
            .map(|(uid, role)| SpaceMember {
                person: inner.person(uid),
                role: *role,
                guest: Some(inner.org_role(&org_id, uid) == Some(OrgRole::Guest)),
            })
            .collect();
        // Owner first (TS sort), then user id for stability offline.
        members.sort_by(|a, b| {
            let rank = |m: &SpaceMember| match m.role {
                SpaceRole::Owner => 0,
                SpaceRole::Member => 1,
            };
            rank(a)
                .cmp(&rank(b))
                .then(a.person.user_id.as_str().cmp(b.person.user_id.as_str()))
        });
        let now = now_secs();
        let (open_invites, addable, organization_name) = if can_manage {
            let open = inner
                .space_invites
                .iter()
                .filter(|i| i.space_id == space_id && i.accepted_by.is_none() && i.expires_at > now)
                .count() as i64;
            let in_org = inner
                .org_role(&org_id, user)
                .is_some_and(|r| r != OrgRole::Guest);
            let addable = if in_org {
                let org = inner.orgs.get(&org_id).expect("org exists");
                org.members
                    .keys()
                    .filter(|uid| {
                        inner
                            .org_role(&org_id, uid)
                            .is_some_and(|r| r != OrgRole::Guest)
                            && !space.members.contains_key(*uid)
                    })
                    .map(|uid| inner.person(uid))
                    .collect::<Vec<Person>>()
            } else {
                Vec::new()
            };
            (
                open,
                Some(addable),
                inner.orgs.get(&org_id).map(|o| o.name.clone()),
            )
        } else {
            (0, None, None)
        };
        Ok(to_value(&SpaceMembers {
            space_name: space.name.clone(),
            members,
            can_manage,
            open_invites: Some(open_invites),
            addable,
            organization_name,
        }))
    }

    fn space_members_add(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        let parsed: SpaceMemberInput = parse(input, "spaces.members.add")?;
        let space_id = parsed.space_id.as_str().to_owned();
        let target = parsed.user_id.as_str().to_owned();
        let user = actor.user_id.as_str().to_owned();
        let mut inner = self.lock();
        inner.require_space_owner(&space_id, &user)?;
        let org_id = inner.spaces[&space_id].org_id.clone();
        // Target must be a full member of the space's organization.
        match inner.org_role(&org_id, &target) {
            Some(r) if r != OrgRole::Guest => {}
            _ => return Err(not_found("Member not found")),
        }
        if inner.spaces[&space_id].members.contains_key(&target) {
            return Ok(to_value(&OkOutput { ok: true }));
        }
        let in_org = inner
            .spaces
            .values()
            .filter(|s| s.org_id == org_id && s.members.contains_key(&target))
            .count();
        if in_org >= MAX_SPACES_PER_MEMBER {
            return Err(bad_request("Space limit reached"));
        }
        if let Some(s) = inner.spaces.get_mut(&space_id) {
            s.members.insert(target, SpaceRole::Member);
        }
        Ok(to_value(&OkOutput { ok: true }))
    }

    fn depart_space(
        inner: &mut Inner,
        space_id: &str,
        departed: &str,
        fallback_owner: Option<&str>,
    ) {
        if inner.space_role(space_id, departed) == Some(SpaceRole::Owner) {
            inner.hand_over_space(space_id, departed, fallback_owner);
        } else if let Some(s) = inner.spaces.get_mut(space_id) {
            s.members.remove(departed);
        }
    }

    fn space_members_remove(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        let parsed: SpaceMemberInput = parse(input, "spaces.members.remove")?;
        let space_id = parsed.space_id.as_str().to_owned();
        let target = parsed.user_id.as_str().to_owned();
        let user = actor.user_id.as_str().to_owned();
        let mut inner = self.lock();
        inner.require_space_owner(&space_id, &user)?;
        let target_role = inner
            .space_role(&space_id, &target)
            .ok_or_else(|| not_found("Member not found"))?;
        if target == user || target_role == SpaceRole::Owner {
            return Err(bad_request("The space owner cannot be removed"));
        }
        let org_id = inner.spaces[&space_id].org_id.clone();
        Self::depart_space(&mut inner, &space_id, &target, None);
        Self::downgrade_if_spaceless(&mut inner, &org_id, &target);
        Ok(to_value(&OkOutput { ok: true }))
    }

    /// Offline cut of TS departSpace tail: with no space left in the
    /// org, a full member becomes a guest there (owner keeps role).
    fn downgrade_if_spaceless(inner: &mut Inner, org_id: &str, user_id: &str) {
        let still_in = inner
            .spaces
            .values()
            .any(|s| s.org_id == org_id && s.members.contains_key(user_id));
        if !still_in
            && let Some(org) = inner.orgs.get_mut(org_id)
            && org
                .members
                .get(user_id)
                .is_some_and(|r| *r == OrgRole::Member || *r == OrgRole::Admin)
        {
            org.members.insert(user_id.to_owned(), OrgRole::Guest);
        }
    }

    fn space_members_leave(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        let parsed: SpaceIdInput = parse(input, "spaces.members.leave")?;
        let space_id = parsed.space_id.as_str().to_owned();
        let user = actor.user_id.as_str().to_owned();
        let mut inner = self.lock();
        inner.require_space_member(&space_id, &user)?;
        if inner.space_role(&space_id, &user) == Some(SpaceRole::Owner) {
            return Err(bad_request(
                "The space owner cannot leave; delete the space instead",
            ));
        }
        let org_id = inner.spaces[&space_id].org_id.clone();
        Self::depart_space(&mut inner, &space_id, &user, None);
        Self::downgrade_if_spaceless(&mut inner, &org_id, &user);
        let active = if actor.space_id.as_str() == space_id {
            inner
                .fallback_space(&user)
                .ok_or_else(|| not_found("Space not found"))?
        } else {
            actor.space_id.as_str().to_owned()
        };
        Ok(to_value(&RemoveSpaceOutput {
            ok: true,
            active_space_id: id_of(&active),
        }))
    }

    fn space_invites_create(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        let parsed: InviteCreateInput = parse(input, "spaces.invites.create")?;
        let space_id = parsed.space_id.as_str().to_owned();
        let user = actor.user_id.as_str().to_owned();
        let mut inner = self.lock();
        inner.require_space_owner(&space_id, &user)?;
        let org_id = inner.spaces[&space_id].org_id.clone();
        if inner.org_role(&org_id, &user) == Some(OrgRole::Guest) {
            return Err(space_owner_required());
        }
        let now = now_secs();
        let open = inner
            .space_invites
            .iter()
            .filter(|i| i.space_id == space_id && i.accepted_by.is_none() && i.expires_at > now)
            .count();
        if open >= MAX_OPEN_SPACE_INVITES {
            return Err(bad_request(
                "Too many open invite links; wait for some to be used or expire",
            ));
        }
        let emailed = match &parsed.email {
            Some(raw) => {
                let email = valid_email(raw)
                    .ok_or_else(|| bad_request("spaces.invites.create input is invalid: email"))?;
                // TS requireInvitableAddress: allowed domain, or an
                // existing full member's address.
                let org = inner.orgs.get(&org_id).expect("org exists");
                let member_with_email = org.members.keys().any(|uid| {
                    inner
                        .org_role(&org_id, uid)
                        .is_some_and(|r| r != OrgRole::Guest)
                        && inner
                            .user_email(uid)
                            .is_some_and(|e| normalize_email(&e) == email)
                });
                if !email_matches_domains(&email, &org.allowed_domains) && !member_with_email {
                    return Err(forbidden(
                        "Only email addresses on this organization's allowed domains can be invited",
                    ));
                }
                Some(false) // offline: no email delivery wired
            }
            None => None,
        };
        inner.counter += 1;
        let token = format!(
            "invite_mem_{}_{:x}",
            inner.counter,
            ((now as u64) ^ (inner.counter.wrapping_mul(0x9e37_79b9)))
        );
        let expires_at = now + ORG_INVITE_TTL_SECS;
        inner.space_invites.push(SpaceInviteRecord {
            token: token.clone(),
            space_id: space_id.clone(),
            created_by: user.clone(),
            expires_at,
            accepted_by: None,
        });
        Ok(to_value(&SpaceInviteLink {
            url: format!("{WEB_ORIGIN}/invite/{token}"),
            expires_at: iso(expires_at),
            emailed,
        }))
    }

    /// TS `findInvite`: unknown/expired/used-by-other all answer the
    /// same NOT_FOUND; the user who claimed it may reopen their link.
    fn find_space_invite(
        inner: &Inner,
        actor_user: &str,
        token: &str,
    ) -> Result<(SpaceInviteRecord, bool), RpcError> {
        let now = now_secs();
        let invite = inner
            .space_invites
            .iter()
            .find(|i| i.token == token)
            .cloned()
            .ok_or_else(|| not_found("This invite link is invalid or has expired"))?;
        if !inner.spaces.contains_key(&invite.space_id) {
            return Err(not_found("This invite link is invalid or has expired"));
        }
        let already = inner
            .spaces
            .get(&invite.space_id)
            .is_some_and(|s| s.members.contains_key(actor_user));
        let open = invite.accepted_by.is_none() && invite.expires_at > now;
        let used_by_self = invite.accepted_by.as_deref() == Some(actor_user) && already;
        if !open && !used_by_self {
            return Err(not_found("This invite link is invalid or has expired"));
        }
        Ok((invite, already))
    }

    /// TS `enforceSpaceInviteDomain` (verified-email proof off offline).
    fn enforce_space_invite_domain(
        inner: &Inner,
        org_id: &str,
        actor: &Actor,
    ) -> Result<(), RpcError> {
        let org = inner.orgs.get(org_id).expect("org exists");
        if org.allowed_domains.is_empty() {
            return Ok(());
        }
        if inner
            .org_role(org_id, actor.user_id.as_str())
            .is_some_and(|r| r != OrgRole::Guest)
        {
            return Ok(());
        }
        if !email_matches_domains(&actor.email, &org.allowed_domains) {
            return Err(forbidden(
                "Your email domain is not allowed to join this organization",
            ));
        }
        Ok(())
    }

    fn space_invites_preview(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        let parsed: InviteTokenInput = parse(input, "spaces.invites.preview")?;
        if parsed.token.is_empty() || parsed.token.len() > 200 {
            return Err(bad_request(
                "spaces.invites.preview input is invalid: token",
            ));
        }
        let inner = self.lock();
        let (invite, already) =
            Self::find_space_invite(&inner, actor.user_id.as_str(), &parsed.token)?;
        let space = inner.spaces.get(&invite.space_id).expect("space exists");
        if !already {
            Self::enforce_space_invite_domain(&inner, &space.org_id.clone(), actor)?;
        }
        Ok(to_value(&SpaceInvitePreview {
            space_id: id_of(&invite.space_id),
            space_name: space.name.clone(),
            inviter_name: inner.person(&invite.created_by).name,
            already_member: already,
        }))
    }

    fn space_invites_accept(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        let parsed: InviteTokenInput = parse(input, "spaces.invites.accept")?;
        if parsed.token.is_empty() || parsed.token.len() > 200 {
            return Err(bad_request("spaces.invites.accept input is invalid: token"));
        }
        let user = actor.user_id.as_str().to_owned();
        let mut inner = self.lock();
        let (invite, already) = Self::find_space_invite(&inner, &user, &parsed.token)?;
        let space_id = invite.space_id.clone();
        if already {
            return Ok(to_value(&AcceptInviteOutput {
                space_id: id_of(&space_id),
            }));
        }
        let org_id = inner.spaces[&space_id].org_id.clone();
        Self::enforce_space_invite_domain(&inner, &org_id, actor)?;
        // Claim the link, then join (outside org -> guest there).
        for existing in inner
            .space_invites
            .iter_mut()
            .filter(|i| i.token == parsed.token && i.accepted_by.is_none())
        {
            existing.accepted_by = Some(user.clone());
        }
        if inner.org_role(&org_id, &user).is_none()
            && let Some(org) = inner.orgs.get_mut(&org_id)
        {
            org.members.insert(user.clone(), OrgRole::Guest);
        }
        if let Some(s) = inner.spaces.get_mut(&space_id) {
            s.members.insert(user.clone(), SpaceRole::Member);
        }
        Ok(to_value(&AcceptInviteOutput {
            space_id: id_of(&space_id),
        }))
    }

    fn space_invites_cancel(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        let parsed: SpaceIdInput = parse(input, "spaces.invites.cancel")?;
        let space_id = parsed.space_id.as_str();
        let user = actor.user_id.as_str();
        let mut inner = self.lock();
        inner.require_space_owner(space_id, user)?;
        inner
            .space_invites
            .retain(|i| !(i.space_id == space_id && i.accepted_by.is_none()));
        Ok(to_value(&OkOutput { ok: true }))
    }

    /// TS `managedOrganizationId`: the org of the actor's current
    /// space, only when they own/admin it (full membership).
    fn managed_org(inner: &Inner, actor: &Actor) -> Result<String, RpcError> {
        let space = inner
            .spaces
            .get(actor.space_id.as_str())
            .ok_or_else(admin_required)?;
        let role = inner.org_role(&space.org_id, actor.user_id.as_str());
        match role {
            Some(r) if r.manages() => Ok(space.org_id.clone()),
            _ => Err(admin_required()),
        }
    }

    fn login_dto(inner: &Inner, login: &VaultLoginRecord) -> OrganizationLogin {
        // Granted bots that are no longer active drop out (TS listLogins).
        let bot_ids = login
            .bot_ids
            .iter()
            .filter(|bid| {
                inner.bots.iter().any(|b| {
                    &b.id == *bid
                        && inner
                            .spaces
                            .get(&b.space_id)
                            .is_some_and(|s| s.org_id == login.org_id)
                })
            })
            .map(|bid| id_of(bid))
            .collect();
        OrganizationLogin {
            id: id_of(&login.id),
            origin: login.origin.clone(),
            name: login.name.clone(),
            bot_ids,
            has_session: login.has_session,
        }
    }

    fn sorted_logins(inner: &Inner, org_id: &str) -> Vec<OrganizationLogin> {
        let mut rows: Vec<&VaultLoginRecord> = inner
            .vault_logins
            .iter()
            .filter(|l| l.org_id == org_id)
            .collect();
        rows.sort_by(|a, b| a.name.cmp(&b.name).then(a.id.cmp(&b.id)));
        rows.iter().map(|l| Self::login_dto(inner, l)).collect()
    }

    /// TS `validateAgents`: deduped ids must be active bots of this
    /// org, or already granted on this login (`existing`).
    fn validate_agents(
        inner: &Inner,
        org_id: &str,
        ids: &[Id],
        existing: &[String],
    ) -> Result<Vec<String>, RpcError> {
        let mut deduped: Vec<String> = Vec::new();
        for id in ids {
            let s = id.as_str().to_owned();
            if !deduped.contains(&s) {
                deduped.push(s);
            }
        }
        if deduped.is_empty() {
            return Ok(deduped);
        }
        let mut active: Vec<String> = deduped
            .iter()
            .filter(|bid| {
                inner.bots.iter().any(|b| {
                    &b.id == *bid
                        && inner
                            .spaces
                            .get(&b.space_id)
                            .is_some_and(|s| s.org_id == org_id)
                })
            })
            .cloned()
            .collect();
        if deduped
            .iter()
            .any(|id| !active.contains(id) && !existing.contains(id))
        {
            return Err(bad_request("Choose active agents in this organization"));
        }
        // TS returns the active set (existing-but-inactive grants drop).
        active.sort();
        Ok(active)
    }

    fn find_login<'a>(
        inner: &'a Inner,
        org_id: &str,
        login_id: &str,
    ) -> Result<&'a VaultLoginRecord, RpcError> {
        inner
            .vault_logins
            .iter()
            .find(|l| l.org_id == org_id && l.id == login_id)
            .ok_or_else(|| not_found("Organization login not found"))
    }

    fn vault_settings(&self, actor: &Actor) -> Result<Value, RpcError> {
        let inner = self.lock();
        let org_id = Self::managed_org(&inner, actor)?;
        let mut agents: Vec<OrgVaultAgent> = inner
            .bots
            .iter()
            .filter(|b| {
                inner
                    .spaces
                    .get(&b.space_id)
                    .is_some_and(|s| s.org_id == org_id)
            })
            .map(|b| OrgVaultAgent {
                id: id_of(&b.id),
                name: b.name.clone(),
            })
            .collect();
        agents.sort_by(|a, b| a.name.cmp(&b.name).then(a.id.as_str().cmp(b.id.as_str())));
        Ok(to_value(&OrgVaultSettings {
            // Offline: no protected browser is wired.
            sign_in_available: false,
            agents,
            logins: Self::sorted_logins(&inner, &org_id),
        }))
    }

    fn vault_list(&self, actor: &Actor) -> Result<Value, RpcError> {
        let inner = self.lock();
        let org_id = Self::managed_org(&inner, actor)?;
        Ok(to_value(&Self::sorted_logins(&inner, &org_id)))
    }

    fn vault_create(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        let parsed: OrgVaultCreateLoginInput = parse(input, "organizations.vault.create")?;
        let origin = https_origin(&parsed.origin)
            .ok_or_else(|| bad_request("Enter an HTTPS site without credentials"))?;
        let name = parsed.name.trim();
        if name.is_empty() || name.chars().count() > 100 || parsed.bot_ids.len() > 100 {
            return Err(bad_request(
                "organizations.vault.create input is invalid: name or botIds",
            ));
        }
        let mut inner = self.lock();
        let org_id = Self::managed_org(&inner, actor)?;
        let bot_ids = Self::validate_agents(&inner, &org_id, &parsed.bot_ids, &[])?;
        let login_id = inner.next_id("login");
        let record = VaultLoginRecord {
            id: login_id.clone(),
            org_id: org_id.clone(),
            origin,
            name: name.to_owned(),
            bot_ids,
            has_session: false,
        };
        inner.vault_logins.push(record.clone());
        Ok(to_value(&Self::login_dto(&inner, &record)))
    }

    fn vault_set_agents(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        let parsed: OrgVaultSetAgentsInput = parse(input, "organizations.vault.setAgents")?;
        if parsed.bot_ids.len() > 100
            || parsed
                .expected_bot_ids
                .as_ref()
                .is_some_and(|v| v.len() > 100)
        {
            return Err(bad_request(
                "organizations.vault.setAgents input is invalid: botIds",
            ));
        }
        let login_id = parsed.login_id.as_str().to_owned();
        let mut inner = self.lock();
        let org_id = Self::managed_org(&inner, actor)?;
        let current = Self::find_login(&inner, &org_id, &login_id)?.clone();
        if let Some(expected) = &parsed.expected_bot_ids {
            let expected_set: Vec<String> =
                expected.iter().map(|i| i.as_str().to_owned()).collect();
            let current_dto = Self::login_dto(&inner, &current);
            let current_ids: Vec<String> = current_dto
                .bot_ids
                .iter()
                .map(|i| i.as_str().to_owned())
                .collect();
            if current_ids.len() != expected_set.len()
                || current_ids.iter().any(|id| !expected_set.contains(id))
            {
                return Err(conflict(
                    "Agent access changed. Reopen Manage access and try again.",
                ));
            }
        }
        let bot_ids = Self::validate_agents(&inner, &org_id, &parsed.bot_ids, &current.bot_ids)?;
        let record = inner
            .vault_logins
            .iter_mut()
            .find(|l| l.org_id == org_id && l.id == login_id)
            .expect("login exists");
        record.bot_ids = bot_ids;
        let record = record.clone();
        Ok(to_value(&Self::login_dto(&inner, &record)))
    }

    fn vault_remove(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        let parsed: OrgLoginIdInput = parse(input, "organizations.vault.remove")?;
        let login_id = parsed.login_id.as_str();
        let mut inner = self.lock();
        let org_id = Self::managed_org(&inner, actor)?;
        Self::find_login(&inner, &org_id, login_id)?;
        inner
            .vault_logins
            .retain(|l| !(l.org_id == org_id && l.id == login_id));
        Ok(to_value(&OkOutput { ok: true }))
    }

    fn vault_revoke_session(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        let parsed: OrgLoginIdInput = parse(input, "organizations.vault.revokeSession")?;
        let login_id = parsed.login_id.as_str().to_owned();
        let mut inner = self.lock();
        let org_id = Self::managed_org(&inner, actor)?;
        Self::find_login(&inner, &org_id, &login_id)?;
        let record = inner
            .vault_logins
            .iter_mut()
            .find(|l| l.org_id == org_id && l.id == login_id)
            .expect("login exists");
        record.has_session = false;
        let record = record.clone();
        Ok(to_value(&Self::login_dto(&inner, &record)))
    }

    fn vault_sign_in(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        let parsed: OrgVaultSignInInput = parse(input, "organizations.vault.signIn")?;
        // Contract shape first (zod signInPage + label/field limits):
        // https without port, labels 1..=300 trimmed, secrets 1..=4096.
        if https_origin(&parsed.url).is_none()
            || [
                parsed.username_label.as_str(),
                parsed.password_label.as_str(),
                parsed.submit_label.as_str(),
                parsed.success_heading.as_str(),
            ]
            .iter()
            .any(|s| s.trim().is_empty() || s.trim().chars().count() > 300)
            || parsed.username.is_empty()
            || parsed.username.len() > 4096
            || parsed.password.is_empty()
            || parsed.password.len() > 4096
        {
            return Err(bad_request("organizations.vault.signIn input is invalid"));
        }
        let inner = self.lock();
        let org_id = Self::managed_org(&inner, actor)?;
        // TS order: login lookup, then browser availability.
        Self::find_login(&inner, &org_id, parsed.login_id.as_str())?;
        Err(bad_request("Protected sign-in is unavailable"))
    }
}

/// Axum state for the organizations/spaces router.
#[derive(Clone)]
pub struct OrgsState {
    pub store: Arc<OrgsStore>,
}

fn unauthorized() -> RpcError {
    RpcError {
        code: "UNAUTHORIZED",
        message: "Unauthorized".into(),
        status: client_error_status(ClientErrorKind::Unauthorized),
    }
}

pub(crate) fn require_actor(actor: &Option<Extension<ActorContext>>) -> Result<Actor, RpcError> {
    actor
        .as_ref()
        .map(|Extension(ctx)| ctx.actor.clone())
        .ok_or_else(unauthorized)
}

/// Unwrap the oRPC `{"json": ...}` request envelope (bare JSON and
/// empty bodies accepted, mirroring `rpc::handle_rpc`).
pub(crate) fn envelope_input(body: &Bytes) -> Result<Value, RpcError> {
    if body.is_empty() {
        return Ok(Value::Null);
    }
    serde_json::from_slice::<Value>(body)
        .map(|value| value.get("json").cloned().unwrap_or(value))
        .map_err(|err| RpcError::bad_request(format!("Request body is not valid JSON: {err}")))
}

fn run_rpc(
    store: &OrgsStore,
    actor: &Option<Extension<ActorContext>>,
    body: &Bytes,
    path: &str,
) -> Response {
    let result = (|| -> Result<Value, RpcError> {
        let actor = require_actor(actor)?;
        let input = envelope_input(body)?;
        store.dispatch(&actor, path, &input)
    })();
    match result {
        Ok(output) => Json(json!({ "json": output })).into_response(),
        Err(err) => {
            let status =
                StatusCode::from_u16(err.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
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
    }
}

macro_rules! proc_handlers {
    ($($name:ident => $path:literal),* $(,)?) => {$(
        async fn $name(
            State(state): State<OrgsState>,
            actor: Option<Extension<ActorContext>>,
            body: Bytes,
        ) -> Response {
            run_rpc(&state.store, &actor, &body, $path)
        }
    )*};
}

proc_handlers! {
    orgs_list_h => "organizations/list",
    orgs_create_h => "organizations/create",
    orgs_rename_h => "organizations/rename",
    orgs_remove_h => "organizations/remove",
    org_members_list_h => "organizations/members/list",
    org_members_set_role_h => "organizations/members/setRole",
    org_members_remove_h => "organizations/members/remove",
    org_add_domain_h => "organizations/members/addAllowedDomain",
    org_remove_domain_h => "organizations/members/removeAllowedDomain",
    org_invites_create_h => "organizations/invitations/create",
    org_invites_cancel_h => "organizations/invitations/cancel",
    org_invites_preview_h => "organizations/invitations/preview",
    org_invites_accept_h => "organizations/invitations/accept",
    vault_settings_h => "organizations/vault/settings",
    vault_list_h => "organizations/vault/list",
    vault_create_h => "organizations/vault/create",
    vault_set_agents_h => "organizations/vault/setAgents",
    vault_remove_h => "organizations/vault/remove",
    vault_revoke_h => "organizations/vault/revokeSession",
    vault_sign_in_h => "organizations/vault/signIn",
    spaces_rename_h => "spaces/rename",
    spaces_remove_h => "spaces/remove",
    space_members_list_h => "spaces/members/list",
    space_members_add_h => "spaces/members/add",
    space_members_remove_h => "spaces/members/remove",
    space_members_leave_h => "spaces/members/leave",
    space_invites_create_h => "spaces/invites/create",
    space_invites_preview_h => "spaces/invites/preview",
    space_invites_accept_h => "spaces/invites/accept",
    space_invites_cancel_h => "spaces/invites/cancel",
}

/// Router over a caller-supplied store, without the auth guard:
/// handlers see no actor extension and answer typed 401.
pub fn router_with_store(store: Arc<OrgsStore>) -> Router {
    build_router(OrgsState { store }, None)
}

/// Router with the `signedIn` guard layered over these procedures.
pub fn router_with_store_and_guard(store: Arc<OrgsStore>, guard: SignedInGuard) -> Router {
    build_router(OrgsState { store }, Some(guard))
}

/// Seeded store + guard.
pub fn router_with_guard(guard: SignedInGuard) -> Router {
    router_with_store_and_guard(Arc::new(OrgsStore::new_seeded()), guard)
}

/// Router for the organizations/spaces procedures with a freshly
/// seeded store baked in (unguarded legacy mount, like `rpc_bts::router`).
pub fn router() -> Router {
    router_with_store(Arc::new(OrgsStore::new_seeded()))
}

fn build_router(state: OrgsState, guard: Option<SignedInGuard>) -> Router {
    let router = Router::new()
        .route("/rpc/organizations/list", post(orgs_list_h))
        .route("/rpc/organizations/create", post(orgs_create_h))
        .route("/rpc/organizations/rename", post(orgs_rename_h))
        .route("/rpc/organizations/remove", post(orgs_remove_h))
        .route("/rpc/organizations/members/list", post(org_members_list_h))
        .route(
            "/rpc/organizations/members/setRole",
            post(org_members_set_role_h),
        )
        .route(
            "/rpc/organizations/members/remove",
            post(org_members_remove_h),
        )
        .route(
            "/rpc/organizations/members/addAllowedDomain",
            post(org_add_domain_h),
        )
        .route(
            "/rpc/organizations/members/removeAllowedDomain",
            post(org_remove_domain_h),
        )
        .route(
            "/rpc/organizations/invitations/create",
            post(org_invites_create_h),
        )
        .route(
            "/rpc/organizations/invitations/cancel",
            post(org_invites_cancel_h),
        )
        .route(
            "/rpc/organizations/invitations/preview",
            post(org_invites_preview_h),
        )
        .route(
            "/rpc/organizations/invitations/accept",
            post(org_invites_accept_h),
        )
        .route("/rpc/organizations/vault/settings", post(vault_settings_h))
        .route("/rpc/organizations/vault/list", post(vault_list_h))
        .route("/rpc/organizations/vault/create", post(vault_create_h))
        .route(
            "/rpc/organizations/vault/setAgents",
            post(vault_set_agents_h),
        )
        .route("/rpc/organizations/vault/remove", post(vault_remove_h))
        .route(
            "/rpc/organizations/vault/revokeSession",
            post(vault_revoke_h),
        )
        .route("/rpc/organizations/vault/signIn", post(vault_sign_in_h))
        .route("/rpc/spaces/rename", post(spaces_rename_h))
        .route("/rpc/spaces/remove", post(spaces_remove_h))
        .route("/rpc/spaces/members/list", post(space_members_list_h))
        .route("/rpc/spaces/members/add", post(space_members_add_h))
        .route("/rpc/spaces/members/remove", post(space_members_remove_h))
        .route("/rpc/spaces/members/leave", post(space_members_leave_h))
        .route("/rpc/spaces/invites/create", post(space_invites_create_h))
        .route("/rpc/spaces/invites/preview", post(space_invites_preview_h))
        .route("/rpc/spaces/invites/accept", post(space_invites_accept_h))
        .route("/rpc/spaces/invites/cancel", post(space_invites_cancel_h))
        .with_state(state);
    match guard {
        Some(guard) => router.layer(middleware::from_fn_with_state(guard, signed_in_guard)),
        None => router,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    use axum::http::Request;
    use tower::ServiceExt;

    use crate::auth_guard::ActorResolver;

    fn actor(user: &str, space: &str, email: &str) -> Actor {
        Actor {
            user_id: id_of(user),
            space_id: id_of(space),
            email: email.into(),
            is_deployment_owner: false,
        }
    }
    fn owner() -> Actor {
        actor("user_owner", "space_fixture", "olivia@example.com")
    }
    fn admin() -> Actor {
        actor("user_admin", "space_fixture", "ada@example.com")
    }
    fn member() -> Actor {
        actor("user_member", "space_fixture", "mia@example.com")
    }
    fn outsider() -> Actor {
        actor("user_outsider", "org_third", "omar@other.test")
    }
    fn newbie() -> Actor {
        actor("user_newbie", "space_fixture", "invitee@invite.test")
    }

    fn call(store: &OrgsStore, actor: &Actor, path: &str, input: Value) -> Result<Value, RpcError> {
        store.dispatch(actor, path, &input)
    }

    #[test]
    fn org_list_create_rename_rules() {
        let store = OrgsStore::new_seeded();
        let list = call(&store, &owner(), "organizations/list", json!(null)).unwrap();
        assert_eq!(list["activeOrganizationId"], "org_fixture");
        let orgs = list["organizations"].as_array().unwrap();
        assert_eq!(orgs.len(), 2);
        assert_eq!(orgs[0]["id"], "org_fixture");
        assert_eq!(orgs[0]["role"], "owner");
        assert_eq!(orgs[0]["canManage"], true);
        assert_eq!(orgs[0]["memberCount"], 3);
        assert_eq!(orgs[0]["defaultSpaceId"], "space_fixture");

        let created = call(
            &store,
            &owner(),
            "organizations/create",
            json!({"name": "  Ventures "}),
        )
        .unwrap();
        assert_eq!(created["name"], "Ventures");
        assert_eq!(created["defaultSpaceId"], created["id"]);

        let renamed = call(
            &store,
            &owner(),
            "organizations/rename",
            json!({"organizationId": "org_fixture", "name": "Acme Two"}),
        )
        .unwrap();
        assert_eq!(renamed["name"], "Acme Two");

        // Admin (non-owner) rename is isolation NOT_FOUND in TS.
        let err = call(
            &store,
            &admin(),
            "organizations/rename",
            json!({"organizationId": "org_fixture", "name": "Nope"}),
        )
        .unwrap_err();
        assert_eq!(err.code, "NOT_FOUND");

        for bad in ["", "   ", "!!!"] {
            let err = call(
                &store,
                &owner(),
                "organizations/create",
                json!({"name": bad}),
            )
            .unwrap_err();
            assert_eq!(err.code, "BAD_REQUEST", "{bad:?}");
        }
        let err = call(
            &store,
            &owner(),
            "organizations/create",
            json!({"name": "x".repeat(61)}),
        )
        .unwrap_err();
        assert_eq!(err.code, "BAD_REQUEST");
    }

    #[test]
    fn org_remove_rules() {
        let store = OrgsStore::new_seeded();
        // Shared org cannot be deleted.
        let err = call(
            &store,
            &owner(),
            "organizations/remove",
            json!({"organizationId": "org_fixture"}),
        )
        .unwrap_err();
        assert_eq!(err.code, "BAD_REQUEST");
        assert!(err.message.contains("other members"));
        // Sole-owned second org can; lands back on the fixture space.
        let out = call(
            &store,
            &owner(),
            "organizations/remove",
            json!({"organizationId": "org_second"}),
        )
        .unwrap();
        assert_eq!(out["ok"], true);
        assert_eq!(out["activeSpaceId"], "space_fixture");
        // Outsider's only org cannot be deleted.
        let err = call(
            &store,
            &outsider(),
            "organizations/remove",
            json!({"organizationId": "org_third"}),
        )
        .unwrap_err();
        assert_eq!(err.code, "BAD_REQUEST");
        // Non-owner sees nothing.
        let err = call(
            &store,
            &outsider(),
            "organizations/remove",
            json!({"organizationId": "org_fixture"}),
        )
        .unwrap_err();
        assert_eq!(err.code, "NOT_FOUND");
    }

    #[test]
    fn org_members_roles_domains_and_removal() {
        let store = OrgsStore::new_seeded();
        let listed = call(
            &store,
            &owner(),
            "organizations/members/list",
            json!({"organizationId": "org_fixture"}),
        )
        .unwrap();
        assert_eq!(listed["canManage"], true);
        let members = listed["members"].as_array().unwrap();
        assert_eq!(members[0]["userId"], "user_owner");
        assert_eq!(members[0]["role"], "owner");
        assert_eq!(members[0]["manageable"], false);
        assert_eq!(members[0]["roleChangeable"], false);
        // Guest Gina is not listed until she owns a space.
        assert!(!members.iter().any(|m| m["userId"] == "user_guest"));
        let invs = listed["invitations"].as_array().unwrap();
        assert_eq!(invs.len(), 1);
        assert_eq!(invs[0]["id"], "inv_seed");
        assert!(invs[0]["url"].as_str().unwrap().contains("/join/inv_seed"));

        // Plain member: no manage, no invitations leaked.
        let member_view = call(
            &store,
            &member(),
            "organizations/members/list",
            json!({"organizationId": "org_fixture"}),
        )
        .unwrap();
        assert_eq!(member_view["canManage"], false);
        assert_eq!(member_view["invitations"].as_array().unwrap().len(), 0);

        // Outsider: isolation 404.
        let err = call(
            &store,
            &outsider(),
            "organizations/members/list",
            json!({"organizationId": "org_fixture"}),
        )
        .unwrap_err();
        assert_eq!(err.code, "NOT_FOUND");

        // setRole: member cannot, owner can; owner target refused.
        let err = call(
            &store,
            &member(),
            "organizations/members/setRole",
            json!({"organizationId": "org_fixture", "userId": "user_admin", "role": "member"}),
        )
        .unwrap_err();
        assert_eq!(err.code, "FORBIDDEN");
        let err = call(
            &store,
            &owner(),
            "organizations/members/setRole",
            json!({"organizationId": "org_fixture", "userId": "user_owner", "role": "admin"}),
        )
        .unwrap_err();
        assert_eq!(err.code, "BAD_REQUEST");
        let err = call(
            &store,
            &owner(),
            "organizations/members/setRole",
            json!({"organizationId": "org_fixture", "userId": "user_ghost", "role": "admin"}),
        )
        .unwrap_err();
        assert_eq!(err.code, "NOT_FOUND");
        call(
            &store,
            &owner(),
            "organizations/members/setRole",
            json!({"organizationId": "org_fixture", "userId": "user_member", "role": "admin"}),
        )
        .unwrap();
        // Removing the owner (by an admin, not self) is BAD_REQUEST.
        let err = call(
            &store,
            &admin(),
            "organizations/members/remove",
            json!({"organizationId": "org_fixture", "userId": "user_owner"}),
        )
        .unwrap_err();
        assert_eq!(err.code, "BAD_REQUEST");
        // Demoting an admin cancels invitations they sent.
        call(
            &store,
            &admin(),
            "organizations/invitations/create",
            json!({"organizationId": "org_fixture", "email": "temp@invite.test"}),
        )
        .unwrap();
        call(
            &store,
            &owner(),
            "organizations/members/setRole",
            json!({"organizationId": "org_fixture", "userId": "user_admin", "role": "member"}),
        )
        .unwrap();
        let listed = call(
            &store,
            &owner(),
            "organizations/members/list",
            json!({"organizationId": "org_fixture"}),
        )
        .unwrap();
        assert!(
            !listed["invitations"]
                .as_array()
                .unwrap()
                .iter()
                .any(|i| i["email"] == "temp@invite.test")
        );

        // Allowed domains.
        let out = call(
            &store,
            &owner(),
            "organizations/members/addAllowedDomain",
            json!({"organizationId": "org_fixture", "domain": " @Example.COM "}),
        )
        .unwrap();
        assert_eq!(out["allowedDomains"], json!(["example.com"]));
        let out = call(
            &store,
            &owner(),
            "organizations/members/addAllowedDomain",
            json!({"organizationId": "org_fixture", "domain": "example.com"}),
        )
        .unwrap();
        assert_eq!(out["allowedDomains"], json!(["example.com"]));
        let err = call(
            &store,
            &owner(),
            "organizations/members/addAllowedDomain",
            json!({"organizationId": "org_fixture", "domain": "not a domain"}),
        )
        .unwrap_err();
        assert_eq!(err.code, "BAD_REQUEST");
        // user_admin was demoted to plain member above: still forbidden.
        let err = call(
            &store,
            &admin(),
            "organizations/members/addAllowedDomain",
            json!({"organizationId": "org_fixture", "domain": "x.test"}),
        )
        .unwrap_err();
        assert_eq!(err.code, "FORBIDDEN");
        let out = call(
            &store,
            &owner(),
            "organizations/members/removeAllowedDomain",
            json!({"organizationId": "org_fixture", "domain": "EXAMPLE.com"}),
        )
        .unwrap();
        assert_eq!(out["allowedDomains"], json!([]));

        // Member removal: self-removal is admin-required in TS (that
        // check runs before the owner-target check), member goes.
        let err = call(
            &store,
            &owner(),
            "organizations/members/remove",
            json!({"organizationId": "org_fixture", "userId": "user_owner"}),
        )
        .unwrap_err();
        assert_eq!(err.code, "FORBIDDEN");
        call(
            &store,
            &owner(),
            "organizations/members/remove",
            json!({"organizationId": "org_fixture", "userId": "user_member"}),
        )
        .unwrap();
        let listed = call(
            &store,
            &owner(),
            "organizations/members/list",
            json!({"organizationId": "org_fixture"}),
        )
        .unwrap();
        assert!(
            !listed["members"]
                .as_array()
                .unwrap()
                .iter()
                .any(|m| m["userId"] == "user_member")
        );
    }

    #[test]
    fn org_invitation_lifecycle() {
        let store = OrgsStore::new_seeded();
        // Seeded invitation previews + accepts for the invitee address.
        let preview = call(
            &store,
            &newbie(),
            "organizations/invitations/preview",
            json!({"invitationId": "inv_seed"}),
        )
        .unwrap();
        assert_eq!(preview["organizationName"], "Acme");
        assert_eq!(preview["inviterName"], "Olivia Owner");
        let err = call(
            &store,
            &member(),
            "organizations/invitations/preview",
            json!({"invitationId": "inv_seed"}),
        )
        .unwrap_err();
        assert_eq!(err.code, "FORBIDDEN");

        let joined = call(
            &store,
            &newbie(),
            "organizations/invitations/accept",
            json!({"invitationId": "inv_seed"}),
        )
        .unwrap();
        assert!(
            joined["spaceId"]
                .as_str()
                .unwrap()
                .starts_with("space_mem_")
        );
        // Single use: a second accept is one indistinguishable 404.
        let err = call(
            &store,
            &newbie(),
            "organizations/invitations/accept",
            json!({"invitationId": "inv_seed"}),
        )
        .unwrap_err();
        assert_eq!(err.code, "NOT_FOUND");

        // Create + renew + cancel.
        let first = call(
            &store,
            &owner(),
            "organizations/invitations/create",
            json!({"organizationId": "org_fixture", "email": "Fresh@Invite.Test"}),
        )
        .unwrap();
        assert_eq!(first["emailed"], false);
        assert!(first["url"].as_str().unwrap().contains("/join/"));
        let second = call(
            &store,
            &owner(),
            "organizations/invitations/create",
            json!({"organizationId": "org_fixture", "email": "fresh@invite.test"}),
        )
        .unwrap();
        assert_ne!(first["url"], second["url"]);
        let second_id = second["url"].as_str().unwrap().rsplit('/').next().unwrap();
        call(
            &store,
            &owner(),
            "organizations/invitations/cancel",
            json!({"organizationId": "org_fixture", "invitationId": second_id}),
        )
        .unwrap();
        let fresh = actor("user_fresh", "space_fixture", "fresh@invite.test");
        let err = call(
            &store,
            &fresh,
            "organizations/invitations/accept",
            json!({"invitationId": second_id}),
        )
        .unwrap_err();
        assert_eq!(err.code, "NOT_FOUND");

        // Already a member -> CONFLICT; plain member cannot invite.
        let err = call(
            &store,
            &owner(),
            "organizations/invitations/create",
            json!({"organizationId": "org_fixture", "email": "ada@example.com"}),
        )
        .unwrap_err();
        assert_eq!(err.code, "CONFLICT");
        let err = call(
            &store,
            &member(),
            "organizations/invitations/create",
            json!({"organizationId": "org_fixture", "email": "x@invite.test"}),
        )
        .unwrap_err();
        assert_eq!(err.code, "FORBIDDEN");
        let err = call(
            &store,
            &owner(),
            "organizations/invitations/create",
            json!({"organizationId": "org_fixture", "email": "not-an-email"}),
        )
        .unwrap_err();
        assert_eq!(err.code, "BAD_REQUEST");
    }

    #[test]
    fn space_members_invites_and_lifecycle() {
        let store = OrgsStore::new_seeded();
        let listed = call(
            &store,
            &owner(),
            "spaces/members/list",
            json!({"spaceId": "space_shared"}),
        )
        .unwrap();
        assert_eq!(listed["spaceName"], "Shared");
        assert_eq!(listed["canManage"], true);
        assert_eq!(listed["openInvites"], 1);
        let addable = listed["addable"].as_array().unwrap();
        assert!(addable.iter().any(|p| p["userId"] == "user_admin"));
        assert_eq!(listed["members"][0]["role"], "owner");

        // Non-owner view hides manage extras.
        let member_view = call(
            &store,
            &member(),
            "spaces/members/list",
            json!({"spaceId": "space_shared"}),
        )
        .unwrap();
        assert_eq!(member_view["canManage"], false);
        assert_eq!(member_view["openInvites"], 0);
        assert!(member_view.get("addable").is_none());

        // Add: owner only, full org members only, idempotent.
        call(
            &store,
            &owner(),
            "spaces/members/add",
            json!({"spaceId": "space_shared", "userId": "user_admin"}),
        )
        .unwrap();
        call(
            &store,
            &owner(),
            "spaces/members/add",
            json!({"spaceId": "space_shared", "userId": "user_admin"}),
        )
        .unwrap();
        let err = call(
            &store,
            &member(),
            "spaces/members/add",
            json!({"spaceId": "space_shared", "userId": "user_guest"}),
        )
        .unwrap_err();
        assert_eq!(err.code, "FORBIDDEN");
        let err = call(
            &store,
            &owner(),
            "spaces/members/add",
            json!({"spaceId": "space_shared", "userId": "user_outsider"}),
        )
        .unwrap_err();
        assert_eq!(err.code, "NOT_FOUND");

        // Seeded invite: outsider previews + accepts as guest, link spent.
        let preview = call(
            &store,
            &outsider(),
            "spaces/invites/preview",
            json!({"token": "invite_seed_token"}),
        )
        .unwrap();
        assert_eq!(preview["spaceId"], "space_shared");
        assert_eq!(preview["alreadyMember"], false);
        let joined = call(
            &store,
            &outsider(),
            "spaces/invites/accept",
            json!({"token": "invite_seed_token"}),
        )
        .unwrap();
        assert_eq!(joined["spaceId"], "space_shared");
        let listed = call(
            &store,
            &owner(),
            "spaces/members/list",
            json!({"spaceId": "space_shared"}),
        )
        .unwrap();
        let guest = listed["members"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["userId"] == "user_outsider")
            .expect("outsider joined");
        assert_eq!(guest["guest"], true);
        // Used by self reopens; used for anyone else is gone.
        call(
            &store,
            &outsider(),
            "spaces/invites/accept",
            json!({"token": "invite_seed_token"}),
        )
        .unwrap();
        let err = call(
            &store,
            &newbie(),
            "spaces/invites/accept",
            json!({"token": "invite_seed_token"}),
        )
        .unwrap_err();
        assert_eq!(err.code, "NOT_FOUND");
        let err = call(
            &store,
            &newbie(),
            "spaces/invites/preview",
            json!({"token": "nope"}),
        )
        .unwrap_err();
        assert_eq!(err.code, "NOT_FOUND");

        // Create + cancel a fresh link.
        let link = call(
            &store,
            &owner(),
            "spaces/invites/create",
            json!({"spaceId": "space_shared"}),
        )
        .unwrap();
        let token = link["url"]
            .as_str()
            .unwrap()
            .rsplit('/')
            .next()
            .unwrap()
            .to_owned();
        assert!(link.get("emailed").is_none());
        let err = call(
            &store,
            &member(),
            "spaces/invites/cancel",
            json!({"spaceId": "space_shared"}),
        )
        .unwrap_err();
        assert_eq!(err.code, "FORBIDDEN");
        call(
            &store,
            &owner(),
            "spaces/invites/cancel",
            json!({"spaceId": "space_shared"}),
        )
        .unwrap();
        let err = call(
            &store,
            &newbie(),
            "spaces/invites/accept",
            json!({"token": token}),
        )
        .unwrap_err();
        assert_eq!(err.code, "NOT_FOUND");

        // Remove + leave rules.
        let err = call(
            &store,
            &owner(),
            "spaces/members/remove",
            json!({"spaceId": "space_shared", "userId": "user_owner"}),
        )
        .unwrap_err();
        assert_eq!(err.code, "BAD_REQUEST");
        call(
            &store,
            &owner(),
            "spaces/members/remove",
            json!({"spaceId": "space_shared", "userId": "user_admin"}),
        )
        .unwrap();
        let shared_member = actor("user_member", "space_shared", "mia@example.com");
        let err = call(
            &store,
            &owner(),
            "spaces/members/leave",
            json!({"spaceId": "space_shared"}),
        )
        .unwrap_err();
        assert_eq!(err.code, "BAD_REQUEST");
        let left = call(
            &store,
            &shared_member,
            "spaces/members/leave",
            json!({"spaceId": "space_shared"}),
        )
        .unwrap();
        assert_eq!(left["activeSpaceId"], "space_fixture");
    }

    #[test]
    fn space_rename_and_remove_rules() {
        let store = OrgsStore::new_seeded();
        let renamed = call(
            &store,
            &owner(),
            "spaces/rename",
            json!({"spaceId": "space_shared", "name": "Team Room"}),
        )
        .unwrap();
        assert_eq!(renamed["name"], "Team Room");
        let err = call(
            &store,
            &member(),
            "spaces/rename",
            json!({"spaceId": "space_shared", "name": "Nope"}),
        )
        .unwrap_err();
        assert_eq!(err.code, "FORBIDDEN");
        let err = call(
            &store,
            &outsider(),
            "spaces/rename",
            json!({"spaceId": "space_shared", "name": "Nope"}),
        )
        .unwrap_err();
        assert_eq!(err.code, "NOT_FOUND");
        let err = call(
            &store,
            &owner(),
            "spaces/rename",
            json!({"spaceId": "space_shared", "name": "  "}),
        )
        .unwrap_err();
        assert_eq!(err.code, "BAD_REQUEST");

        let err = call(
            &store,
            &member(),
            "spaces/remove",
            json!({"spaceId": "space_shared"}),
        )
        .unwrap_err();
        assert_eq!(err.code, "FORBIDDEN");
        let err = call(
            &store,
            &owner(),
            "spaces/remove",
            json!({"spaceId": "space_fixture"}),
        )
        .unwrap_err();
        assert_eq!(err.code, "BAD_REQUEST");
        assert!(err.message.contains("default"));
        let out = call(
            &store,
            &owner(),
            "spaces/remove",
            json!({"spaceId": "space_shared"}),
        )
        .unwrap();
        assert_eq!(out["activeSpaceId"], "space_fixture");
    }

    #[test]
    fn vault_login_lifecycle() {
        let store = OrgsStore::new_seeded();
        let settings = call(
            &store,
            &owner(),
            "organizations/vault/settings",
            json!(null),
        )
        .unwrap();
        assert_eq!(settings["signInAvailable"], false);
        assert!(
            settings["agents"]
                .as_array()
                .unwrap()
                .iter()
                .any(|a| a["id"] == "bot_fixture_chief")
        );
        assert_eq!(settings["logins"][0]["id"], "login_fixture");
        assert_eq!(settings["logins"][0]["hasSession"], false);
        let err = call(
            &store,
            &member(),
            "organizations/vault/settings",
            json!(null),
        )
        .unwrap_err();
        assert_eq!(err.code, "FORBIDDEN");

        let created = call(
            &store,
            &owner(),
            "organizations/vault/create",
            json!({"origin": "https://Example.com/login?next=/x", "name": "Example login", "botIds": ["bot_fixture_helper", "bot_fixture_helper"]}),
        )
        .unwrap();
        assert_eq!(created["origin"], "https://example.com");
        assert_eq!(created["botIds"], json!(["bot_fixture_helper"]));
        let login_id = created["id"].as_str().unwrap().to_owned();

        // Cross-org agent and non-https origins are refused.
        let err = call(
            &store,
            &owner(),
            "organizations/vault/create",
            json!({"origin": "https://x.test", "name": "X", "botIds": ["bot_second"]}),
        )
        .unwrap_err();
        assert_eq!(err.code, "BAD_REQUEST");
        let err = call(
            &store,
            &owner(),
            "organizations/vault/create",
            json!({"origin": "http://x.test", "name": "X", "botIds": []}),
        )
        .unwrap_err();
        assert_eq!(err.code, "BAD_REQUEST");

        // Optimistic-concurrency conflict, then a clean setAgents.
        let err = call(
            &store,
            &owner(),
            "organizations/vault/setAgents",
            json!({"loginId": login_id, "botIds": ["bot_fixture_chief"], "expectedBotIds": ["bot_fixture_chief"]}),
        )
        .unwrap_err();
        assert_eq!(err.code, "CONFLICT");
        let updated = call(
            &store,
            &owner(),
            "organizations/vault/setAgents",
            json!({"loginId": login_id, "botIds": ["bot_fixture_chief", "bot_fixture_helper"], "expectedBotIds": ["bot_fixture_helper"]}),
        )
        .unwrap();
        assert_eq!(
            updated["botIds"],
            json!(["bot_fixture_chief", "bot_fixture_helper"])
        );

        let revoked = call(
            &store,
            &owner(),
            "organizations/vault/revokeSession",
            json!({"loginId": login_id}),
        )
        .unwrap();
        assert_eq!(revoked["hasSession"], false);

        // Offline sign-in: unavailable after the login lookup.
        let err = call(
            &store,
            &owner(),
            "organizations/vault/signIn",
            json!({"loginId": login_id, "url": "https://example.com/signin", "usernameLabel": "Email", "username": "a@b.test", "passwordLabel": "Password", "password": "secret", "submitLabel": "Sign in", "successHeading": "Welcome"}),
        )
        .unwrap_err();
        assert_eq!(err.code, "BAD_REQUEST");
        assert!(err.message.contains("unavailable"));
        let err = call(
            &store,
            &owner(),
            "organizations/vault/signIn",
            json!({"loginId": "login_missing", "url": "https://example.com/signin", "usernameLabel": "Email", "username": "a@b.test", "passwordLabel": "Password", "password": "secret", "submitLabel": "Sign in", "successHeading": "Welcome"}),
        )
        .unwrap_err();
        assert_eq!(err.code, "NOT_FOUND");

        call(
            &store,
            &owner(),
            "organizations/vault/remove",
            json!({"loginId": login_id}),
        )
        .unwrap();
        let err = call(
            &store,
            &owner(),
            "organizations/vault/remove",
            json!({"loginId": login_id}),
        )
        .unwrap_err();
        assert_eq!(err.code, "NOT_FOUND");
    }

    #[tokio::test]
    async fn guarded_router_requires_actor_and_dispatches() {
        use axum::body::Body;
        use axum::http::StatusCode;

        let store = Arc::new(OrgsStore::new_seeded());
        let ctx = ActorContext {
            actor: owner(),
            session_id: Some("session_1".into()),
            space_paused: Some(false),
            user_labs: vec![],
            browser_session_cookie: None,
            native_session_id: None,
        };
        let mut tokens = HashMap::new();
        tokens.insert("tok1".to_owned(), ctx);
        let guard = SignedInGuard::new(ActorResolver::static_map(tokens));
        let app = router_with_store_and_guard(store, guard);

        async fn post(
            app: &Router,
            token: Option<&str>,
            path: &str,
            body: Value,
        ) -> (StatusCode, Value) {
            let mut builder = Request::builder()
                .method("POST")
                .uri(path)
                .header("content-type", "application/json")
                .header("x-rakazo-space-id", "space_fixture");
            if let Some(t) = token {
                builder = builder.header("authorization", format!("Bearer {t}"));
            }
            let response = app
                .clone()
                .oneshot(
                    builder
                        .body(Body::from(body.to_string()))
                        .expect("request builds"),
                )
                .await
                .expect("router responds");
            let status = response.status();
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .expect("read body");
            (
                status,
                serde_json::from_slice(&bytes).expect("body is JSON"),
            )
        }

        let (status, body) = post(
            &app,
            Some("tok1"),
            "/rpc/organizations/members/list",
            json!({"json": {"organizationId": "org_fixture"}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["members"][0]["userId"], "user_owner");

        let (status, body) = post(
            &app,
            None,
            "/rpc/organizations/members/list",
            json!({"json": {"organizationId": "org_fixture"}}),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(body["code"], "UNAUTHORIZED");

        // Unguarded mount answers typed 401, never fixtures.
        let open = router();
        let (status, body) = post(
            &open,
            None,
            "/rpc/organizations/list",
            json!({"json": null}),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(body["code"], "UNAUTHORIZED");
    }
}
