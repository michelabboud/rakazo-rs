//! TS source: ~/projects/rakazo/packages/db/src/database/row-security.ts
//! TS test source: ~/projects/rakazo/packages/db/src/database/row-security.test.ts
//!
//! Row-level security context: who a database operation runs for, the
//! `app.*` session/transaction settings that carry it to Postgres, the
//! bypass key that proves a system context, and the protected-model list.
//!
//! It provides settings, key derivation, and a probe for the system policy
//! on a live connection. Recorded cuts
//! against row-security.ts, deferred to executor/pool wiring:
//! - `installDbContext` pool-connect wrapping and the `applied` per-client
//!   cache: the sqlx analogue is a pool `after_acquire` hook (pool.rs).
//! - `runAsSystemInTransaction` execution (WeakSet tracking): builders for
//!   its save/restore statements are here; driving them is executor work.
//! - `withRowLevelSecurity` Prisma extension (`$allOperations`, findUnique
//!   rewrite, batch-transaction rejection, `missingContext` logging): there
//!   is no Prisma in Rust — sqlx statements are eager, so the need it
//!   papers over does not arise. Its timeouts are kept as constants below.
//! - `AsyncLocalStorage` context propagation (`runAsTenant`/`runAsSystem`):
//!   callers pass [`DbContext`] explicitly to these builders until a
//!   task-local carrier is wired into the executor.

/// Bypass proof message, row-security.ts `rlsBypassKey`.
pub const RLS_BYPASS_MESSAGE: &str = "rakazo rls bypass";
/// row-security.ts hard-codes vault access version `'1'` in both SQL forms.
pub const VAULT_ACCESS_VERSION: &str = "1";
/// row-security.ts `WRAPPED_OPERATION_OPTIONS.maxWait`.
pub const WRAPPED_OPERATION_MAX_WAIT_MS: u64 = 10_000;
/// row-security.ts `WRAPPED_OPERATION_OPTIONS.timeout`.
pub const WRAPPED_OPERATION_TIMEOUT_MS: u64 = 300_000;

/// Who a database operation runs for. Mirrors TS `DbContext` (spaceId /
/// userId become `space_id` / `user_id`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DbContext {
    /// Rows are limited to one Space (and, for user-owned rows, one user).
    Tenant {
        /// TS `spaceId`.
        space_id: String,
        /// TS `userId`.
        user_id: String,
    },
    /// An explicit, named bypass for work that legitimately spans tenants.
    System {
        /// Why the bypass is taken; `grep -rn "DbContext::System"` lists the
        /// call sites, as `runAsSystem(` did in TS.
        reason: String,
    },
}

impl DbContext {
    /// TS `runAsTenant({ spaceId, userId }, fn)` context value.
    pub fn tenant(space_id: impl Into<String>, user_id: impl Into<String>) -> Self {
        DbContext::Tenant {
            space_id: space_id.into(),
            user_id: user_id.into(),
        }
    }

    /// TS `runAsSystem(reason, fn)` context value.
    pub fn system(reason: impl Into<String>) -> Self {
        DbContext::System {
            reason: reason.into(),
        }
    }
}

/// TS `Settings = [spaceId, userId, bypass: "on" | "off", bypassKey]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RowSecuritySettings {
    /// `app.space_id` value.
    pub space_id: String,
    /// `app.user_id` value.
    pub user_id: String,
    /// True renders TS `"on"`, false renders `"off"` for `app.rls_bypass`.
    pub bypass_on: bool,
    /// `app.rls_bypass_key` value (empty unless system).
    pub bypass_key: String,
}

impl RowSecuritySettings {
    /// TS bypass flag rendering: `"on"` or `"off"`.
    pub fn bypass(&self) -> &'static str {
        if self.bypass_on { "on" } else { "off" }
    }

    /// Bound parameters in TS placeholder order ($1..$4): space_id, user_id,
    /// bypass, bypass_key. `app.vault_access_version` stays the literal `'1'`
    /// inside the SQL, exactly as in TS.
    pub fn params(&self) -> [&str; 4] {
        [
            &self.space_id,
            &self.user_id,
            self.bypass(),
            &self.bypass_key,
        ]
    }

    /// TS `settings.join("\u0000")` cache key for the per-connection applied
    /// settings check in `applySettings`.
    pub fn dedup_key(&self) -> String {
        self.params().join("\u{0}")
    }
}

/// TS `settingsFor(context, bypassKey)`: tenant sets space/user and no
/// bypass; system clears both ids and turns the bypass on with the key;
/// no context clears everything with the bypass off.
pub fn settings_for(context: Option<&DbContext>, bypass_key: &str) -> RowSecuritySettings {
    match context {
        Some(DbContext::Tenant { space_id, user_id }) => RowSecuritySettings {
            space_id: space_id.clone(),
            user_id: user_id.clone(),
            bypass_on: false,
            bypass_key: String::new(),
        },
        Some(DbContext::System { .. }) => RowSecuritySettings {
            space_id: String::new(),
            user_id: String::new(),
            bypass_on: true,
            bypass_key: bypass_key.to_owned(),
        },
        None => RowSecuritySettings {
            space_id: String::new(),
            user_id: String::new(),
            bypass_on: false,
            bypass_key: String::new(),
        },
    }
}

/// TS `LOCAL_SETTINGS`: transaction-local (`set_config(..., true)`) form,
/// used inside an interactive transaction. Parameters are $1..$4 in
/// [`RowSecuritySettings::params`] order.
pub const LOCAL_SETTINGS_SQL: &str = "SELECT set_config('app.space_id', $1, true), set_config('app.user_id', $2, true), set_config('app.rls_bypass', $3, true), set_config('app.rls_bypass_key', $4, true), set_config('app.vault_access_version', '1', true)";

/// TS `SET_SESSION`: session-level (`set_config(..., false)`) form, used on
/// pool checkout. Parameters are $1..$4 in [`RowSecuritySettings::params`]
/// order.
pub const SET_SESSION_SQL: &str = "SELECT set_config('app.space_id', $1, false), set_config('app.user_id', $2, false), set_config('app.rls_bypass', $3, false), set_config('app.rls_bypass_key', $4, false), set_config('app.vault_access_version', '1', false)";

/// Verify the TypeScript system policy and key for the effective database role.
/// Tables without row-level security for this login need no bypass.
pub async fn system_policies_allow(
    conn: &mut sqlx::PgConnection,
    tables: &[&str],
) -> Result<bool, sqlx::Error> {
    // A valid key only helps if the login can use the system policy on every protected table.
    let (restricted, has_system_policies): (bool, bool) = sqlx::query_as(
        "WITH protected AS (
             SELECT pg_catalog.to_regclass(name) AS relation
             FROM unnest($1::text[]) t(name)
             WHERE pg_catalog.row_security_active(pg_catalog.to_regclass(name))
         ), applicable AS (
             SELECT p.* FROM pg_catalog.pg_policy p JOIN protected r ON p.polrelid = r.relation
             WHERE EXISTS (
                 SELECT FROM unnest(p.polroles) AS roles(role)
                 WHERE CASE WHEN role = 0 THEN true ELSE pg_catalog.pg_has_role(role, 'USAGE') END)
         )
         SELECT EXISTS (SELECT FROM protected),
                NOT EXISTS (
                    SELECT FROM protected r WHERE NOT EXISTS (
                        SELECT FROM applicable p JOIN pg_catalog.pg_depend d ON d.objid = p.oid
                        WHERE p.polrelid = r.relation AND p.polpermissive AND p.polcmd = '*'
                          AND p.polwithcheck IS NULL
                          AND d.classid = 'pg_catalog.pg_policy'::regclass
                          AND d.refclassid = 'pg_catalog.pg_proc'::regclass
                          AND d.refobjid = pg_catalog.to_regprocedure('app_rls_bypass()')))
                AND NOT EXISTS (SELECT FROM applicable p WHERE NOT p.polpermissive)",
    )
    .bind(tables)
    .fetch_one(&mut *conn)
    .await?;
    if !restricted {
        return Ok(true);
    }
    if !has_system_policies {
        return Ok(false);
    }
    sqlx::query_scalar("SELECT app_rls_bypass() IS TRUE")
        .fetch_one(conn)
        .await
}

/// TS `runAsSystemInTransaction` read of the previous local settings.
pub const CURRENT_RLS_SETTINGS_SQL: &str = "SELECT current_setting('app.rls_bypass', true) AS bypass, current_setting('app.rls_bypass_key', true) AS key, session_user AS login";

/// TS `runAsSystemInTransaction` bypass-on statement; $1 is the bypass key
/// for the connection's login.
pub const SYSTEM_IN_TRANSACTION_SQL: &str =
    "SELECT set_config('app.rls_bypass', 'on', true), set_config('app.rls_bypass_key', $1, true)";

/// TS `runAsSystemInTransaction` restore statement; $1/$2 are the previous
/// bypass flag and key from [`restore_rls_params`].
pub const RESTORE_RLS_SETTINGS_SQL: &str =
    "SELECT set_config('app.rls_bypass', $1, true), set_config('app.rls_bypass_key', $2, true)";

/// TS restore defaults: `previous?.bypass ?? "off"`, `previous?.key ?? ""`.
/// Pass `None` for a previous value that was unset (or no row returned).
pub fn restore_rls_params(
    previous_bypass: Option<&str>,
    previous_key: Option<&str>,
) -> [String; 2] {
    [
        previous_bypass.unwrap_or("off").to_owned(),
        previous_key.unwrap_or("").to_owned(),
    ]
}

/// TS `ROW_SECURITY_MODELS`: the Prisma models protected by RLS policies
/// (111 entries, order preserved from the source list).
pub const ROW_SECURITY_MODELS: &[&str] = &[
    "BillingAuditEvent",
    "ComputerAllowanceGrant",
    "MediaCharge",
    "PushRegistration",
    "CallPushDevice",
    "WorkActivityToken",
    "WorkActivityStartToken",
    "EmailSend",
    "Thread",
    "ThreadRead",
    "Message",
    "PrunedMessageNonce",
    "Event",
    "MemoryDocument",
    "MeetingSession",
    "PhoneLine",
    "PhoneCall",
    "MeetingAllowanceUse",
    "MeetingCalendarAuthorization",
    "MeetingCalendarBooking",
    "MeetingCalendarConnection",
    "MeetingCalendarRule",
    "NativeCalendarRequest",
    "DeviceInvocation",
    "MemoryRevision",
    "MemberMemoryDocument",
    "MemberMemoryRevision",
    "MemorySuggestion",
    "Artifact",
    "Secret",
    "BotSecret",
    "OrganizationLogin",
    "OrganizationLoginGrant",
    "VaultCredential",
    "VaultCredentialBot",
    "VaultCredentialLimit",
    "AgentSecret",
    "UserModelCredential",
    "OrganizationModelConnection",
    "UserVoiceCredential",
    "TrustedLinkSite",
    "FeedbackReport",
    "PaymentWallet",
    "Purchase",
    "SpendingLimit",
    "Payment",
    "TaughtSkill",
    "AgentSkill",
    "AgentSkillSpace",
    "CapabilityInstall",
    "CapabilityInstallSpace",
    "AgentImport",
    "Bot",
    "Run",
    "Task",
    "TaskCallback",
    "Routine",
    "RoutineItem",
    "Connection",
    "McpServer",
    "McpServerSpace",
    "McpOAuthSession",
    "ModelOAuthSession",
    "BotMcpServer",
    "Computer",
    "ComputerRun",
    "ComputerHomeVersion",
    "HomeDeletionNotice",
    "Board",
    "Ticket",
    "TicketComment",
    "MessagingIdentity",
    "MessagingInstallation",
    "MessagingInstallSession",
    "MessagingOutbound",
    "MessagingDeliveryReceipt",
    "ExternalConversation",
    "ExternalMessage",
    "SteeringMessage",
    "UsageRecord",
    "SpeechCost",
    "ScratchpadItem",
    "BotEmailMessage",
    "EmailLabel",
    "BotEmailMessageLabel",
    "BotEmailSend",
    "ActionApprovalRule",
    "SpaceModelRoleChoice",
    "SpacePolicy",
    "SpaceSettingOverride",
    "UserModelRoleChoice",
    "UserModelPreference",
    "UserVoicePreference",
    "UserActionApprovalRule",
    "UserActionAutoReviewPreference",
    "SecurityEvent",
    "AuditEvent",
    "Page",
    "PageVersion",
    "PageImage",
    "PageGrant",
    "PageComment",
    "PageReaderState",
    "PageApp",
    "PageRevisionRequest",
    "SidebarPin",
    "Collection",
    "CollectionRecord",
    "CollectionRecordKey",
    "CollectionRecordRelation",
    "CollectionRecordActivity",
];

/// TS `ROW_SECURITY_MODELS.has(model)`.
pub fn is_row_security_model(model: &str) -> bool {
    ROW_SECURITY_MODELS.contains(&model)
}

/// TS `credentials(connectionString)` result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectionCredentials {
    /// Login name: query `user` wins over URL userinfo when non-empty.
    pub user: String,
    /// Password: query `password` wins over URL userinfo when non-empty.
    pub password: String,
}

impl ConnectionCredentials {
    fn empty() -> Self {
        ConnectionCredentials {
            user: String::new(),
            password: String::new(),
        }
    }
}

/// TS `credentials`: as pg-connection-string reads them — query parameters
/// win over the URL's userinfo (when non-empty, per the TS `||` fallback),
/// and a stray `%` is escaped first. An unparseable string (or a
/// `decodeURIComponent` failure) yields empty user and password.
pub fn connection_credentials(connection_string: Option<&str>) -> ConnectionCredentials {
    let raw = connection_string.unwrap_or("");
    let normalized = if needs_percent_escape(raw) {
        restore_valid_escapes(&encode_uri(raw))
    } else {
        raw.to_owned()
    };
    parse_url_credentials(&normalized).unwrap_or_else(ConnectionCredentials::empty)
}

/// TS `rlsBypassKey`: HMAC-SHA256 keyed with the login password over
/// `"rakazo rls bypass"`, hex-encoded; empty when there is no password.
/// Derived from the runtime login's password, so it needs no setting of
/// its own.
pub fn rls_bypass_key(connection_string: Option<&str>) -> String {
    let password = connection_credentials(connection_string).password;
    if password.is_empty() {
        String::new()
    } else {
        hmac_sha256_hex(password.as_bytes(), RLS_BYPASS_MESSAGE.as_bytes())
    }
}

/// HMAC-SHA256 (RFC 2104) hex digest. Pure implementation mirroring
/// `createHmac("sha256", password)`.
fn hmac_sha256_hex(key: &[u8], message: &[u8]) -> String {
    const BLOCK: usize = 64;
    let mut key_block = [0u8; BLOCK];
    if key.len() > BLOCK {
        key_block[..32].copy_from_slice(&sha256(key));
    } else {
        key_block[..key.len()].copy_from_slice(key);
    }
    let mut inner: Vec<u8> = key_block.iter().map(|b| b ^ 0x36).collect();
    inner.extend_from_slice(message);
    let inner_hash = sha256(&inner);
    let mut outer: Vec<u8> = key_block.iter().map(|b| b ^ 0x5c).collect();
    outer.extend_from_slice(&inner_hash);
    to_hex(&sha256(&outer))
}

fn to_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

/// SHA-256 (FIPS 180-4) digest. Pure implementation; `hmac_sha256_hex` is
/// the only consumer.
fn sha256(data: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut state: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut padded = data.to_vec();
    padded.push(0x80);
    while padded.len() % 64 != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in padded.chunks(64) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let (mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h) = (
            state[0], state[1], state[2], state[3], state[4], state[5], state[6], state[7],
        );
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);
            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        state[0] = state[0].wrapping_add(a);
        state[1] = state[1].wrapping_add(b);
        state[2] = state[2].wrapping_add(c);
        state[3] = state[3].wrapping_add(d);
        state[4] = state[4].wrapping_add(e);
        state[5] = state[5].wrapping_add(f);
        state[6] = state[6].wrapping_add(g);
        state[7] = state[7].wrapping_add(h);
    }
    let mut out = [0u8; 32];
    for (i, value) in state.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&value.to_be_bytes());
    }
    out
}

/// TS regex `/ |%[^a-f0-9]|%[a-f0-9][^a-f0-9]/i` (case-insensitive).
fn needs_percent_escape(s: &str) -> bool {
    if s.contains(' ') {
        return true;
    }
    let bytes = s.as_bytes();
    bytes.iter().enumerate().any(|(i, &b)| {
        b == b'%'
            && ((i + 1 < bytes.len() && !bytes[i + 1].is_ascii_hexdigit())
                || (i + 2 < bytes.len()
                    && bytes[i + 1].is_ascii_hexdigit()
                    && !bytes[i + 2].is_ascii_hexdigit()))
    })
}

/// JS `encodeURI`: keeps `A-Za-z0-9 ;/?:@&=+$-_.!~*'()#`, escapes the rest
/// (including `%` and non-ASCII UTF-8 bytes) as uppercase `%XX`.
fn encode_uri(s: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(s.len());
    for &byte in s.as_bytes() {
        let keep = byte.is_ascii_alphanumeric() || b";/?:@&=+$-_.!~*'()#".contains(&byte);
        if keep {
            out.push(byte as char);
        } else {
            out.push('%');
            out.push(HEX[(byte >> 4) as usize] as char);
            out.push(HEX[(byte & 0x0f) as usize] as char);
        }
    }
    out
}

/// TS `.replace(/%25(\d\d)/g, "%$1")`: restores percent-escapes that were
/// already valid before `encodeURI` escaped their `%`.
fn restore_valid_escapes(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < bytes.len() {
        if i + 4 < bytes.len()
            && &bytes[i..i + 3] == b"%25"
            && bytes[i + 3].is_ascii_digit()
            && bytes[i + 4].is_ascii_digit()
        {
            out.push('%');
            out.push(bytes[i + 3] as char);
            out.push(bytes[i + 4] as char);
            i += 5;
        } else {
            // Push one full UTF-8 char so multi-byte input stays intact.
            let ch_len = utf8_len(bytes[i]);
            let end = (i + ch_len).min(bytes.len());
            out.push_str(&s[i..end]);
            i = end.max(i + 1);
        }
    }
    out
}

fn utf8_len(first: u8) -> usize {
    if first < 0x80 {
        1
    } else if first >= 0xf0 {
        4
    } else if first >= 0xe0 {
        3
    } else {
        2
    }
}

/// `decodeURIComponent` analogue: strict percent-decoding to UTF-8;
/// `None` mirrors the TS `URIError` that the credentials `catch` swallows.
fn percent_decode_strict(s: &str, plus_as_space: bool) -> Option<String> {
    let bytes = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' => {
                if i + 2 >= bytes.len() {
                    return None;
                }
                let hi = char::from(bytes[i + 1]).to_digit(16)?;
                let lo = char::from(bytes[i + 2]).to_digit(16)?;
                out.push(((hi << 4) | lo) as u8);
                i += 3;
            }
            b'+' if plus_as_space => {
                out.push(b' ');
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8(out).ok()
}

/// Minimal `new URL(...)` + `searchParams.get` analogue for the inputs
/// pg-connection-string produces: `scheme://[userinfo@]host/...` with an
/// optional query. `None` mirrors the TS `catch` branch.
fn parse_url_credentials(url: &str) -> Option<ConnectionCredentials> {
    let scheme_end = url.find("://")?;
    let scheme = &url[..scheme_end];
    let mut scheme_chars = scheme.chars();
    if !scheme_chars.next().is_some_and(|c| c.is_ascii_alphabetic())
        || !scheme_chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
    {
        return None;
    }
    let rest = &url[scheme_end + 3..];
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let (userinfo, _) = match authority.rfind('@') {
        Some(at) => (&authority[..at], &authority[at + 1..]),
        None => ("", authority),
    };
    let (raw_user, raw_password) = match userinfo.find(':') {
        Some(colon) => (&userinfo[..colon], &userinfo[colon + 1..]),
        None => (userinfo, ""),
    };
    let user = percent_decode_strict(raw_user, false)?;
    let password = percent_decode_strict(raw_password, false)?;

    let query = match url.find('?') {
        Some(q) => url[q + 1..].split('#').next().unwrap_or(""),
        None => "",
    };
    let query_value = |name: &str| -> String {
        for pair in query.split('&') {
            if pair.is_empty() {
                continue;
            }
            let (k, v) = match pair.find('=') {
                Some(eq) => (&pair[..eq], &pair[eq + 1..]),
                None => (pair, ""),
            };
            let decoded_key = percent_decode_strict(k, true).unwrap_or_else(|| k.to_owned());
            if decoded_key == name {
                return percent_decode_strict(v, true).unwrap_or_else(|| v.to_owned());
            }
        }
        String::new()
    };

    // TS `searchParams.get(...) || decodeURIComponent(...)`: a present but
    // empty query value falls back to userinfo.
    let query_user = query_value("user");
    let query_password = query_value("password");
    Some(ConnectionCredentials {
        user: if query_user.is_empty() {
            user
        } else {
            query_user
        },
        password: if query_password.is_empty() {
            password
        } else {
            query_password
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    // row-security.test.ts `rlsBypassKey`, ported. Expected digests are
    // HMAC-SHA256(password, "rakazo rls bypass") computed independently
    // (Python hmac/hashlib) from the TS inputs.
    const SECRET_KEY: &str = "f42e8abbdca891560a7b68203412dd2bdde7aaa0cb9ac1bb2cc780492fb8fc7f";

    #[test]
    fn bypass_key_follows_the_password() {
        let key = rls_bypass_key(Some("postgres://app:secret@db/rakazo"));
        assert_eq!(key, SECRET_KEY);
        assert_eq!(key.len(), 64);
        assert!(
            key.bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        );
        // Query parameter wins over userinfo; empty query falls back.
        assert_eq!(
            rls_bypass_key(Some("postgres://app@db/rakazo?password=secret")),
            key
        );
        assert_eq!(
            rls_bypass_key(Some("postgres://app:other@db/rakazo?password=secret")),
            key
        );
        assert_eq!(
            rls_bypass_key(Some("postgres://app:secret@db/rakazo?password=")),
            key
        );
        // Stray `%` is escaped first, so the password is literally `s%cret`.
        assert_eq!(
            rls_bypass_key(Some("postgres://app:s%cret@db/rakazo")),
            "319495fa682bc1c2ed2f4ff13c19d74b22d086068d52a36a2790200da2bc9b2a"
        );
    }

    #[test]
    fn bypass_key_empty_without_password() {
        assert_eq!(rls_bypass_key(Some("postgres://app@db/rakazo")), "");
        assert_eq!(rls_bypass_key(Some("not a url")), "");
        assert_eq!(rls_bypass_key(Some("")), "");
        assert_eq!(rls_bypass_key(None), "");
    }

    #[test]
    fn credentials_query_wins_and_decodes() {
        let c = connection_credentials(Some("postgres://app:secret@db/rakazo"));
        assert_eq!(c.user, "app");
        assert_eq!(c.password, "secret");
        let c = connection_credentials(Some("postgres://app:secret@db/rakazo?user=bob"));
        assert_eq!(c.user, "bob");
        assert_eq!(c.password, "secret");
        let c = connection_credentials(Some("postgres://user%40dom:p%40ss@h/db"));
        assert_eq!(c.user, "user@dom");
        assert_eq!(c.password, "p@ss");
        let c = connection_credentials(Some("postgres://app:s%cret@db/rakazo"));
        assert_eq!(c.password, "s%cret");
    }

    #[test]
    fn sha256_known_vectors() {
        assert_eq!(
            to_hex(&sha256(b"")),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            to_hex(&sha256(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn hmac_sha256_rfc4231_vectors() {
        assert_eq!(
            hmac_sha256_hex(&[0x0b; 20], b"Hi There"),
            "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
        );
        assert_eq!(
            hmac_sha256_hex(b"Jefe", b"what do ya want for nothing?"),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
    }

    #[test]
    fn settings_for_each_context_kind() {
        let tenant = DbContext::tenant("space-1", "user-1");
        let s = settings_for(Some(&tenant), "ignored");
        assert_eq!(s.params(), ["space-1", "user-1", "off", ""]);
        assert_eq!(s.bypass(), "off");

        let system = DbContext::system("job dispatch");
        let s = settings_for(Some(&system), "the-key");
        assert_eq!(s.params(), ["", "", "on", "the-key"]);
        assert_eq!(s.bypass(), "on");

        let s = settings_for(None, "the-key");
        assert_eq!(s.params(), ["", "", "off", ""]);

        assert_ne!(
            settings_for(Some(&tenant), "").dedup_key(),
            settings_for(None, "").dedup_key()
        );
    }

    #[test]
    fn context_sql_matches_ts_templates() {
        assert_eq!(
            LOCAL_SETTINGS_SQL,
            "SELECT set_config('app.space_id', $1, true), set_config('app.user_id', $2, true), set_config('app.rls_bypass', $3, true), set_config('app.rls_bypass_key', $4, true), set_config('app.vault_access_version', '1', true)"
        );
        assert_eq!(
            SET_SESSION_SQL,
            "SELECT set_config('app.space_id', $1, false), set_config('app.user_id', $2, false), set_config('app.rls_bypass', $3, false), set_config('app.rls_bypass_key', $4, false), set_config('app.vault_access_version', '1', false)"
        );
        for name in [
            "app.space_id",
            "app.user_id",
            "app.rls_bypass",
            "app.rls_bypass_key",
            "app.vault_access_version",
        ] {
            assert!(LOCAL_SETTINGS_SQL.contains(name), "{name}");
            assert!(SET_SESSION_SQL.contains(name), "{name}");
        }
        assert_eq!(VAULT_ACCESS_VERSION, "1");
        assert_eq!(restore_rls_params(None, None), ["off", ""]);
        assert_eq!(restore_rls_params(Some("on"), Some("k")), ["on", "k"]);
        assert_eq!(WRAPPED_OPERATION_MAX_WAIT_MS, 10_000);
        assert_eq!(WRAPPED_OPERATION_TIMEOUT_MS, 300_000);
    }

    #[test]
    fn row_security_models_ported() {
        // Count in TS ROW_SECURITY_MODELS (row-security.ts lines 114-224).
        assert_eq!(ROW_SECURITY_MODELS.len(), 111);
        let unique: HashSet<&str> = ROW_SECURITY_MODELS.iter().copied().collect();
        assert_eq!(unique.len(), 111);
        assert!(is_row_security_model("BillingAuditEvent"));
        assert!(is_row_security_model("Thread"));
        assert!(is_row_security_model("Bot"));
        assert!(is_row_security_model("CollectionRecordActivity"));
        assert!(!is_row_security_model("Space"));
        assert!(!is_row_security_model(""));
    }
}
