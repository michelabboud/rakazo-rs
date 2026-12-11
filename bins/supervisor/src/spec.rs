//! TS source: ~/projects/rakazo/infra/sandboxes/supervisor/src/computer-spec.ts
//! (resource limits, image resolution, network/egress/DNS/GPU/mount settings,
//! and naming helpers; container drift matching deferred with screens.ts)
//! TS source: ~/projects/rakazo/packages/core/src/node/sandbox-command.ts
//! (the exec timeout bound only)
//!
//! Pure configuration parsing ported behavior-for-behavior: same env names,
//! same defaults, same error strings (they name the variable so a bad deploy
//! fails at startup, not at the first `POST /computers`).

use std::net::IpAddr;

use sha2::{Digest, Sha256};

/// TS `COMPUTER_UID` / `COMPUTER_GID` / `COMPUTER_USER`.
pub const COMPUTER_UID: u32 = 1000;
pub const COMPUTER_GID: u32 = 1000;
pub const COMPUTER_USER: &str = "1000:1000";

/// TS `COMPUTER_CONTROL_PORT`.
pub const COMPUTER_CONTROL_PORT: u16 = 7070;

/// TS `@rakazo/core/node/desktop-runtime` `MAX_DESKTOP_DISPLAY` (65535 - 9221).
pub const MAX_DESKTOP_DISPLAY: i64 = 65535 - 9221;

/// TS `screenPorts(0)` view/control port inside a computer container.
pub const SCREEN_VIEW_PORT: &str = "6080";

/// TS `COMPUTER_NETWORK_PREFIX`.
pub const COMPUTER_NETWORK_PREFIX: &str = "rakazo-computer-";

/// TS `ADDRESS_POOL_EXHAUSTED_MESSAGE`.
pub const ADDRESS_POOL_EXHAUSTED_MESSAGE: &str = "No address space left for another computer network: every subnet in SANDBOX_COMPUTER_SUBNETS is taken. Set a larger range (see docs/self-host-docker-computers.md)";

/// Env the computer image's cache directories read (TS `COMPUTER_CACHE_ENV`).
pub const COMPUTER_CACHE_ENV: [(&str, &str); 6] = [
    ("XDG_CACHE_HOME", "/tmp/rakazo-cache/xdg"),
    ("npm_config_cache", "/tmp/rakazo-cache/npm"),
    ("PIP_CACHE_DIR", "/tmp/rakazo-cache/pip"),
    (
        "PLAYWRIGHT_BROWSERS_PATH",
        "/tmp/rakazo-cache/ms-playwright",
    ),
    ("UV_CACHE_DIR", "/tmp/rakazo-cache/uv"),
    ("GOMODCACHE", "/tmp/rakazo-cache/go-mod"),
];

const DEFAULT_COMPUTER_MEMORY: &str = "2g";
const DEFAULT_COMPUTER_CPUS: &str = "2";
const DEFAULT_COMPUTER_PIDS_LIMIT: &str = "2048";
const DEFAULT_COMPUTER_SWAP: &str = "0";
/// The daemon refuses HostConfig.Memory below this at container creation.
const MIN_DOCKER_MEMORY_BYTES: u64 = 6 * 1024 * 1024;

/// Reads one environment variable by name; `None` means unset.
pub type EnvLookup<'a> = &'a dyn Fn(&str) -> Option<String>;

fn env_or_default(env: EnvLookup, name: &str, fallback: &str) -> String {
    match env(name) {
        Some(raw) if !raw.trim().is_empty() => raw,
        _ => fallback.to_string(),
    }
}

fn is_unlimited(raw: &str) -> bool {
    matches!(
        raw.trim().to_ascii_lowercase().as_str(),
        "0" | "unlimited" | "none"
    )
}

/**
 * The computer image. RAKAZO_COMPUTER_IMAGE_TAG is appended the way Compose
 * does, so a supervisor started outside Compose pulls the same published tag
 * instead of an untagged (`:latest`) name. An image that already carries a
 * tag or digest is used as is.
 */
pub fn resolve_computer_image(image: Option<&str>, tag: Option<&str>) -> String {
    let name = image.unwrap_or_default().trim();
    if name.is_empty() {
        return "rakazo/computer:local".to_string();
    }
    let wanted_tag = tag.unwrap_or_default().trim();
    let last_segment = name.rsplit('/').next().unwrap_or(name);
    if wanted_tag.is_empty() || name.contains('@') || last_segment.contains(':') {
        return name.to_string();
    }
    format!("{name}:{wanted_tag}")
}

/**
 * Docker's rule for a name that carries its registry: the first path component
 * has a "." or ":", is "localhost", or has an uppercase letter. The supervisor
 * pulls only such names, never an unqualified one that Docker would look up on
 * Docker Hub, where anyone could register rakazo/computer.
 */
pub fn is_registry_qualified_image(image: &str) -> bool {
    let Some(slash) = image.find('/') else {
        return false;
    };
    let host = &image[..slash];
    host.chars()
        .any(|c| c == '.' || c == ':' || c.is_ascii_uppercase())
        || host == "localhost"
}

pub fn resolve_team_screen_limit(value: Option<&str>) -> Result<i64, String> {
    let Some(value) = value else {
        return Ok(MAX_DESKTOP_DISPLAY);
    };
    if value.trim().is_empty() || is_unlimited(value) {
        return Ok(MAX_DESKTOP_DISPLAY);
    }
    let limit: i64 = value.trim().parse().map_err(|_| {
        "SANDBOX_TEAM_SCREEN_LIMIT must be a positive integer, or 0 for no configured cap"
            .to_string()
    })?;
    if limit < 1 {
        return Err(
            "SANDBOX_TEAM_SCREEN_LIMIT must be a positive integer, or 0 for no configured cap"
                .to_string(),
        );
    }
    Ok(limit.min(MAX_DESKTOP_DISPLAY))
}

pub fn resolve_space_computer_limit(value: Option<&str>) -> Result<i64, String> {
    let Some(value) = value else {
        return Ok(0);
    };
    if value.trim().is_empty() || is_unlimited(value) {
        return Ok(0);
    }
    let limit: i64 = value.trim().parse().map_err(|_| {
        "SANDBOX_MAX_COMPUTERS_PER_SPACE must be a positive integer, or 0 for no configured cap"
            .to_string()
    })?;
    if limit < 1 {
        return Err(
            "SANDBOX_MAX_COMPUTERS_PER_SPACE must be a positive integer, or 0 for no configured cap"
                .to_string(),
        );
    }
    Ok(limit)
}

/** Bytes from a docker-style size string ("2g", "1536m", "1073741824"). */
pub fn parse_memory_bytes(name: &str, raw: &str) -> Result<u64, String> {
    if is_unlimited(raw) {
        return Ok(0);
    }
    let trimmed = raw.trim();
    // TS: /^(\d+(?:\.\d+)?)\s*([bkmg])?b?$/i — hand-parsed (no regex dep).
    let split = trimmed
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(trimmed.len());
    let (number, rest) = trimmed.split_at(split);
    let unit = rest.trim().to_ascii_lowercase();
    let scale: u64 = match unit.as_str() {
        "" | "b" => 1,
        "k" | "kb" => 1024,
        "m" | "mb" => 1024 * 1024,
        "g" | "gb" => 1024 * 1024 * 1024,
        _ => {
            return Err(format!(
                "{name} must be a size like \"2g\", \"1536m\" or a byte count, received \"{raw}\""
            ));
        }
    };
    let valid_number = {
        let mut dots = number.split('.');
        let whole = dots.next().unwrap_or_default();
        let frac = dots.next();
        !whole.is_empty()
            && whole.chars().all(|c| c.is_ascii_digit())
            && dots.next().is_none()
            && frac.is_none_or(|f| !f.is_empty() && f.chars().all(|c| c.is_ascii_digit()))
    };
    if !valid_number {
        return Err(format!(
            "{name} must be a size like \"2g\", \"1536m\" or a byte count, received \"{raw}\""
        ));
    }
    let value: f64 = number.parse().unwrap_or(f64::NAN);
    let bytes = (value * scale as f64).floor();
    if !bytes.is_finite() || bytes <= 0.0 || bytes > i64::MAX as f64 {
        return Err(format!(
            "{name} must resolve to a positive byte count, received \"{raw}\""
        ));
    }
    let bytes = bytes as u64;
    if bytes < MIN_DOCKER_MEMORY_BYTES {
        return Err(format!(
            "{name} must be at least 6m, Docker's minimum, received \"{raw}\""
        ));
    }
    Ok(bytes)
}

/** Docker NanoCpus (1e9 per core) from a CPU count like "1.5". */
pub fn parse_nano_cpus(name: &str, raw: &str) -> Result<i64, String> {
    if is_unlimited(raw) {
        return Ok(0);
    }
    let value: f64 = raw.trim().parse().unwrap_or(f64::NAN);
    let nano_cpus = (value * 1e9).floor();
    if !nano_cpus.is_finite() || nano_cpus <= 0.0 || nano_cpus > i64::MAX as f64 {
        return Err(format!(
            "{name} must be a positive number of CPUs, received \"{raw}\""
        ));
    }
    Ok(nano_cpus as i64)
}

/**
 * Swap a computer may use on top of RAKAZO_COMPUTER_MEMORY. "0" or "none"
 * (the default) gives it no swap, so the memory ceiling is hard; "unlimited"
 * lets it swap as far as the host allows.
 */
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SwapBytes {
    Bytes(u64),
    Unlimited,
}

fn parse_swap_bytes(name: &str, raw: &str) -> Result<SwapBytes, String> {
    let value = raw.trim().to_ascii_lowercase();
    if value == "0" || value == "none" {
        return Ok(SwapBytes::Bytes(0));
    }
    if value == "unlimited" {
        return Ok(SwapBytes::Unlimited);
    }
    Ok(SwapBytes::Bytes(parse_memory_bytes(name, raw)?))
}

fn parse_pids_limit(name: &str, raw: &str) -> Result<i64, String> {
    if is_unlimited(raw) {
        return Ok(0);
    }
    let value: i64 = raw.trim().parse().unwrap_or(-1);
    if value <= 0 {
        return Err(format!(
            "{name} must be a positive integer, received \"{raw}\""
        ));
    }
    Ok(value)
}

/// Resource ceilings for a bot computer (TS `computerResourceLimits`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ComputerResourceLimits {
    pub memory: i64,
    pub memory_swap: i64,
    pub nano_cpus: i64,
    pub pids_limit: i64,
}

pub fn computer_resource_limits(env: EnvLookup) -> Result<ComputerResourceLimits, String> {
    let memory_bytes = parse_memory_bytes(
        "RAKAZO_COMPUTER_MEMORY",
        &env_or_default(env, "RAKAZO_COMPUTER_MEMORY", DEFAULT_COMPUTER_MEMORY),
    )?;
    let swap = parse_swap_bytes(
        "RAKAZO_COMPUTER_SWAP",
        &env_or_default(env, "RAKAZO_COMPUTER_SWAP", DEFAULT_COMPUTER_SWAP),
    )?;
    let nano_cpus = parse_nano_cpus(
        "RAKAZO_COMPUTER_CPUS",
        &env_or_default(env, "RAKAZO_COMPUTER_CPUS", DEFAULT_COMPUTER_CPUS),
    )?;
    let pids_limit = parse_pids_limit(
        "RAKAZO_COMPUTER_PIDS_LIMIT",
        &env_or_default(
            env,
            "RAKAZO_COMPUTER_PIDS_LIMIT",
            DEFAULT_COMPUTER_PIDS_LIMIT,
        ),
    )?;
    // Memory and MemorySwap are set together: leaving MemorySwap unset lets
    // the container swap to twice Memory. MemorySwap is memory plus swap, so
    // with no RAKAZO_COMPUTER_SWAP the ceiling is hard; -1 is Docker's
    // "no swap cap".
    let memory_swap = if memory_bytes == 0 {
        0
    } else {
        match swap {
            SwapBytes::Unlimited => -1,
            SwapBytes::Bytes(extra) => {
                (memory_bytes as i128 + extra as i128).min(i64::MAX as i128) as i64
            }
        }
    };
    Ok(ComputerResourceLimits {
        memory: memory_bytes as i64,
        memory_swap,
        nano_cpus,
        pids_limit,
    })
}

/// TS `ScreenNetworkMode`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScreenNetworkMode {
    Published,
    Internal,
    Isolated,
}

impl ScreenNetworkMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            ScreenNetworkMode::Published => "published",
            ScreenNetworkMode::Internal => "internal",
            ScreenNetworkMode::Isolated => "isolated",
        }
    }
}

pub fn resolve_screen_network_mode(value: Option<&str>) -> Result<ScreenNetworkMode, String> {
    match value {
        None | Some("") | Some("published") => Ok(ScreenNetworkMode::Published),
        Some("internal") => Ok(ScreenNetworkMode::Internal),
        Some("isolated") => Ok(ScreenNetworkMode::Isolated),
        Some(other) => Err(format!("Unsupported SANDBOX_SCREEN_NETWORK value: {other}")),
    }
}

/**
 * Egress policy for per-bot computer networks (TS `ComputerEgressSetting`).
 * Enforcement lives on the Docker host and is verified by egress-probe.ts —
 * deferred with the Docker network lifecycle (see egress.rs).
 */
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ComputerEgressSetting {
    Open,
    Restricted,
    Auto,
}

impl ComputerEgressSetting {
    pub fn as_str(&self) -> &'static str {
        match self {
            ComputerEgressSetting::Open => "open",
            ComputerEgressSetting::Restricted => "restricted",
            ComputerEgressSetting::Auto => "auto",
        }
    }
}

pub fn resolve_computer_egress_mode(value: Option<&str>) -> Result<ComputerEgressSetting, String> {
    match value {
        None => Ok(ComputerEgressSetting::Open),
        Some(v) if v.trim().is_empty() || v == "open" => Ok(ComputerEgressSetting::Open),
        Some("restricted") => Ok(ComputerEgressSetting::Restricted),
        Some("auto") => Ok(ComputerEgressSetting::Auto),
        Some(other) => Err(format!(
            "Unsupported SANDBOX_COMPUTER_EGRESS value: {other}"
        )),
    }
}

/**
 * DNS servers for computers, from SANDBOX_COMPUTER_DNS (comma-separated IP
 * addresses). Unset keeps Docker's default resolver.
 */
pub fn resolve_computer_dns(value: Option<&str>) -> Result<Option<Vec<String>>, String> {
    let servers: Vec<String> = value
        .unwrap_or_default()
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if servers.is_empty() {
        return Ok(None);
    }
    if let Some(invalid) = servers
        .iter()
        .find(|server| server.parse::<IpAddr>().is_err())
    {
        return Err(format!(
            "Unsupported SANDBOX_COMPUTER_DNS server: {invalid}"
        ));
    }
    Ok(Some(servers))
}

/// The computer environment variable rakazo-browser reads for --proxy-pac-url.
pub const BROWSER_PROXY_PAC_ENV: &str = "RAKAZO_BROWSER_PROXY_PAC_URL";
const MAX_BROWSER_PROXY_PAC_URL_LENGTH: usize = 64 * 1024;

/**
 * Proxy auto-config (PAC) script for the bot browser, from
 * SANDBOX_COMPUTER_BROWSER_PROXY_PAC_URL: an absolute http://, https:// or
 * data: URL. Unset leaves the browser's connections as they are.
 */
pub fn resolve_computer_browser_proxy_pac_url(
    value: Option<&str>,
) -> Result<Option<String>, String> {
    let raw = value.unwrap_or_default().trim();
    if raw.is_empty() {
        return Ok(None);
    }
    let fail =
        |reason: &str| format!("Unsupported SANDBOX_COMPUTER_BROWSER_PROXY_PAC_URL: {reason}");
    if raw.len() > MAX_BROWSER_PROXY_PAC_URL_LENGTH {
        return Err(fail("longer than 64 KiB"));
    }
    if raw.chars().any(|c| c <= ' ' || c == '\u{7f}') {
        return Err(fail(
            "contains whitespace or control characters (base64-encode a data: URL)",
        ));
    }
    let scheme_end = raw
        .find(':')
        .ok_or_else(|| fail("expected an absolute http://, https:// or data: URL"))?;
    let protocol = format!("{}:", &raw[..scheme_end]);
    match protocol.as_str() {
        "data:" => Ok(Some(raw.to_string())),
        "http:" | "https:" => {
            let rest = &raw[scheme_end + 1..];
            let authority = rest
                .strip_prefix("//")
                .map(|r| r.split(['/', '?', '#']).next().unwrap_or_default())
                .unwrap_or_default();
            if authority.is_empty() {
                return Err(fail("expected an absolute http://, https:// or data: URL"));
            }
            Ok(Some(raw.to_string()))
        }
        _ => Err(fail(&format!(
            "expected an http://, https:// or data: URL, received {protocol}"
        ))),
    }
}

/**
 * Host GPUs every computer may compute on, from SANDBOX_COMPUTER_COMPUTE_GPUS:
 * `all` or a positive count, as in `docker run --gpus`. Returns Docker's
 * device count, where -1 means all.
 */
pub fn resolve_computer_compute_gpus(value: Option<&str>) -> Result<Option<i64>, String> {
    let raw = value.unwrap_or_default().trim();
    if raw.is_empty() {
        return Ok(None);
    }
    if raw == "all" {
        return Ok(Some(-1));
    }
    let valid_shape = raw.starts_with(|c: char| ('1'..='9').contains(&c))
        && raw.chars().all(|c| c.is_ascii_digit());
    let count: i64 = if valid_shape {
        raw.parse().unwrap_or(-1)
    } else {
        -1
    };
    if count < 1 {
        return Err(format!(
            "Unsupported SANDBOX_COMPUTER_COMPUTE_GPUS: \"{raw}\" (expected all or a positive count)"
        ));
    }
    Ok(Some(count))
}

/// A host directory mounted into every computer (SANDBOX_COMPUTER_MOUNTS).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ComputerMount {
    pub source: String,
    pub target: String,
    pub read_only: bool,
    /// rslave: mounts made later under the source reach the computer.
    pub propagation_rslave: bool,
}

/// Container paths a mount may sit under: outside the home and every system directory.
const MOUNT_TARGET_ROOTS: [&str; 3] = ["/mnt", "/media", "/srv"];
const MOUNT_OPTIONS: [&str; 3] = ["ro", "rw", "rslave"];

/**
 * Host paths no computer may see, nor any directory holding one: the Docker
 * socket and runtime state, kernel interfaces, host configuration and
 * Docker's own storage.
 */
pub const DENIED_MOUNT_SOURCES: [&str; 9] = [
    "/var/run",
    "/run",
    "/proc",
    "/sys",
    "/dev",
    "/etc",
    "/boot",
    "/root",
    "/var/lib/docker",
];

/// normalize keeps a trailing slash in TS; Docker reports mounts without one.
fn clean_mount_path(value: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for part in value.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    if parts.is_empty() {
        "/".to_string()
    } else {
        format!("/{}", parts.join("/"))
    }
}

fn path_within(child: &str, parent: &str) -> bool {
    child == parent || parent == "/" || child.starts_with(&format!("{parent}/"))
}

fn paths_overlap(a: &str, b: &str) -> bool {
    path_within(a, b) || path_within(b, a)
}

/**
 * Throws when a mount source is, holds, or sits inside a protected host path:
 * the fixed denylist plus the caller's own, such as the bot homes' data
 * directory and the Docker socket.
 */
pub fn assert_computer_mount_sources(
    mounts: &[ComputerMount],
    protected_paths: &[Option<String>],
) -> Result<(), String> {
    let mut denied: Vec<String> = DENIED_MOUNT_SOURCES.iter().map(|s| s.to_string()).collect();
    for entry in protected_paths.iter().flatten() {
        if entry.starts_with('/') {
            denied.push(clean_mount_path(entry));
        }
    }
    for mount in mounts {
        if let Some(hit) = denied
            .iter()
            .find(|entry| paths_overlap(&mount.source, entry))
        {
            return Err(format!(
                "Unsupported SANDBOX_COMPUTER_MOUNTS source \"{}\": overlaps protected host path {hit}",
                mount.source
            ));
        }
    }
    Ok(())
}

/**
 * Host directories mounted into every computer in every Space, from
 * SANDBOX_COMPUTER_MOUNTS: comma-separated `source:target[:option...]`
 * entries with options ro (default), rw and rslave.
 */
pub fn resolve_computer_mounts(
    value: Option<&str>,
    protected_paths: &[Option<String>],
) -> Result<Vec<ComputerMount>, String> {
    let mut mounts: Vec<ComputerMount> = Vec::new();
    for entry_raw in value.unwrap_or_default().split(',') {
        let entry = entry_raw.trim();
        if entry.is_empty() {
            continue;
        }
        let fail = |reason: String| {
            format!("Unsupported SANDBOX_COMPUTER_MOUNTS entry \"{entry}\": {reason}")
        };
        let parts: Vec<&str> = entry.split(':').map(|p| p.trim()).collect();
        let (raw_source, raw_target) = (parts.first(), parts.get(1));
        let (Some(raw_source), Some(raw_target)) = (raw_source, raw_target) else {
            return Err(fail("expected source:target[:ro|rw|rslave]".to_string()));
        };
        if raw_source.is_empty() || raw_target.is_empty() {
            return Err(fail("expected source:target[:ro|rw|rslave]".to_string()));
        }
        let options = &parts[2..];
        if !raw_source.starts_with('/') || !raw_target.starts_with('/') {
            return Err(fail("source and target must be absolute paths".to_string()));
        }
        if raw_source.split('/').any(|p| p == "..") || raw_target.split('/').any(|p| p == "..") {
            return Err(fail("paths must not contain ..".to_string()));
        }
        let source = clean_mount_path(raw_source);
        let target = clean_mount_path(raw_target);
        if !MOUNT_TARGET_ROOTS
            .iter()
            .any(|root| target.starts_with(&format!("{root}/")))
        {
            return Err(fail(format!(
                "target must be below {}",
                MOUNT_TARGET_ROOTS.join(", ")
            )));
        }
        if let Some(unknown) = options.iter().find(|o| !MOUNT_OPTIONS.contains(o)) {
            return Err(fail(format!("unknown option \"{unknown}\"")));
        }
        let has = |name: &str| options.contains(&name);
        if has("ro") && has("rw") {
            return Err(fail("both ro and rw".to_string()));
        }
        if has("rslave") && !has("rw") {
            return Err(fail("rslave requires rw".to_string()));
        }
        if let Some(overlap) = mounts.iter().find(|m| paths_overlap(&m.target, &target)) {
            return Err(fail(format!("target overlaps {}", overlap.target)));
        }
        mounts.push(ComputerMount {
            source,
            target,
            read_only: !has("rw"),
            propagation_rslave: has("rslave"),
        });
    }
    assert_computer_mount_sources(&mounts, protected_paths)?;
    Ok(mounts)
}

fn sha256_hex(value: &str) -> String {
    let digest = Sha256::digest(value.as_bytes());
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

/**
 * Host bridge interface name for a computer network. Linux caps interface
 * names at 15 bytes (IFNAMSIZ), so "rakazo-c" gets a 7-hex-char suffix
 * derived from the same digest as the network name.
 */
pub fn computer_bridge_name_for(bot_id: &str) -> String {
    format!("rakazo-c{}", &sha256_hex(bot_id)[..7])
}

/**
 * Owner label for this install's computer networks, derived from where the
 * computer homes live, hashed to keep host paths out. `volume_name` is the
 * data-directory volume's name when the supervisor runs in a container with
 * the data dir on a named volume.
 */
pub fn computer_network_owner_for(
    data_dir: &str,
    volume_name: Option<&str>,
    mount_source: Option<&str>,
) -> String {
    let root = match volume_name {
        Some(name) => format!("volume:{name}"),
        None => format!("path:{}", mount_source.unwrap_or(data_dir)),
    };
    sha256_hex(&root)[..32].to_string()
}

/**
 * Whether a network-create failure means this daemon may be unable to create
 * dual-stack networks: every capability error the daemon emits names IPv6 or
 * ip6tables, and the wording changes between releases, so match broadly.
 */
pub fn is_ipv6_network_unavailable(error: &str) -> bool {
    let lower = error.to_ascii_lowercase();
    lower.contains("ipv6") || lower.contains("ip6tables")
}

/// Older daemons say "fully subnetted", newer ones name the IPv4 pool.
pub fn is_address_pool_exhausted(error: &str) -> bool {
    let lower = error.to_ascii_lowercase();
    lower.contains("fully subnetted")
        || lower.contains("available, non-overlapping ipv4 address pool")
}

pub fn sanitize_identifier(bot_id: &str) -> String {
    let safe: String = bot_id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
        .take(40)
        .collect();
    if safe.is_empty() {
        "box".to_string()
    } else {
        safe
    }
}

pub fn container_name_for(bot_id: &str) -> String {
    format!("rakazo-bot-{}", sanitize_identifier(bot_id))
}

pub fn computer_network_name_for(bot_id: &str) -> String {
    // Keep distinct botIds on distinct networks even when sanitization
    // collapses characters (e.g. "a/b" and "ab").
    let hash = sha256_hex(bot_id);
    format!(
        "{}{}-{}",
        COMPUTER_NETWORK_PREFIX,
        sanitize_identifier(bot_id)
            .chars()
            .take(32)
            .collect::<String>(),
        &hash[..32]
    )
}

/** TS `screenPorts` display for an index (`:{displayStart + index}`). */
pub fn screen_display(index: i64) -> String {
    format!(":{}", 1 + index)
}

/// TS `@rakazo/core/node/sandbox-command` defaults.
pub const DEFAULT_SANDBOX_COMMAND_TIMEOUT_MS: u64 = 5 * 60_000;
pub const MAX_SANDBOX_COMMAND_TIMEOUT_MS: u64 = 60 * 60_000;

fn valid_sandbox_command_timeout(value: Option<u64>) -> Option<u64> {
    value.filter(|v| *v > 0 && *v <= MAX_SANDBOX_COMMAND_TIMEOUT_MS)
}

/** The deployment override (`SANDBOX_COMMAND_TIMEOUT_MS`), clamped to the max. */
pub fn sandbox_command_timeout_ms(env_value: Option<&str>) -> u64 {
    let configured: Option<u64> = env_value.and_then(|v| v.trim().parse().ok());
    if configured.is_some_and(|v| v > MAX_SANDBOX_COMMAND_TIMEOUT_MS) {
        return MAX_SANDBOX_COMMAND_TIMEOUT_MS;
    }
    valid_sandbox_command_timeout(configured).unwrap_or(DEFAULT_SANDBOX_COMMAND_TIMEOUT_MS)
}

/**
 * Bound a requested exec timeout (TS `boundedSandboxCommandTimeoutMs`): a
 * valid request wins, otherwise the deployment default applies.
 */
pub fn bounded_sandbox_command_timeout_ms(requested: Option<u64>, env_value: Option<&str>) -> u64 {
    valid_sandbox_command_timeout(requested)
        .unwrap_or_else(|| sandbox_command_timeout_ms(env_value))
}

/// Every spec-derived setting the supervisor resolves at startup (context.ts).
#[derive(Clone, Debug)]
pub struct ComputerSpecConfig {
    pub image: String,
    pub resource_limits: ComputerResourceLimits,
    pub screen_network_mode: ScreenNetworkMode,
    pub egress_setting: ComputerEgressSetting,
    pub dns: Option<Vec<String>>,
    pub compute_gpus: Option<i64>,
    pub browser_proxy_pac_url: Option<String>,
    pub mounts: Vec<ComputerMount>,
    pub space_computer_limit: i64,
    pub team_screen_limit: i64,
    pub screen_host: String,
}

impl ComputerSpecConfig {
    pub fn from_env(
        env: EnvLookup,
        protected_mount_paths: &[Option<String>],
    ) -> Result<Self, String> {
        Ok(Self {
            image: resolve_computer_image(
                env("RAKAZO_COMPUTER_IMAGE").as_deref(),
                env("RAKAZO_COMPUTER_IMAGE_TAG").as_deref(),
            ),
            resource_limits: computer_resource_limits(env)?,
            screen_network_mode: resolve_screen_network_mode(
                env("SANDBOX_SCREEN_NETWORK").as_deref(),
            )?,
            egress_setting: resolve_computer_egress_mode(
                env("SANDBOX_COMPUTER_EGRESS").as_deref(),
            )?,
            dns: resolve_computer_dns(env("SANDBOX_COMPUTER_DNS").as_deref())?,
            compute_gpus: resolve_computer_compute_gpus(
                env("SANDBOX_COMPUTER_COMPUTE_GPUS").as_deref(),
            )?,
            browser_proxy_pac_url: resolve_computer_browser_proxy_pac_url(
                env("SANDBOX_COMPUTER_BROWSER_PROXY_PAC_URL").as_deref(),
            )?,
            mounts: resolve_computer_mounts(
                env("SANDBOX_COMPUTER_MOUNTS").as_deref(),
                protected_mount_paths,
            )?,
            space_computer_limit: resolve_space_computer_limit(
                env("SANDBOX_MAX_COMPUTERS_PER_SPACE").as_deref(),
            )?,
            team_screen_limit: resolve_team_screen_limit(
                env("SANDBOX_TEAM_SCREEN_LIMIT").as_deref(),
            )?,
            screen_host: env("SANDBOX_SCREEN_HOST").unwrap_or_else(|| "127.0.0.1".to_string()),
        })
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    fn env_of(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> + use<> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |name: &str| map.get(name).cloned()
    }

    #[test]
    fn image_tag_appended_like_compose() {
        assert_eq!(resolve_computer_image(None, None), "rakazo/computer:local");
        assert_eq!(
            resolve_computer_image(Some("  "), Some("v1")),
            "rakazo/computer:local"
        );
        assert_eq!(
            resolve_computer_image(Some("rakazo/computer"), Some("v1.2")),
            "rakazo/computer:v1.2"
        );
        assert_eq!(
            resolve_computer_image(Some("rakazo/computer:v0"), Some("v1")),
            "rakazo/computer:v0"
        );
        assert_eq!(
            resolve_computer_image(Some("ghcr.io/x/computer@sha256:abc"), Some("v1")),
            "ghcr.io/x/computer@sha256:abc"
        );
    }

    #[test]
    fn registry_qualified_rule() {
        assert!(is_registry_qualified_image("ghcr.io/x/y"));
        assert!(is_registry_qualified_image("localhost:5000/y"));
        assert!(is_registry_qualified_image("MyRegistry/y"));
        assert!(!is_registry_qualified_image("rakazo/computer"));
        assert!(!is_registry_qualified_image("computer"));
    }

    #[test]
    fn memory_parsing_mirrors_ts() {
        assert_eq!(
            parse_memory_bytes("X", "2g").unwrap(),
            2 * 1024 * 1024 * 1024
        );
        assert_eq!(
            parse_memory_bytes("X", "1536m").unwrap(),
            1536 * 1024 * 1024
        );
        assert_eq!(parse_memory_bytes("X", "1073741824").unwrap(), 1073741824);
        assert!(
            parse_memory_bytes("X", "64k")
                .unwrap_err()
                .contains("at least 6m")
        );
        assert_eq!(parse_memory_bytes("X", "0").unwrap(), 0);
        assert_eq!(parse_memory_bytes("X", "unlimited").unwrap(), 0);
        assert!(
            parse_memory_bytes("X", "2t")
                .unwrap_err()
                .starts_with("X must be a size like")
        );
        assert!(
            parse_memory_bytes("X", "-1")
                .unwrap_err()
                .starts_with("X must be a size like")
        );
    }

    #[test]
    fn cpu_and_pids_parsing() {
        assert_eq!(parse_nano_cpus("X", "1.5").unwrap(), 1_500_000_000);
        assert_eq!(parse_nano_cpus("X", "0").unwrap(), 0);
        assert!(
            parse_nano_cpus("X", "abc")
                .unwrap_err()
                .contains("positive number of CPUs")
        );
        assert_eq!(parse_pids_limit("X", "2048").unwrap(), 2048);
        assert!(
            parse_pids_limit("X", "2.5")
                .unwrap_err()
                .contains("positive integer")
        );
    }

    #[test]
    fn resource_limit_defaults_and_swap_ceiling() {
        let env = env_of(&[]);
        let limits = computer_resource_limits(&env).unwrap();
        assert_eq!(limits.memory, 2 * 1024 * 1024 * 1024);
        assert_eq!(limits.memory_swap, limits.memory, "no swap: hard ceiling");
        assert_eq!(limits.nano_cpus, 2_000_000_000);
        assert_eq!(limits.pids_limit, 2048);

        let env = env_of(&[("RAKAZO_COMPUTER_SWAP", "unlimited")]);
        assert_eq!(computer_resource_limits(&env).unwrap().memory_swap, -1);

        let env = env_of(&[("RAKAZO_COMPUTER_MEMORY", "0")]);
        let limits = computer_resource_limits(&env).unwrap();
        assert_eq!(limits.memory, 0);
        assert_eq!(limits.memory_swap, 0);

        let env = env_of(&[("RAKAZO_COMPUTER_CPUS", "banana")]);
        assert_eq!(
            computer_resource_limits(&env).unwrap_err(),
            "RAKAZO_COMPUTER_CPUS must be a positive number of CPUs, received \"banana\""
        );
    }

    #[test]
    fn space_and_screen_limits() {
        assert_eq!(resolve_space_computer_limit(None).unwrap(), 0);
        assert_eq!(resolve_space_computer_limit(Some("unlimited")).unwrap(), 0);
        assert_eq!(resolve_space_computer_limit(Some("3")).unwrap(), 3);
        assert!(
            resolve_space_computer_limit(Some("0x"))
                .unwrap_err()
                .contains("SANDBOX_MAX_COMPUTERS_PER_SPACE")
        );
        assert_eq!(
            resolve_team_screen_limit(None).unwrap(),
            MAX_DESKTOP_DISPLAY
        );
        assert_eq!(
            resolve_team_screen_limit(Some("999999")).unwrap(),
            MAX_DESKTOP_DISPLAY
        );
        assert_eq!(resolve_team_screen_limit(Some("2")).unwrap(), 2);
    }

    #[test]
    fn network_and_egress_modes_reject_unknown_values() {
        assert_eq!(
            resolve_screen_network_mode(Some("internal")).unwrap(),
            ScreenNetworkMode::Internal
        );
        assert!(
            resolve_screen_network_mode(Some("host"))
                .unwrap_err()
                .contains("SANDBOX_SCREEN_NETWORK")
        );
        assert_eq!(
            resolve_computer_egress_mode(None).unwrap(),
            ComputerEgressSetting::Open
        );
        assert_eq!(
            resolve_computer_egress_mode(Some("auto")).unwrap(),
            ComputerEgressSetting::Auto
        );
        assert!(
            resolve_computer_egress_mode(Some("closed"))
                .unwrap_err()
                .contains("SANDBOX_COMPUTER_EGRESS")
        );
    }

    #[test]
    fn dns_and_gpu_settings() {
        assert_eq!(
            resolve_computer_dns(Some("1.1.1.1, 8.8.8.8")).unwrap(),
            Some(vec!["1.1.1.1".into(), "8.8.8.8".into()])
        );
        assert_eq!(resolve_computer_dns(None).unwrap(), None);
        assert!(
            resolve_computer_dns(Some("example.com"))
                .unwrap_err()
                .contains("example.com")
        );
        assert_eq!(
            resolve_computer_compute_gpus(Some("all")).unwrap(),
            Some(-1)
        );
        assert_eq!(resolve_computer_compute_gpus(Some("2")).unwrap(), Some(2));
        assert!(
            resolve_computer_compute_gpus(Some("0"))
                .unwrap_err()
                .contains("positive count")
        );
    }

    #[test]
    fn pac_url_validation() {
        assert_eq!(
            resolve_computer_browser_proxy_pac_url(Some("https://p/x.pac")).unwrap(),
            Some("https://p/x.pac".into())
        );
        assert_eq!(
            resolve_computer_browser_proxy_pac_url(Some("data:text/plain,hi")).unwrap(),
            Some("data:text/plain,hi".into())
        );
        assert!(
            resolve_computer_browser_proxy_pac_url(Some("ftp://p/x"))
                .unwrap_err()
                .contains("received ftp:")
        );
        assert!(
            resolve_computer_browser_proxy_pac_url(Some("not a url"))
                .unwrap_err()
                .contains("whitespace")
        );
    }

    #[test]
    fn mounts_parsing_and_protection() {
        let mounts = resolve_computer_mounts(Some("/srv/data:/mnt/data:rw"), &[]).unwrap();
        assert_eq!(mounts.len(), 1);
        assert!(!mounts[0].read_only);
        assert!(
            resolve_computer_mounts(Some("/srv/data:/home/x"), &[])
                .unwrap_err()
                .contains("target must be below")
        );
        assert!(
            resolve_computer_mounts(Some("/etc/passwd:/mnt/x"), &[])
                .unwrap_err()
                .contains("protected host path")
        );
        // Options are colon-separated; commas separate entries (TS splits
        // entries on ',' first, so "rw,rslave" is a second invalid entry).
        assert!(resolve_computer_mounts(Some("/srv/data:/mnt/x:rw:rslave"), &[]).is_ok());
        assert!(resolve_computer_mounts(Some("/srv/data:/mnt/x:rw,rslave"), &[]).is_err());
        assert!(
            resolve_computer_mounts(Some("/srv/../srv/data:/mnt/x"), &[])
                .unwrap_err()
                .contains("paths must not contain ..")
        );
    }

    #[test]
    fn naming_helpers() {
        assert_eq!(sanitize_identifier("a/b c"), "abc");
        assert_eq!(sanitize_identifier("///"), "box");
        assert_eq!(container_name_for("bot-1"), "rakazo-bot-bot-1");
        assert!(computer_bridge_name_for("bot-1").starts_with("rakazo-c"));
        assert_eq!(computer_bridge_name_for("bot-1").len(), 15);
        // Distinct botIds that sanitize alike still get distinct networks.
        assert_ne!(
            computer_network_name_for("a/b"),
            computer_network_name_for("ab")
        );
    }

    #[test]
    fn exec_timeout_bounding() {
        assert_eq!(bounded_sandbox_command_timeout_ms(Some(1000), None), 1000);
        assert_eq!(
            bounded_sandbox_command_timeout_ms(None, None),
            DEFAULT_SANDBOX_COMMAND_TIMEOUT_MS
        );
        assert_eq!(
            bounded_sandbox_command_timeout_ms(Some(u64::MAX), None),
            DEFAULT_SANDBOX_COMMAND_TIMEOUT_MS
        );
        assert_eq!(
            bounded_sandbox_command_timeout_ms(None, Some("99999999999")),
            MAX_SANDBOX_COMMAND_TIMEOUT_MS
        );
    }
}
