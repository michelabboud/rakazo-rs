//! TS source: ~/projects/rakazo/packages/adapters/src/computers/computer-providers.ts
//! TS source: ~/projects/rakazo/packages/adapters/src/computers/computer-provider-descriptor.ts
//! TS source: ~/projects/rakazo/packages/adapters/src/providers/computer/*/<kind>-computer.ts (18 descriptors)
//! TS source: ~/projects/rakazo/packages/adapter-kit/src/computers.ts (`SandboxKindCapabilities`)
//! TS source: ~/projects/rakazo/packages/contracts/src/models/provider-settings.ts (`ProviderSettingsField`)
//! Template adapted: ~/projects/paperclip-rs/crates/paperclip-adapters/src/vendor/pi.rs
//!   (typed vendor config parsed before spawn; emulator/fake twin first).
//! Template adapted: ~/projects/hermes-agent-rs/crates/hermes-llm/src/fake.rs
//!   (scripted fake shipped before the live provider path). TS spec wins on conflict.
//!
//! The 18-kind computer-provider descriptor registry: capabilities, env
//! bindings (names unchanged from TS), and Settings fields for every kind.
//! `create` is implemented for `fake` (Wave 2 [`crate::FakeSandboxProvider`])
//! and `none` (fails closed with the TS message). `docker` runs through
//! the supervisor HTTP client ([`DockerSupervisorHttp`]); every other live
//! kind fails with the typed not-yet-ported error at
//! `create` until its Wave 6 port lands. No network is touched here.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use crate::computers::{
    CommandRequest, ComputerActionRequest, ComputerActionResult, ComputerFileEntry, ComputerInput,
    ComputerObservation, ComputerRef, ControlLeaseRef, PortableFile, ProcessEvent,
    ProvisionRequest, SandboxError, SandboxProvider, ScreenRequest, ScreenSession, SnapshotRef,
    TerminalRequest, TerminalSession, WorkspaceExportLimits,
};
use crate::fake_sandbox::FakeSandboxProvider;
use crate::types::{AdapterContext, AdapterDescriptor};

/// Every computer provider kind, in TS `computerProviders` declaration order.
pub const KNOWN_KINDS: [&str; 18] = [
    "none",
    "docker",
    "boat",
    "wuying",
    "e2b",
    "novita",
    "daytona",
    "createos",
    "boxd",
    "instabox",
    "railway",
    "digitalocean",
    "kubernetes",
    "incus",
    "exe",
    "local-vm",
    "desktop",
    "fake",
];

/// TS `DEFAULT_COMPUTER_SCREEN` (core teach-recording.ts): 1280x800.
pub const DEFAULT_SCREEN_WIDTH: u32 = 1280;
pub const DEFAULT_SCREEN_HEIGHT: u32 = 800;

/// TS `HOST_COMPUTER_TRANSFER_MAX_FILE_BYTES` = min(8 MiB file cap,
/// floor(12 MiB / 4) * 3): the 8 MiB cap binds.
pub const HOST_COMPUTER_TRANSFER_MAX_FILE_BYTES: u64 = 8 * 1024 * 1024;

/// TS docker descriptor: supervisor default when no URL is wired.
pub const DOCKER_DEFAULT_SUPERVISOR_URL: &str = "http://127.0.0.1:7091";

/// TS `NO_SANDBOX_MESSAGE` (none-sandbox.ts), kept verbatim.
pub const NO_SANDBOX_MESSAGE: &str = "Computers unavailable. Set SANDBOX_PROVIDER=docker with SANDBOX_SUPERVISOR_TOKEN, or use e2b, novita, daytona, or boat with its API key.";

/// TS `SandboxKindCapabilities.serverHomeMount`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ServerHomeMount {
    Always,
    Optional,
    Never,
}

/// TS `SandboxKindCapabilities.remoteDiskMount`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RemoteDiskMount {
    InGuest,
    None,
}

/// TS `SandboxKindCapabilities` (adapter-kit computers.ts): what every
/// computer of one kind can do. Distinct from [`crate::computers::SandboxCapabilities`],
/// which is the per-provider `describe()` surface.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxKindCapabilities {
    pub terminal: bool,
    pub in_place_update: bool,
    pub native_shell: bool,
    pub runs_on_user_machine: bool,
    pub screen_width: u32,
    pub screen_height: u32,
    pub server_home_mount: ServerHomeMount,
    pub server_owns_stored_team_home: bool,
    pub stored_home_is_backup: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub browser_vm_memory: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_stopped_files: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_file_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sized_usage: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offers_host_computer: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_disk_mount: Option<RemoteDiskMount>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unavailable: Option<bool>,
}

/// How an env value is read (TS `optional` / `raw` / `pem` / `stringMap` /
/// `positiveInteger` helpers in computer-provider-descriptor.ts).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadMode {
    /// Trimmed value; blank counts as unset.
    Optional,
    /// Value exactly as set, untrimmed.
    Raw,
    /// PEM text trimmed, with literal `\n` escapes turned into newlines.
    Pem,
    /// JSON object of string values (error otherwise).
    StringMap,
    /// Positive safe integer (error otherwise).
    PositiveInteger,
    /// Kubernetes home claim: suppressed when `OBJECT_STORAGE_BUCKET` is set.
    KubernetesHomeClaim,
}

/// One env binding (TS `EnvBinding`): the `option` it sets, the env `name`
/// (unchanged from TS), whether the provider cannot run without it, and how
/// the value is read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EnvBinding {
    pub option: &'static str,
    pub name: &'static str,
    pub required: bool,
    pub read: ReadMode,
}

/// TS `ProviderSettingsField.kind`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SettingsFieldKind {
    Text,
    Secret,
    Url,
    Select,
    Toggle,
    List,
}

impl SettingsFieldKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            SettingsFieldKind::Text => "text",
            SettingsFieldKind::Secret => "secret",
            SettingsFieldKind::Url => "url",
            SettingsFieldKind::Select => "select",
            SettingsFieldKind::Toggle => "toggle",
            SettingsFieldKind::List => "list",
        }
    }
}

/// TS `ComputerSettingsField`: a settings field plus the option it sets.
/// `required` is true exactly when that option's env binding is required.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SettingsField {
    pub key: &'static str,
    pub option: &'static str,
    pub label: &'static str,
    pub kind: SettingsFieldKind,
    pub required: bool,
    pub destination: Option<&'static str>,
}

/// TS `ComputerSignInDefinition` (OAuth2 + PKCE data; the flow itself is
/// not ported here). Only Boat defines one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SignInDefinition {
    pub authorize_url: &'static str,
    pub token_url: &'static str,
    pub revoke_url: Option<&'static str>,
    pub scopes: &'static [&'static str],
    pub client_id_option: &'static str,
    pub client_secret_option: Option<&'static str>,
    /// The required setting a signed-in token stands in for.
    pub credential_option: &'static str,
}

/// TS `ComputerProviderDefinition.settings`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SettingsBlock {
    pub display_name: &'static str,
    pub per_account: bool,
    pub fields: Vec<SettingsField>,
    pub sign_in: Option<SignInDefinition>,
}

/// TS `ComputerProviderDefinition`: one provider's registry entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ComputerProviderDefinition {
    pub kind: &'static str,
    pub capabilities: SandboxKindCapabilities,
    pub env: Vec<EnvBinding>,
    pub settings: Option<SettingsBlock>,
}

/// TS `SandboxProviderOptions`: the settings options a provider reads,
/// plus the process-wired options (`supervisorUrl`/`supervisorToken`,
/// `hostComputerUrl`/`hostComputerToken`, `dataDir`). TS callback options
/// (`accessToken`, `onUnsafeStop`, `referenceInUse`, `unreferencedMachines`,
/// `publicUrlsOnly`) are not carried here; providers that need them take
/// them at construction in their Wave 6 port.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SandboxProviderOptions {
    pub supervisor_url: Option<String>,
    pub supervisor_token: Option<String>,
    pub host_computer_url: Option<String>,
    pub host_computer_token: Option<String>,
    pub data_dir: Option<String>,
    pub e2b_api_key: Option<String>,
    pub novita_api_key: Option<String>,
    pub sandbox_template: Option<String>,
    pub daytona_api_key: Option<String>,
    pub daytona_api_url: Option<String>,
    pub daytona_target: Option<String>,
    pub createos_api_key: Option<String>,
    pub createos_base_url: Option<String>,
    pub createos_shape: Option<String>,
    pub createos_rootfs: Option<String>,
    pub railway_api_token: Option<String>,
    pub railway_environment_id: Option<String>,
    pub railway_max_workspace_file_bytes: Option<String>,
    pub railway_sandbox_region: Option<String>,
    pub boat_api_key: Option<String>,
    pub boat_api_url: Option<String>,
    pub boat_oauth_client_id: Option<String>,
    pub boat_oauth_client_secret: Option<String>,
    pub boxd_api_key: Option<String>,
    pub boxd_org: Option<String>,
    pub instabox_api_key: Option<String>,
    pub digitalocean_token: Option<String>,
    pub kubernetes_namespace: Option<String>,
    pub kubernetes_runtime_class_name: Option<String>,
    pub kubernetes_computer_image: Option<String>,
    pub kubernetes_cpu_limit: Option<String>,
    pub kubernetes_memory_limit: Option<String>,
    pub kubernetes_pod_annotations: Option<HashMap<String, String>>,
    pub kubernetes_pod_labels: Option<HashMap<String, String>>,
    pub kubernetes_ready_timeout_ms: Option<u64>,
    pub kubernetes_home_claim: Option<String>,
    pub kubernetes_home_colocate_namespace: Option<String>,
    pub kubernetes_home_colocate_labels: Option<HashMap<String, String>>,
    pub incus_url: Option<String>,
    pub incus_client_cert: Option<String>,
    pub incus_client_key: Option<String>,
    pub incus_server_cert: Option<String>,
    pub incus_project: Option<String>,
    pub incus_computer_image: Option<String>,
    pub incus_cpu_limit: Option<String>,
    pub incus_memory_limit: Option<String>,
    pub incus_process_limit: Option<String>,
    pub exe_key: Option<String>,
    pub exe_tag: Option<String>,
    pub exe_computer_image: Option<String>,
    pub exe_cpus: Option<u64>,
    pub exe_memory: Option<String>,
    pub local_vm_cli: Option<String>,
    pub local_vm_computer_image: Option<String>,
    pub local_vm_cpus: Option<String>,
    pub local_vm_memory: Option<String>,
    pub wuying_access_key_id: Option<String>,
    pub wuying_access_key_secret: Option<String>,
    pub wuying_region_id: Option<String>,
    pub wuying_desktop_id: Option<String>,
    pub wuying_end_user_id: Option<String>,
    pub wuying_mcp_url: Option<String>,
    pub wuying_mcp_token: Option<String>,
}

fn bind(option: &'static str, name: &'static str, required: bool) -> EnvBinding {
    EnvBinding {
        option,
        name,
        required,
        read: ReadMode::Optional,
    }
}

fn bind_read(
    option: &'static str,
    name: &'static str,
    required: bool,
    read: ReadMode,
) -> EnvBinding {
    EnvBinding {
        option,
        name,
        required,
        read,
    }
}

fn field(
    key: &'static str,
    option: &'static str,
    label: &'static str,
    kind: SettingsFieldKind,
    required: bool,
) -> SettingsField {
    SettingsField {
        key,
        option,
        label,
        kind,
        required,
        destination: None,
    }
}

/// Common TS capability row: `DEFAULT_COMPUTER_SCREEN`, no mount, no extras.
fn caps(
    terminal: bool,
    in_place_update: bool,
    native_shell: bool,
    runs_on_user_machine: bool,
    mount: ServerHomeMount,
    owns_team_home: bool,
    stored_is_backup: bool,
) -> SandboxKindCapabilities {
    SandboxKindCapabilities {
        terminal,
        in_place_update,
        native_shell,
        runs_on_user_machine,
        screen_width: DEFAULT_SCREEN_WIDTH,
        screen_height: DEFAULT_SCREEN_HEIGHT,
        server_home_mount: mount,
        server_owns_stored_team_home: owns_team_home,
        stored_home_is_backup: stored_is_backup,
        browser_vm_memory: None,
        read_stopped_files: None,
        max_file_bytes: None,
        sized_usage: None,
        offers_host_computer: None,
        remote_disk_mount: None,
        unavailable: None,
    }
}

fn none_descriptor() -> ComputerProviderDefinition {
    let mut capabilities = caps(
        false,
        false,
        false,
        false,
        ServerHomeMount::Never,
        false,
        false,
    );
    capabilities.unavailable = Some(true);
    ComputerProviderDefinition {
        kind: "none",
        capabilities,
        env: Vec::new(),
        settings: None,
    }
}

fn docker_descriptor() -> ComputerProviderDefinition {
    let mut capabilities = caps(
        true,
        true,
        false,
        false,
        ServerHomeMount::Always,
        false,
        true,
    );
    capabilities.offers_host_computer = Some(true);
    ComputerProviderDefinition {
        kind: "docker",
        capabilities,
        // No env bindings: supervisorUrl/supervisorToken are process-wired
        // options (TS WiredOption), defaulting to DOCKER_DEFAULT_SUPERVISOR_URL.
        env: Vec::new(),
        settings: None,
    }
}

fn boat_descriptor() -> ComputerProviderDefinition {
    let mut capabilities = caps(
        true,
        true,
        false,
        false,
        ServerHomeMount::Never,
        true,
        false,
    );
    capabilities.screen_width = 1920;
    capabilities.screen_height = 1080;
    capabilities.read_stopped_files = Some(true);
    capabilities.sized_usage = Some(true);
    capabilities.browser_vm_memory = Some(true);
    capabilities.remote_disk_mount = Some(RemoteDiskMount::InGuest);
    ComputerProviderDefinition {
        kind: "boat",
        capabilities,
        env: vec![
            bind("boatApiKey", "BOAT_API_KEY", true),
            bind("boatApiUrl", "BOAT_API_URL", false),
            bind("boatOAuthClientId", "BOAT_OAUTH_CLIENT_ID", false),
            bind("boatOAuthClientSecret", "BOAT_OAUTH_CLIENT_SECRET", false),
        ],
        settings: Some(SettingsBlock {
            display_name: "Boat",
            per_account: true,
            fields: vec![
                field(
                    "apiKey",
                    "boatApiKey",
                    "API key",
                    SettingsFieldKind::Secret,
                    true,
                ),
                field(
                    "apiUrl",
                    "boatApiUrl",
                    "API URL",
                    SettingsFieldKind::Url,
                    false,
                ),
            ],
            sign_in: Some(SignInDefinition {
                authorize_url: "https://boat.dev/api/boat/oauth2/authorize",
                token_url: "https://boat.dev/api/boat/oauth2/token",
                revoke_url: Some("https://boat.dev/api/boat/oauth2/revoke"),
                scopes: &[
                    "sandbox.read",
                    "sandbox.create",
                    "sandbox.resume",
                    "sandbox.update",
                    "sandbox.stop",
                    "sandbox.delete-own",
                    "exec",
                    "file.read",
                    "file.write",
                    "desktop",
                    "host",
                    "snapshot.read",
                    "snapshot.write",
                ],
                client_id_option: "boatOAuthClientId",
                client_secret_option: Some("boatOAuthClientSecret"),
                credential_option: "boatApiKey",
            }),
        }),
    }
}

fn wuying_descriptor() -> ComputerProviderDefinition {
    let mcp_token = SettingsField {
        destination: Some("mcpUrl"),
        ..field(
            "mcpToken",
            "wuyingMcpToken",
            "MCP token",
            SettingsFieldKind::Secret,
            true,
        )
    };
    ComputerProviderDefinition {
        kind: "wuying",
        capabilities: caps(
            false,
            false,
            true,
            false,
            ServerHomeMount::Never,
            false,
            true,
        ),
        env: vec![
            bind("wuyingAccessKeyId", "WUYING_ACCESS_KEY_ID", true),
            bind("wuyingAccessKeySecret", "WUYING_ACCESS_KEY_SECRET", true),
            bind("wuyingRegionId", "WUYING_REGION_ID", false),
            bind("wuyingDesktopId", "WUYING_DESKTOP_ID", true),
            bind("wuyingEndUserId", "WUYING_END_USER_ID", true),
            bind("wuyingMcpUrl", "WUYING_MCP_URL", true),
            bind("wuyingMcpToken", "WUYING_MCP_TOKEN", true),
        ],
        settings: Some(SettingsBlock {
            display_name: "Wuying",
            per_account: true,
            fields: vec![
                field(
                    "desktopId",
                    "wuyingDesktopId",
                    "Desktop ID",
                    SettingsFieldKind::Text,
                    true,
                ),
                field(
                    "endUserId",
                    "wuyingEndUserId",
                    "End user ID",
                    SettingsFieldKind::Text,
                    true,
                ),
                field(
                    "regionId",
                    "wuyingRegionId",
                    "Region",
                    SettingsFieldKind::Text,
                    false,
                ),
                field(
                    "accessKeyId",
                    "wuyingAccessKeyId",
                    "AccessKey ID",
                    SettingsFieldKind::Secret,
                    true,
                ),
                field(
                    "accessKeySecret",
                    "wuyingAccessKeySecret",
                    "AccessKey secret",
                    SettingsFieldKind::Secret,
                    true,
                ),
                field(
                    "mcpUrl",
                    "wuyingMcpUrl",
                    "MCP gateway URL",
                    SettingsFieldKind::Url,
                    true,
                ),
                mcp_token,
            ],
            sign_in: None,
        }),
    }
}

fn cloud_descriptor(
    kind: &'static str,
    terminal: bool,
    env: Vec<EnvBinding>,
    settings: Option<SettingsBlock>,
) -> ComputerProviderDefinition {
    let mut capabilities = caps(
        terminal,
        true,
        false,
        false,
        ServerHomeMount::Never,
        true,
        false,
    );
    capabilities.remote_disk_mount = Some(RemoteDiskMount::InGuest);
    ComputerProviderDefinition {
        kind,
        capabilities,
        env,
        settings,
    }
}

fn e2b_descriptor() -> ComputerProviderDefinition {
    cloud_descriptor(
        "e2b",
        true,
        vec![bind_read("e2bApiKey", "E2B_API_KEY", true, ReadMode::Raw)],
        Some(SettingsBlock {
            display_name: "E2B",
            per_account: false,
            fields: vec![field(
                "apiKey",
                "e2bApiKey",
                "API key",
                SettingsFieldKind::Secret,
                true,
            )],
            sign_in: None,
        }),
    )
}

fn novita_descriptor() -> ComputerProviderDefinition {
    cloud_descriptor(
        "novita",
        true,
        vec![
            bind("novitaApiKey", "NOVITA_API_KEY", true),
            bind("sandboxTemplate", "SANDBOX_TEMPLATE", false),
        ],
        Some(SettingsBlock {
            display_name: "Novita",
            per_account: false,
            fields: vec![
                field(
                    "apiKey",
                    "novitaApiKey",
                    "API key",
                    SettingsFieldKind::Secret,
                    true,
                ),
                field(
                    "template",
                    "sandboxTemplate",
                    "Template",
                    SettingsFieldKind::Text,
                    false,
                ),
            ],
            sign_in: None,
        }),
    )
}

fn daytona_descriptor() -> ComputerProviderDefinition {
    cloud_descriptor(
        "daytona",
        true,
        vec![
            bind_read("daytonaApiKey", "DAYTONA_API_KEY", true, ReadMode::Raw),
            bind_read("daytonaApiUrl", "DAYTONA_API_URL", false, ReadMode::Raw),
            bind_read("daytonaTarget", "DAYTONA_TARGET", false, ReadMode::Raw),
        ],
        Some(SettingsBlock {
            display_name: "Daytona",
            per_account: false,
            fields: vec![
                field(
                    "apiKey",
                    "daytonaApiKey",
                    "API key",
                    SettingsFieldKind::Secret,
                    true,
                ),
                field(
                    "apiUrl",
                    "daytonaApiUrl",
                    "API URL",
                    SettingsFieldKind::Url,
                    false,
                ),
                field(
                    "target",
                    "daytonaTarget",
                    "Target",
                    SettingsFieldKind::Text,
                    false,
                ),
            ],
            sign_in: None,
        }),
    )
}

fn createos_descriptor() -> ComputerProviderDefinition {
    cloud_descriptor(
        "createos",
        false,
        vec![
            bind_read(
                "createosApiKey",
                "CREATEOS_SANDBOX_API_KEY",
                true,
                ReadMode::Raw,
            ),
            bind_read(
                "createosBaseUrl",
                "CREATEOS_SANDBOX_BASE_URL",
                false,
                ReadMode::Raw,
            ),
            bind_read(
                "createosShape",
                "CREATEOS_SANDBOX_SHAPE",
                false,
                ReadMode::Raw,
            ),
            bind_read(
                "createosRootfs",
                "CREATEOS_SANDBOX_ROOTFS",
                false,
                ReadMode::Raw,
            ),
        ],
        Some(SettingsBlock {
            display_name: "CreateOS",
            per_account: false,
            fields: vec![
                field(
                    "apiKey",
                    "createosApiKey",
                    "API key",
                    SettingsFieldKind::Secret,
                    true,
                ),
                field(
                    "baseUrl",
                    "createosBaseUrl",
                    "API URL",
                    SettingsFieldKind::Url,
                    false,
                ),
                field(
                    "shape",
                    "createosShape",
                    "Shape",
                    SettingsFieldKind::Text,
                    false,
                ),
                field(
                    "rootfs",
                    "createosRootfs",
                    "Root filesystem",
                    SettingsFieldKind::Text,
                    false,
                ),
            ],
            sign_in: None,
        }),
    )
}

fn boxd_descriptor() -> ComputerProviderDefinition {
    cloud_descriptor(
        "boxd",
        true,
        vec![
            bind("boxdApiKey", "BOXD_API_KEY", true),
            bind("boxdOrg", "BOXD_ORG", false),
        ],
        Some(SettingsBlock {
            display_name: "Boxd",
            per_account: false,
            fields: vec![
                field(
                    "apiKey",
                    "boxdApiKey",
                    "API key",
                    SettingsFieldKind::Secret,
                    true,
                ),
                field(
                    "org",
                    "boxdOrg",
                    "Organization",
                    SettingsFieldKind::Text,
                    false,
                ),
            ],
            sign_in: None,
        }),
    )
}

fn instabox_descriptor() -> ComputerProviderDefinition {
    let mut definition = cloud_descriptor(
        "instabox",
        true,
        vec![bind("instaboxApiKey", "INSTABOX_API_KEY", true)],
        Some(SettingsBlock {
            display_name: "InstaBox",
            per_account: false,
            fields: vec![field(
                "apiKey",
                "instaboxApiKey",
                "API key",
                SettingsFieldKind::Secret,
                true,
            )],
            sign_in: None,
        }),
    );
    definition.capabilities.sized_usage = Some(true);
    definition
}

fn railway_descriptor() -> ComputerProviderDefinition {
    ComputerProviderDefinition {
        kind: "railway",
        capabilities: caps(
            true,
            true,
            false,
            false,
            ServerHomeMount::Never,
            true,
            false,
        ),
        env: vec![
            bind_read("railwayApiToken", "RAILWAY_API_TOKEN", true, ReadMode::Raw),
            bind_read(
                "railwayEnvironmentId",
                "RAILWAY_ENVIRONMENT_ID",
                true,
                ReadMode::Raw,
            ),
            bind_read(
                "railwayMaxWorkspaceFileBytes",
                "RAILWAY_MAX_WORKSPACE_FILE_BYTES",
                false,
                ReadMode::Raw,
            ),
            bind("railwaySandboxRegion", "RAILWAY_SANDBOX_REGION", false),
        ],
        settings: Some(SettingsBlock {
            display_name: "Railway",
            per_account: false,
            fields: vec![
                field(
                    "apiToken",
                    "railwayApiToken",
                    "API token",
                    SettingsFieldKind::Secret,
                    true,
                ),
                field(
                    "environmentId",
                    "railwayEnvironmentId",
                    "Environment ID",
                    SettingsFieldKind::Text,
                    true,
                ),
                field(
                    "region",
                    "railwaySandboxRegion",
                    "Region",
                    SettingsFieldKind::Text,
                    false,
                ),
            ],
            sign_in: None,
        }),
    }
}

fn digitalocean_descriptor() -> ComputerProviderDefinition {
    ComputerProviderDefinition {
        kind: "digitalocean",
        capabilities: caps(
            true,
            true,
            false,
            false,
            ServerHomeMount::Never,
            true,
            false,
        ),
        env: vec![bind("digitaloceanToken", "DIGITALOCEAN_TOKEN", true)],
        settings: Some(SettingsBlock {
            display_name: "DigitalOcean",
            per_account: false,
            fields: vec![field(
                "token",
                "digitaloceanToken",
                "API token",
                SettingsFieldKind::Secret,
                true,
            )],
            sign_in: None,
        }),
    }
}

fn kubernetes_descriptor() -> ComputerProviderDefinition {
    ComputerProviderDefinition {
        kind: "kubernetes",
        capabilities: caps(
            true,
            true,
            false,
            false,
            ServerHomeMount::Optional,
            true,
            false,
        ),
        env: vec![
            bind("kubernetesNamespace", "KUBERNETES_SANDBOX_NAMESPACE", false),
            bind(
                "kubernetesRuntimeClassName",
                "KUBERNETES_SANDBOX_RUNTIME_CLASS_NAME",
                false,
            ),
            bind(
                "kubernetesComputerImage",
                "KUBERNETES_SANDBOX_COMPUTER_IMAGE",
                false,
            ),
            bind("kubernetesCpuLimit", "KUBERNETES_SANDBOX_CPU_LIMIT", false),
            bind(
                "kubernetesMemoryLimit",
                "KUBERNETES_SANDBOX_MEMORY_LIMIT",
                false,
            ),
            bind_read(
                "kubernetesPodAnnotations",
                "KUBERNETES_SANDBOX_POD_ANNOTATIONS",
                false,
                ReadMode::StringMap,
            ),
            bind_read(
                "kubernetesPodLabels",
                "KUBERNETES_SANDBOX_POD_LABELS",
                false,
                ReadMode::StringMap,
            ),
            bind_read(
                "kubernetesReadyTimeoutMs",
                "KUBERNETES_SANDBOX_READY_TIMEOUT_MS",
                false,
                ReadMode::PositiveInteger,
            ),
            bind_read(
                "kubernetesHomeClaim",
                "KUBERNETES_SANDBOX_HOME_CLAIM",
                false,
                ReadMode::KubernetesHomeClaim,
            ),
            bind(
                "kubernetesHomeColocateNamespace",
                "KUBERNETES_SANDBOX_HOME_COLOCATE_NAMESPACE",
                false,
            ),
            bind_read(
                "kubernetesHomeColocateLabels",
                "KUBERNETES_SANDBOX_HOME_COLOCATE_LABELS",
                false,
                ReadMode::StringMap,
            ),
        ],
        settings: None,
    }
}

fn incus_descriptor() -> ComputerProviderDefinition {
    ComputerProviderDefinition {
        kind: "incus",
        capabilities: caps(
            true,
            true,
            false,
            false,
            ServerHomeMount::Never,
            true,
            false,
        ),
        env: vec![
            bind("incusUrl", "INCUS_SANDBOX_URL", true),
            bind_read(
                "incusClientCert",
                "INCUS_SANDBOX_CLIENT_CERT",
                true,
                ReadMode::Pem,
            ),
            bind_read(
                "incusClientKey",
                "INCUS_SANDBOX_CLIENT_KEY",
                true,
                ReadMode::Pem,
            ),
            bind_read(
                "incusServerCert",
                "INCUS_SANDBOX_SERVER_CERT",
                false,
                ReadMode::Pem,
            ),
            bind("incusProject", "INCUS_SANDBOX_PROJECT", false),
            bind("incusComputerImage", "INCUS_SANDBOX_COMPUTER_IMAGE", false),
            bind("incusCpuLimit", "INCUS_SANDBOX_CPU_LIMIT", false),
            bind("incusMemoryLimit", "INCUS_SANDBOX_MEMORY_LIMIT", false),
            bind("incusProcessLimit", "INCUS_SANDBOX_PROCESS_LIMIT", false),
        ],
        settings: None,
    }
}

fn exe_descriptor() -> ComputerProviderDefinition {
    ComputerProviderDefinition {
        kind: "exe",
        capabilities: caps(
            true,
            true,
            false,
            false,
            ServerHomeMount::Never,
            true,
            false,
        ),
        env: vec![
            bind("exeKey", "EXE_SANDBOX_KEY", true),
            bind("exeTag", "EXE_SANDBOX_TAG", false),
            bind("exeComputerImage", "EXE_SANDBOX_COMPUTER_IMAGE", false),
            bind_read(
                "exeCpus",
                "EXE_SANDBOX_CPUS",
                false,
                ReadMode::PositiveInteger,
            ),
            bind("exeMemory", "EXE_SANDBOX_MEMORY", false),
        ],
        settings: None,
    }
}

fn local_vm_descriptor() -> ComputerProviderDefinition {
    let mut capabilities = caps(
        true,
        true,
        false,
        false,
        ServerHomeMount::Never,
        true,
        false,
    );
    capabilities.offers_host_computer = Some(true);
    ComputerProviderDefinition {
        kind: "local-vm",
        capabilities,
        env: vec![
            bind("localVmCli", "LOCAL_VM_CLI", false),
            bind("localVmComputerImage", "LOCAL_VM_COMPUTER_IMAGE", false),
            bind("localVmCpus", "LOCAL_VM_CPUS", false),
            bind("localVmMemory", "LOCAL_VM_MEMORY", false),
        ],
        settings: None,
    }
}

fn desktop_descriptor() -> ComputerProviderDefinition {
    let mut capabilities = caps(
        false,
        false,
        true,
        true,
        ServerHomeMount::Never,
        false,
        true,
    );
    capabilities.max_file_bytes = Some(HOST_COMPUTER_TRANSFER_MAX_FILE_BYTES);
    ComputerProviderDefinition {
        kind: "desktop",
        capabilities,
        env: Vec::new(),
        settings: None,
    }
}

fn fake_descriptor() -> ComputerProviderDefinition {
    ComputerProviderDefinition {
        kind: "fake",
        capabilities: caps(
            true,
            true,
            false,
            false,
            ServerHomeMount::Never,
            false,
            false,
        ),
        env: Vec::new(),
        settings: None,
    }
}

/// Every descriptor, in [`KNOWN_KINDS`] order (TS `computerProviders`).
pub fn computer_providers() -> Vec<ComputerProviderDefinition> {
    vec![
        none_descriptor(),
        docker_descriptor(),
        boat_descriptor(),
        wuying_descriptor(),
        e2b_descriptor(),
        novita_descriptor(),
        daytona_descriptor(),
        createos_descriptor(),
        boxd_descriptor(),
        instabox_descriptor(),
        railway_descriptor(),
        digitalocean_descriptor(),
        kubernetes_descriptor(),
        incus_descriptor(),
        exe_descriptor(),
        local_vm_descriptor(),
        desktop_descriptor(),
        fake_descriptor(),
    ]
}

/// TS `isKnownSandboxKind`.
pub fn is_known_kind(kind: &str) -> bool {
    KNOWN_KINDS.contains(&kind)
}

/// The descriptor for `kind`, or `None` when this build has no provider for it.
pub fn descriptor(kind: &str) -> Option<ComputerProviderDefinition> {
    computer_providers().into_iter().find(|d| d.kind == kind)
}

/// TS `sandboxKindCapabilities`: the kind's row, or the
/// undeclared row for a kind this build does not know.
pub fn sandbox_kind_capabilities(kind: &str) -> SandboxKindCapabilities {
    match descriptor(kind) {
        Some(definition) => definition.capabilities,
        None => SandboxKindCapabilities {
            terminal: false,
            in_place_update: true,
            native_shell: false,
            runs_on_user_machine: false,
            screen_width: DEFAULT_SCREEN_WIDTH,
            screen_height: DEFAULT_SCREEN_HEIGHT,
            server_home_mount: ServerHomeMount::Never,
            server_owns_stored_team_home: false,
            stored_home_is_backup: false,
            browser_vm_memory: None,
            read_stopped_files: None,
            max_file_bytes: None,
            sized_usage: None,
            offers_host_computer: None,
            remote_disk_mount: None,
            unavailable: None,
        },
    }
}

/// Registry and construction failures. `NotYetPorted` messages name the kind.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ComputerProviderError {
    #[error("unknown computer provider kind: {0}")]
    UnknownKind(String),
    #[error("computer provider {kind} not yet ported: {detail}")]
    NotYetPorted { kind: String, detail: String },
    #[error("missing required environment for {kind}: {names}", names = names.join(", "))]
    MissingRequiredEnv { kind: String, names: Vec<String> },
    #[error("{name} must be a JSON object of string values")]
    InvalidStringMap { name: String },
    #[error("{name} must be a positive integer")]
    InvalidPositiveInteger { name: String },
    #[error("{0}")]
    InvalidSettings(String),
}

pub fn optional_trimmed(value: Option<&String>) -> Option<String> {
    value.and_then(|v| {
        let trimmed = v.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        }
    })
}

pub enum ParsedValue {
    Text(Option<String>),
    Map(Option<HashMap<String, String>>),
    Int(Option<u64>),
}

pub fn parse_binding(
    binding: &EnvBinding,
    source: &HashMap<String, String>,
) -> Result<ParsedValue, ComputerProviderError> {
    let raw = source.get(binding.name);
    match binding.read {
        ReadMode::Optional => Ok(ParsedValue::Text(optional_trimmed(raw))),
        ReadMode::Raw => Ok(ParsedValue::Text(raw.cloned())),
        ReadMode::Pem => Ok(ParsedValue::Text(
            optional_trimmed(raw).map(|v| v.replace("\\n", "\n")),
        )),
        ReadMode::StringMap => {
            let Some(configured) = optional_trimmed(raw) else {
                return Ok(ParsedValue::Map(None));
            };
            let parsed: serde_json::Value = serde_json::from_str(&configured).map_err(|_| {
                ComputerProviderError::InvalidStringMap {
                    name: binding.name.to_string(),
                }
            })?;
            let Some(object) = parsed.as_object() else {
                return Err(ComputerProviderError::InvalidStringMap {
                    name: binding.name.to_string(),
                });
            };
            let mut map = HashMap::new();
            for (key, value) in object {
                let Some(text) = value.as_str() else {
                    return Err(ComputerProviderError::InvalidStringMap {
                        name: binding.name.to_string(),
                    });
                };
                map.insert(key.clone(), text.to_string());
            }
            Ok(ParsedValue::Map(Some(map)))
        }
        ReadMode::PositiveInteger => {
            let Some(configured) = optional_trimmed(raw) else {
                return Ok(ParsedValue::Int(None));
            };
            match configured.parse::<u64>() {
                // TS rejects non-integers and values <= 0; u64 parse also
                // rejects negatives and fractions in one step.
                Ok(value) if value > 0 => Ok(ParsedValue::Int(Some(value))),
                _ => Err(ComputerProviderError::InvalidPositiveInteger {
                    name: binding.name.to_string(),
                }),
            }
        }
        ReadMode::KubernetesHomeClaim => {
            if optional_trimmed(source.get("OBJECT_STORAGE_BUCKET")).is_some() {
                Ok(ParsedValue::Text(None))
            } else {
                Ok(ParsedValue::Text(optional_trimmed(raw)))
            }
        }
    }
}

pub fn assign(options: &mut SandboxProviderOptions, option: &str, value: ParsedValue) -> bool {
    match (option, value) {
        ("e2bApiKey", ParsedValue::Text(v)) => options.e2b_api_key = v,
        ("novitaApiKey", ParsedValue::Text(v)) => options.novita_api_key = v,
        ("sandboxTemplate", ParsedValue::Text(v)) => options.sandbox_template = v,
        ("daytonaApiKey", ParsedValue::Text(v)) => options.daytona_api_key = v,
        ("daytonaApiUrl", ParsedValue::Text(v)) => options.daytona_api_url = v,
        ("daytonaTarget", ParsedValue::Text(v)) => options.daytona_target = v,
        ("createosApiKey", ParsedValue::Text(v)) => options.createos_api_key = v,
        ("createosBaseUrl", ParsedValue::Text(v)) => options.createos_base_url = v,
        ("createosShape", ParsedValue::Text(v)) => options.createos_shape = v,
        ("createosRootfs", ParsedValue::Text(v)) => options.createos_rootfs = v,
        ("railwayApiToken", ParsedValue::Text(v)) => options.railway_api_token = v,
        ("railwayEnvironmentId", ParsedValue::Text(v)) => options.railway_environment_id = v,
        ("railwayMaxWorkspaceFileBytes", ParsedValue::Text(v)) => {
            options.railway_max_workspace_file_bytes = v
        }
        ("railwaySandboxRegion", ParsedValue::Text(v)) => options.railway_sandbox_region = v,
        ("boatApiKey", ParsedValue::Text(v)) => options.boat_api_key = v,
        ("boatApiUrl", ParsedValue::Text(v)) => options.boat_api_url = v,
        ("boatOAuthClientId", ParsedValue::Text(v)) => options.boat_oauth_client_id = v,
        ("boatOAuthClientSecret", ParsedValue::Text(v)) => options.boat_oauth_client_secret = v,
        ("boxdApiKey", ParsedValue::Text(v)) => options.boxd_api_key = v,
        ("boxdOrg", ParsedValue::Text(v)) => options.boxd_org = v,
        ("instaboxApiKey", ParsedValue::Text(v)) => options.instabox_api_key = v,
        ("digitaloceanToken", ParsedValue::Text(v)) => options.digitalocean_token = v,
        ("kubernetesNamespace", ParsedValue::Text(v)) => options.kubernetes_namespace = v,
        ("kubernetesRuntimeClassName", ParsedValue::Text(v)) => {
            options.kubernetes_runtime_class_name = v
        }
        ("kubernetesComputerImage", ParsedValue::Text(v)) => options.kubernetes_computer_image = v,
        ("kubernetesCpuLimit", ParsedValue::Text(v)) => options.kubernetes_cpu_limit = v,
        ("kubernetesMemoryLimit", ParsedValue::Text(v)) => options.kubernetes_memory_limit = v,
        ("kubernetesPodAnnotations", ParsedValue::Map(v)) => options.kubernetes_pod_annotations = v,
        ("kubernetesPodLabels", ParsedValue::Map(v)) => options.kubernetes_pod_labels = v,
        ("kubernetesReadyTimeoutMs", ParsedValue::Int(v)) => {
            options.kubernetes_ready_timeout_ms = v
        }
        ("kubernetesHomeClaim", ParsedValue::Text(v)) => options.kubernetes_home_claim = v,
        ("kubernetesHomeColocateNamespace", ParsedValue::Text(v)) => {
            options.kubernetes_home_colocate_namespace = v
        }
        ("kubernetesHomeColocateLabels", ParsedValue::Map(v)) => {
            options.kubernetes_home_colocate_labels = v
        }
        ("incusUrl", ParsedValue::Text(v)) => options.incus_url = v,
        ("incusClientCert", ParsedValue::Text(v)) => options.incus_client_cert = v,
        ("incusClientKey", ParsedValue::Text(v)) => options.incus_client_key = v,
        ("incusServerCert", ParsedValue::Text(v)) => options.incus_server_cert = v,
        ("incusProject", ParsedValue::Text(v)) => options.incus_project = v,
        ("incusComputerImage", ParsedValue::Text(v)) => options.incus_computer_image = v,
        ("incusCpuLimit", ParsedValue::Text(v)) => options.incus_cpu_limit = v,
        ("incusMemoryLimit", ParsedValue::Text(v)) => options.incus_memory_limit = v,
        ("incusProcessLimit", ParsedValue::Text(v)) => options.incus_process_limit = v,
        ("exeKey", ParsedValue::Text(v)) => options.exe_key = v,
        ("exeTag", ParsedValue::Text(v)) => options.exe_tag = v,
        ("exeComputerImage", ParsedValue::Text(v)) => options.exe_computer_image = v,
        ("exeCpus", ParsedValue::Int(v)) => options.exe_cpus = v,
        ("exeMemory", ParsedValue::Text(v)) => options.exe_memory = v,
        ("localVmCli", ParsedValue::Text(v)) => options.local_vm_cli = v,
        ("localVmComputerImage", ParsedValue::Text(v)) => options.local_vm_computer_image = v,
        ("localVmCpus", ParsedValue::Text(v)) => options.local_vm_cpus = v,
        ("localVmMemory", ParsedValue::Text(v)) => options.local_vm_memory = v,
        ("wuyingAccessKeyId", ParsedValue::Text(v)) => options.wuying_access_key_id = v,
        ("wuyingAccessKeySecret", ParsedValue::Text(v)) => options.wuying_access_key_secret = v,
        ("wuyingRegionId", ParsedValue::Text(v)) => options.wuying_region_id = v,
        ("wuyingDesktopId", ParsedValue::Text(v)) => options.wuying_desktop_id = v,
        ("wuyingEndUserId", ParsedValue::Text(v)) => options.wuying_end_user_id = v,
        ("wuyingMcpUrl", ParsedValue::Text(v)) => options.wuying_mcp_url = v,
        ("wuyingMcpToken", ParsedValue::Text(v)) => options.wuying_mcp_token = v,
        _ => return false,
    }
    true
}

pub fn option_is_set(options: &SandboxProviderOptions, option: &str) -> bool {
    // Text options count as set when Some (raw "" is set, matching TS `raw`);
    // map/int options when Some. Every binding's option is assigned above.
    match option {
        "e2bApiKey" => options.e2b_api_key.is_some(),
        "novitaApiKey" => options.novita_api_key.is_some(),
        "sandboxTemplate" => options.sandbox_template.is_some(),
        "daytonaApiKey" => options.daytona_api_key.is_some(),
        "daytonaApiUrl" => options.daytona_api_url.is_some(),
        "daytonaTarget" => options.daytona_target.is_some(),
        "createosApiKey" => options.createos_api_key.is_some(),
        "createosBaseUrl" => options.createos_base_url.is_some(),
        "createosShape" => options.createos_shape.is_some(),
        "createosRootfs" => options.createos_rootfs.is_some(),
        "railwayApiToken" => options.railway_api_token.is_some(),
        "railwayEnvironmentId" => options.railway_environment_id.is_some(),
        "railwayMaxWorkspaceFileBytes" => options.railway_max_workspace_file_bytes.is_some(),
        "railwaySandboxRegion" => options.railway_sandbox_region.is_some(),
        "boatApiKey" => options.boat_api_key.is_some(),
        "boatApiUrl" => options.boat_api_url.is_some(),
        "boatOAuthClientId" => options.boat_oauth_client_id.is_some(),
        "boatOAuthClientSecret" => options.boat_oauth_client_secret.is_some(),
        "boxdApiKey" => options.boxd_api_key.is_some(),
        "boxdOrg" => options.boxd_org.is_some(),
        "instaboxApiKey" => options.instabox_api_key.is_some(),
        "digitaloceanToken" => options.digitalocean_token.is_some(),
        "kubernetesNamespace" => options.kubernetes_namespace.is_some(),
        "kubernetesRuntimeClassName" => options.kubernetes_runtime_class_name.is_some(),
        "kubernetesComputerImage" => options.kubernetes_computer_image.is_some(),
        "kubernetesCpuLimit" => options.kubernetes_cpu_limit.is_some(),
        "kubernetesMemoryLimit" => options.kubernetes_memory_limit.is_some(),
        "kubernetesPodAnnotations" => options.kubernetes_pod_annotations.is_some(),
        "kubernetesPodLabels" => options.kubernetes_pod_labels.is_some(),
        "kubernetesReadyTimeoutMs" => options.kubernetes_ready_timeout_ms.is_some(),
        "kubernetesHomeClaim" => options.kubernetes_home_claim.is_some(),
        "kubernetesHomeColocateNamespace" => options.kubernetes_home_colocate_namespace.is_some(),
        "kubernetesHomeColocateLabels" => options.kubernetes_home_colocate_labels.is_some(),
        "incusUrl" => options.incus_url.is_some(),
        "incusClientCert" => options.incus_client_cert.is_some(),
        "incusClientKey" => options.incus_client_key.is_some(),
        "incusServerCert" => options.incus_server_cert.is_some(),
        "incusProject" => options.incus_project.is_some(),
        "incusComputerImage" => options.incus_computer_image.is_some(),
        "incusCpuLimit" => options.incus_cpu_limit.is_some(),
        "incusMemoryLimit" => options.incus_memory_limit.is_some(),
        "incusProcessLimit" => options.incus_process_limit.is_some(),
        "exeKey" => options.exe_key.is_some(),
        "exeTag" => options.exe_tag.is_some(),
        "exeComputerImage" => options.exe_computer_image.is_some(),
        "exeCpus" => options.exe_cpus.is_some(),
        "exeMemory" => options.exe_memory.is_some(),
        "localVmCli" => options.local_vm_cli.is_some(),
        "localVmComputerImage" => options.local_vm_computer_image.is_some(),
        "localVmCpus" => options.local_vm_cpus.is_some(),
        "localVmMemory" => options.local_vm_memory.is_some(),
        "wuyingAccessKeyId" => options.wuying_access_key_id.is_some(),
        "wuyingAccessKeySecret" => options.wuying_access_key_secret.is_some(),
        "wuyingRegionId" => options.wuying_region_id.is_some(),
        "wuyingDesktopId" => options.wuying_desktop_id.is_some(),
        "wuyingEndUserId" => options.wuying_end_user_id.is_some(),
        "wuyingMcpUrl" => options.wuying_mcp_url.is_some(),
        "wuyingMcpToken" => options.wuying_mcp_token.is_some(),
        "hostComputerUrl" => options.host_computer_url.is_some(),
        "hostComputerToken" => options.host_computer_token.is_some(),
        _ => false,
    }
}

/// Resolves `kind`'s env bindings against `source` into options, applying
/// each binding's read mode. Fails with every missing required env name,
/// or on the first malformed string-map / positive-integer value (TS
/// factory wording). Unknown kinds fail with [`ComputerProviderError::UnknownKind`].
pub fn resolve_options(
    kind: &str,
    source: &HashMap<String, String>,
) -> Result<SandboxProviderOptions, ComputerProviderError> {
    let definition =
        descriptor(kind).ok_or_else(|| ComputerProviderError::UnknownKind(kind.to_string()))?;
    let mut options = SandboxProviderOptions::default();
    for binding in &definition.env {
        let parsed = parse_binding(binding, source)?;
        let assigned = assign(&mut options, binding.option, parsed);
        debug_assert!(assigned, "unassigned option {}", binding.option);
    }
    let missing: Vec<String> = definition
        .env
        .iter()
        .filter(|binding| binding.required && !option_is_set(&options, binding.option))
        .map(|binding| binding.name.to_string())
        .collect();
    if !missing.is_empty() {
        return Err(ComputerProviderError::MissingRequiredEnv {
            kind: kind.to_string(),
            names: missing,
        });
    }
    Ok(options)
}

/// TS descriptor `unavailable(source)`: only docker defines one —
/// production without a supervisor token cannot run Docker computers.
pub fn is_unavailable(kind: &str, source: &HashMap<String, String>) -> bool {
    kind == "docker"
        && source.get("NODE_ENV").map(String::as_str) == Some("production")
        && optional_trimmed(source.get("SANDBOX_SUPERVISOR_TOKEN")).is_none()
}

/// TS settings `validate(values)` beyond per-field checks. Only Wuying
/// defines one (region shape); `verifyConnection` needs the live API and
/// is not ported here.
pub fn validate_settings(
    kind: &str,
    values: &HashMap<String, String>,
) -> Result<(), ComputerProviderError> {
    if kind == "wuying"
        && let Some(region) = values.get("regionId")
        && !region.is_empty()
        && !is_valid_wuying_region(region)
    {
        return Err(ComputerProviderError::InvalidSettings(
            "Invalid region".to_string(),
        ));
    }
    Ok(())
}

/// TS `/^[a-z]+(-[a-z0-9]+)+$/` without a regex dependency.
fn is_valid_wuying_region(region: &str) -> bool {
    let mut parts = region.split('-');
    let first = parts.next().unwrap_or("");
    if first.is_empty() || !first.chars().all(|c| c.is_ascii_lowercase()) {
        return false;
    }
    let rest: Vec<&str> = parts.collect();
    !rest.is_empty()
        && rest.iter().all(|part| {
            !part.is_empty()
                && part
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() && !c.is_ascii_uppercase())
        })
}

/// TS `NoneSandboxProvider` (none-sandbox.ts): boots without a computer
/// host; every operation fails closed with [`NO_SANDBOX_MESSAGE`].
#[derive(Clone, Debug)]
pub struct NoneSandboxProvider {
    message: String,
}

impl Default for NoneSandboxProvider {
    fn default() -> Self {
        Self::new()
    }
}

impl NoneSandboxProvider {
    pub fn new() -> Self {
        Self {
            message: NO_SANDBOX_MESSAGE.to_string(),
        }
    }

    /// The none provider with `message` as its failure text (the
    /// sandbox factory's unavailable sentence).
    pub fn with_message(message: String) -> Self {
        Self { message }
    }

    fn fail<T>(&self) -> Result<T, SandboxError> {
        Err(SandboxError::Other(self.message.clone()))
    }
}

#[allow(async_fn_in_trait)]
impl SandboxProvider for NoneSandboxProvider {
    fn describe(&self) -> AdapterDescriptor<crate::computers::SandboxCapabilities> {
        AdapterDescriptor {
            id: "none".to_string(),
            contract_version: "1".to_string(),
            adapter_version: "0.1.0".to_string(),
            capabilities: crate::computers::SandboxCapabilities {
                graphical: false,
                pty: false,
                snapshots: false,
                takeover: false,
                persistent_home: false,
                multi_screen: Some(false),
            },
        }
    }

    async fn provision_kind(
        &self,
        _home_key: Option<&str>,
    ) -> Option<Result<crate::computers::SandboxKind, SandboxError>> {
        Some(Ok("none".to_string()))
    }

    async fn provision(
        &self,
        _request: ProvisionRequest,
        _context: &AdapterContext,
    ) -> Result<ComputerRef, SandboxError> {
        self.fail()
    }

    async fn prepare(
        &self,
        _computer: &ComputerRef,
        _context: &AdapterContext,
    ) -> Result<(), SandboxError> {
        self.fail()
    }

    async fn execute(
        &self,
        _computer: &ComputerRef,
        _request: CommandRequest,
        _context: &AdapterContext,
    ) -> Result<Vec<ProcessEvent>, SandboxError> {
        self.fail()
    }

    async fn connect_screen(
        &self,
        _computer: &ComputerRef,
        _request: ScreenRequest,
        _context: &AdapterContext,
    ) -> Result<ScreenSession, SandboxError> {
        self.fail()
    }

    async fn send_input(
        &self,
        _computer: &ComputerRef,
        _input: ComputerInput,
        _lease: &ControlLeaseRef,
        _context: &AdapterContext,
    ) -> Result<(), SandboxError> {
        self.fail()
    }

    async fn observe(
        &self,
        _computer: &ComputerRef,
        _context: &AdapterContext,
    ) -> Result<ComputerObservation, SandboxError> {
        self.fail()
    }

    async fn act(
        &self,
        _computer: &ComputerRef,
        _request: ComputerActionRequest,
        _context: &AdapterContext,
    ) -> Result<ComputerActionResult, SandboxError> {
        self.fail()
    }

    async fn list_files(
        &self,
        _computer: &ComputerRef,
        _path: &str,
        _context: &AdapterContext,
    ) -> Result<Vec<ComputerFileEntry>, SandboxError> {
        self.fail()
    }

    async fn read_file(
        &self,
        _computer: &ComputerRef,
        _path: &str,
        _context: &AdapterContext,
        _max_bytes: Option<u64>,
    ) -> Result<Vec<u8>, SandboxError> {
        self.fail()
    }

    async fn write_file(
        &self,
        _computer: &ComputerRef,
        _file: PortableFile,
        _context: &AdapterContext,
    ) -> Result<(), SandboxError> {
        self.fail()
    }

    async fn export_workspace(
        &self,
        _computer: &ComputerRef,
        _context: &AdapterContext,
        _limits: Option<WorkspaceExportLimits>,
    ) -> Result<Vec<PortableFile>, SandboxError> {
        self.fail()
    }

    async fn import_workspace(
        &self,
        _computer: &ComputerRef,
        _files: Vec<PortableFile>,
        _context: &AdapterContext,
    ) -> Result<(), SandboxError> {
        self.fail()
    }

    async fn snapshot(
        &self,
        _computer: &ComputerRef,
        _context: &AdapterContext,
    ) -> Result<SnapshotRef, SandboxError> {
        self.fail()
    }

    async fn stop(
        &self,
        _computer: &ComputerRef,
        _context: &AdapterContext,
        _discard_unsaved: bool,
    ) -> Result<(), SandboxError> {
        self.fail()
    }

    async fn destroy(
        &self,
        _computer: &ComputerRef,
        _context: &AdapterContext,
        _discard_unsaved: bool,
    ) -> Result<(), SandboxError> {
        self.fail()
    }

    async fn connect_terminal(
        &self,
        _computer: &ComputerRef,
        _request: TerminalRequest,
        _context: &AdapterContext,
    ) -> Option<Result<TerminalSession, SandboxError>> {
        Some(self.fail())
    }
}

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};

fn percent_encode_component(segment: &str) -> String {
    let mut out = String::new();
    for &b in segment.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// HTTP supervisor client for TS `DockerSandboxProvider` (docker-sandbox.ts).
/// Holds the supervisor base URL (default
/// [`DOCKER_DEFAULT_SUPERVISOR_URL`]) and bearer token, and performs the real
/// requests against the supervisor routes: provision, exec (NDJSON),
/// screen-mode/screen, terminal, input, observe, actions, files, browser,
/// stop and destroy, with the TS error texts (bounded `safeBody` detail).
///
/// Deviations, kept bounded: per-request timeouts replace the single abort
/// signals; `prepare` probes `GET /computers/{id}` instead of the TS
/// writable-home exec check; workspace export walks the files endpoints
/// (depth-capped) instead of TS `walkWorkspace`, and the portable-file skip
/// rules are not applied on import; the screens-full limit number is dropped
/// (the Rust error type has no field for it).
#[derive(Clone, Debug)]
pub struct DockerSupervisorHttp {
    pub supervisor_url: String,
    pub supervisor_token: Option<String>,
    client: reqwest::Client,
}

const JSON_CAP: usize = 8 * 1024 * 1024;
const OBSERVE_CAP: usize = 32 * 1024 * 1024;
const EXEC_CAP: usize = 64 * 1024 * 1024;
const SCREEN_RELEASE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(8);

struct HttpReply {
    status: u16,
    content_type: String,
    body: Vec<u8>,
}

fn safe_body_detail(body: &[u8]) -> String {
    let text = String::from_utf8_lossy(body);
    let detail = match serde_json::from_str::<serde_json::Value>(&text) {
        Ok(v) => v
            .get("error")
            .and_then(|e| e.as_str())
            .map(str::to_string)
            .unwrap_or_else(|| text.to_string()),
        Err(_) => text.to_string(),
    };
    detail.chars().take(200).collect()
}

fn screens_full(detail: &str) -> Option<SandboxError> {
    let lower = detail.to_lowercase();
    if lower.contains("cannot allocate another screen") {
        Some(SandboxError::ScreenUnavailable)
    } else {
        None
    }
}

fn sandbox_command_argv(request: &CommandRequest) -> Vec<String> {
    if request.unset_env.is_empty() {
        return request.argv.clone();
    }
    let mut argv = vec!["env".to_string()];
    for name in &request.unset_env {
        argv.push("-u".to_string());
        argv.push(name.clone());
    }
    argv.push("--".to_string());
    argv.extend(request.argv.iter().cloned());
    argv
}

fn workspace_cwd(root: &str, cwd: Option<&str>) -> Result<String, SandboxError> {
    let Some(cwd) = cwd else {
        return Ok(root.to_string());
    };
    if cwd.is_empty() || cwd == "." || cwd == "/" {
        return Ok(root.to_string());
    }
    for prefix in [root, "/home/rakazo"] {
        if cwd == prefix {
            return Ok(root.to_string());
        }
        if let Some(tail) = cwd.strip_prefix(&format!("{prefix}/")) {
            let normalized = crate::fake_sandbox::normalize_workspace_path(tail)?;
            return Ok(if normalized.is_empty() {
                root.to_string()
            } else {
                format!("{root}/{normalized}")
            });
        }
    }
    let normalized = crate::fake_sandbox::normalize_workspace_path(cwd)?;
    Ok(if normalized.is_empty() {
        root.to_string()
    } else {
        format!("{root}/{normalized}")
    })
}

fn bounded_timeout_ms(request: Option<u64>) -> u64 {
    // TS boundedSandboxCommandTimeoutMs: default 120s, clamped to the
    // supervisor's bounded range in the core helper.
    request.unwrap_or(120_000).clamp(1_000, 3_600_000)
}

fn parse_observation_json(value: &serde_json::Value) -> Result<ComputerObservation, SandboxError> {
    let image_b64 = value
        .get("image")
        .and_then(|v| v.as_str())
        .ok_or_else(|| SandboxError::Other("sandbox observation missing image".to_string()))?;
    let image = BASE64
        .decode(image_b64.as_bytes())
        .map_err(|e| SandboxError::Other(format!("sandbox observation image invalid: {e}")))?;
    let mime_type = match value.get("mimeType").and_then(|v| v.as_str()) {
        Some("image/jpeg") => crate::computers::ObservationMime::Jpeg,
        _ => crate::computers::ObservationMime::Png,
    };
    let width = value.get("width").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
    let height = value.get("height").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
    let cursor = value
        .get("cursor")
        .map(|c| crate::computers::CursorPosition {
            x: c.get("x").and_then(|v| v.as_f64()).unwrap_or(0.0),
            y: c.get("y").and_then(|v| v.as_f64()).unwrap_or(0.0),
        });
    let active_window = value
        .get("activeWindow")
        .map(|w| crate::computers::ActiveWindow {
            id: w
                .get("id")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string(),
            title: w.get("title").and_then(|v| v.as_str()).map(str::to_string),
        });
    let frame_id = {
        use sha2::Digest as _;
        let mut hasher = sha2::Sha256::new();
        hasher.update(&image);
        format!("{:x}", hasher.finalize())
    };
    Ok(ComputerObservation {
        frame_id,
        captured_at: chrono::Utc::now().to_rfc3339(),
        mime_type,
        image,
        width,
        height,
        cursor,
        active_window,
    })
}

impl DockerSupervisorHttp {
    pub fn new(supervisor_url: Option<String>, supervisor_token: Option<String>) -> Self {
        let url = optional_trimmed(supervisor_url.as_ref())
            .unwrap_or_else(|| DOCKER_DEFAULT_SUPERVISOR_URL.to_string());
        Self {
            supervisor_url: url.trim_end_matches('/').to_string(),
            supervisor_token,
            client: reqwest::Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .unwrap_or_default(),
        }
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.supervisor_url)
    }

    fn headers(&self, context: &AdapterContext, bot_id: &str) -> Vec<(String, String)> {
        let mut headers: Vec<(String, String)> = Vec::new();
        if let Some(token) = &self.supervisor_token
            && !token.is_empty()
        {
            headers.push(("authorization".to_string(), format!("Bearer {token}")));
        }
        headers.push(("x-rakazo-space-id".to_string(), context.space_id.clone()));
        headers.push(("x-rakazo-bot-id".to_string(), bot_id.to_string()));
        if let Some(screen_id) = &context.bot_id {
            headers.push(("x-rakazo-screen-id".to_string(), screen_id.clone()));
        }
        if let Some(lease) = &context.screen_lease_id {
            headers.push(("x-rakazo-screen-lease-id".to_string(), lease.clone()));
        }
        if context.cancel_run_work {
            headers.push(("x-rakazo-cancel-run-work".to_string(), "1".to_string()));
        }
        headers
    }

    #[allow(clippy::too_many_arguments)]
    async fn send(
        &self,
        method: reqwest::Method,
        path: &str,
        context: &AdapterContext,
        bot_id: &str,
        body: Option<serde_json::Value>,
        timeout: std::time::Duration,
        cap: usize,
        extra_headers: &[(String, String)],
    ) -> Result<HttpReply, SandboxError> {
        let mut request = self.client.request(method, self.url(path)).timeout(timeout);
        for (name, value) in self.headers(context, bot_id) {
            request = request.header(name, value);
        }
        for (name, value) in extra_headers {
            request = request.header(name, value);
        }
        if let Some(body) = body {
            request = request.json(&body);
        }
        let response = request
            .send()
            .await
            .map_err(|e| SandboxError::Other(format!("sandbox supervisor request failed: {e}")))?;
        let status = response.status().as_u16();
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_string();
        let mut stream = response.bytes_stream();
        let mut bytes: Vec<u8> = Vec::new();
        while let Some(chunk) = futures_util::StreamExt::next(&mut stream).await {
            let chunk = chunk
                .map_err(|e| SandboxError::Other(format!("sandbox supervisor read failed: {e}")))?;
            if bytes.len() + chunk.len() > cap {
                return Err(SandboxError::Other(
                    "sandbox supervisor response too large".to_string(),
                ));
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok(HttpReply {
            status,
            content_type,
            body: bytes,
        })
    }

    fn json_value(&self, reply: &HttpReply) -> Result<serde_json::Value, SandboxError> {
        serde_json::from_slice(&reply.body)
            .map_err(|e| SandboxError::Other(format!("sandbox supervisor response invalid: {e}")))
    }

    /// TS `containerRunning`: only a successful inspection counts.
    async fn container_running(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
    ) -> Option<bool> {
        let reply = self
            .send(
                reqwest::Method::GET,
                &format!("/computers/{}", computer.id),
                context,
                &computer.bot_id,
                None,
                std::time::Duration::from_secs(15),
                JSON_CAP,
                &[],
            )
            .await
            .ok()?;
        if reply.status != 200 {
            return None;
        }
        let value = self.json_value(&reply).ok()?;
        Some(
            value
                .get("running")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
        )
    }

    fn gone(computer: &ComputerRef) -> SandboxError {
        SandboxError::Other(format!("computer {} is gone", computer.id))
    }
}

#[allow(async_fn_in_trait)]
impl SandboxProvider for DockerSupervisorHttp {
    fn describe(&self) -> AdapterDescriptor<crate::computers::SandboxCapabilities> {
        // TS DockerSandboxProvider.describe() capability row.
        AdapterDescriptor {
            id: "docker".to_string(),
            contract_version: "1".to_string(),
            adapter_version: "0.1.0".to_string(),
            capabilities: crate::computers::SandboxCapabilities {
                graphical: true,
                pty: true,
                snapshots: true,
                takeover: true,
                persistent_home: true,
                multi_screen: Some(true),
            },
        }
    }

    async fn provision(
        &self,
        request: ProvisionRequest,
        context: &AdapterContext,
    ) -> Result<ComputerRef, SandboxError> {
        let reply = self
            .send(
                reqwest::Method::POST,
                "/computers",
                context,
                &request.bot_id,
                Some(serde_json::json!({
                    "botId": request.bot_id,
                    "homePath": request.home_path,
                    "spaceId": context.space_id,
                    "timezone": request.timezone,
                    "language": request.language,
                })),
                std::time::Duration::from_secs(60),
                JSON_CAP,
                &[],
            )
            .await?;
        if reply.status != 200 {
            let detail = safe_body_detail(&reply.body);
            if reply.status == 429
                && let Some(start) = detail
                    .to_lowercase()
                    .find("computer limit reached for space")
            {
                let text = &detail[start..];
                let end = text.find(')').map(|i| i + 1).unwrap_or(text.len());
                return Err(SandboxError::ProvisionLimitReached(text[..end].to_string()));
            }
            let message = format!("sandbox provision failed: {} {}", reply.status, detail);
            return Err(SandboxError::Other(message.trim().to_string()));
        }
        let body = self.json_value(&reply)?;
        let id = body
            .get("id")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string();
        Ok(ComputerRef {
            id: id.clone(),
            bot_id: request.bot_id.clone(),
            kind: "docker".to_string(),
            provider_ref: id,
            fresh: Some(body.get("resumed").and_then(|v| v.as_bool()) != Some(true)),
            started: body.get("started").and_then(|v| v.as_bool()),
            size: None,
            start_size: None,
            trial: request.trial,
            own_connection: None,
        })
    }

    async fn prepare(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
    ) -> Result<(), SandboxError> {
        match self.container_running(computer, context).await {
            Some(_) => Ok(()),
            None => Err(Self::gone(computer)),
        }
    }

    async fn is_running(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
    ) -> Option<Result<bool, SandboxError>> {
        self.container_running(computer, context).await.map(Ok)
    }

    async fn execute(
        &self,
        computer: &ComputerRef,
        request: CommandRequest,
        context: &AdapterContext,
    ) -> Result<Vec<ProcessEvent>, SandboxError> {
        let timeout_ms = bounded_timeout_ms(request.timeout_ms);
        let cwd = workspace_cwd("/home/rakazo", request.cwd.as_deref())?;
        let mut body = serde_json::json!({
            "argv": sandbox_command_argv(&request),
            "cwd": cwd,
            "timeoutMs": timeout_ms,
        });
        if !request.env.is_empty() {
            body["env"] = serde_json::json!(request.env);
        }
        let reply = self
            .send(
                reqwest::Method::POST,
                &format!("/computers/{}/exec", computer.id),
                context,
                &computer.bot_id,
                Some(body),
                std::time::Duration::from_millis(timeout_ms + 15_000),
                EXEC_CAP,
                &[],
            )
            .await?;
        if reply.status != 200 {
            if self.container_running(computer, context).await == Some(false) {
                return Err(Self::gone(computer));
            }
            return Ok(vec![
                crate::computers::ProcessEvent::Stderr {
                    data: format!("exec failed: {}", reply.status),
                },
                crate::computers::ProcessEvent::Exit { code: 1 },
            ]);
        }
        if reply.content_type.contains("ndjson") {
            let mut events = Vec::new();
            for line in String::from_utf8_lossy(&reply.body).lines() {
                let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
                    continue;
                };
                match value.get("type").and_then(|v| v.as_str()) {
                    Some("stdout") => events.push(crate::computers::ProcessEvent::Stdout {
                        data: value
                            .get("data")
                            .and_then(|v| v.as_str())
                            .unwrap_or_default()
                            .to_string(),
                    }),
                    Some("stderr") => events.push(crate::computers::ProcessEvent::Stderr {
                        data: value
                            .get("data")
                            .and_then(|v| v.as_str())
                            .unwrap_or_default()
                            .to_string(),
                    }),
                    Some("exit") => events.push(crate::computers::ProcessEvent::Exit {
                        code: value.get("code").and_then(|v| v.as_i64()).unwrap_or(1) as i32,
                    }),
                    _ => {}
                }
            }
            return Ok(events);
        }
        let body = self.json_value(&reply)?;
        let stderr = body
            .get("stderr")
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        let code = body.get("code").and_then(|v| v.as_i64()).unwrap_or(1) as i32;
        if code != 0 && stderr.to_lowercase().contains("no such container") {
            return Err(Self::gone(computer));
        }
        let mut events = Vec::new();
        if let Some(stdout) = body.get("stdout").and_then(|v| v.as_str())
            && !stdout.is_empty()
        {
            events.push(crate::computers::ProcessEvent::Stdout {
                data: stdout.to_string(),
            });
        }
        if !stderr.is_empty() {
            events.push(crate::computers::ProcessEvent::Stderr {
                data: stderr.to_string(),
            });
        }
        events.push(crate::computers::ProcessEvent::Exit { code });
        Ok(events)
    }

    async fn connect_screen(
        &self,
        computer: &ComputerRef,
        request: ScreenRequest,
        context: &AdapterContext,
    ) -> Result<ScreenSession, SandboxError> {
        if request.interactive && request.control_token.is_none() {
            return Err(SandboxError::Other(
                "interactive screen requires a control token".to_string(),
            ));
        }
        let reply = self
            .send(
                reqwest::Method::POST,
                &format!("/computers/{}/screen-mode", computer.id),
                context,
                &computer.bot_id,
                Some(serde_json::json!({
                    "interactive": request.interactive,
                    "controlToken": request.control_token,
                    "revokeControl": false,
                })),
                std::time::Duration::from_secs(30),
                JSON_CAP,
                &[],
            )
            .await?;
        if reply.status != 200 {
            let detail = safe_body_detail(&reply.body);
            if let Some(err) = screens_full(&detail) {
                return Err(err);
            }
            if self.container_running(computer, context).await == Some(false) {
                return Err(Self::gone(computer));
            }
            if request.interactive {
                let message = format!("sandbox screen mode failed: {} {}", reply.status, detail);
                return Err(SandboxError::Other(message.trim().to_string()));
            }
            let mut session = ScreenSession::new(None, "text/html");
            session.url = None;
            return Ok(session);
        }
        let body = self.json_value(&reply)?;
        let screen_url = body
            .get("screenUrl")
            .and_then(|v| v.as_str())
            .map(str::to_string);
        if request.interactive && screen_url.is_none() {
            return Err(SandboxError::Other(
                "control screen failed to start".to_string(),
            ));
        }
        let url =
            screen_url.or_else(|| Some(self.url(&format!("/computers/{}/screen", computer.id))));
        Ok(ScreenSession::new(url, "text/html"))
    }

    async fn set_screen_control(
        &self,
        computer: &ComputerRef,
        interactive: bool,
        context: &AdapterContext,
        control_token: Option<&str>,
    ) -> Result<(), SandboxError> {
        let reply = self
            .send(
                reqwest::Method::POST,
                &format!("/computers/{}/screen-mode", computer.id),
                context,
                &computer.bot_id,
                Some(serde_json::json!({
                    "interactive": interactive,
                    "controlToken": control_token,
                })),
                std::time::Duration::from_secs(30),
                JSON_CAP,
                &[],
            )
            .await?;
        if reply.status == 200 {
            return Ok(());
        }
        let detail = safe_body_detail(&reply.body);
        if detail.to_lowercase().contains("no such container") {
            return Err(Self::gone(computer));
        }
        if let Some(err) = screens_full(&detail) {
            return Err(err);
        }
        if self.container_running(computer, context).await == Some(false) {
            if !interactive {
                return Ok(());
            }
            return Err(Self::gone(computer));
        }
        let message = format!("sandbox screen mode failed: {} {detail}", reply.status);
        Err(SandboxError::Other(message.trim().to_string()))
    }

    async fn connect_terminal(
        &self,
        computer: &ComputerRef,
        request: TerminalRequest,
        context: &AdapterContext,
    ) -> Option<Result<TerminalSession, SandboxError>> {
        let reply = match self
            .send(
                reqwest::Method::POST,
                &format!("/computers/{}/terminal", computer.id),
                context,
                &computer.bot_id,
                Some(serde_json::json!({
                    "controlToken": request.control_token,
                    "cwd": request.cwd.unwrap_or_default(),
                })),
                std::time::Duration::from_secs(30),
                JSON_CAP,
                &[],
            )
            .await
        {
            Ok(reply) => reply,
            Err(error) => return Some(Err(error)),
        };
        if reply.status != 200 {
            let detail = safe_body_detail(&reply.body);
            let message = format!("sandbox terminal failed: {} {detail}", reply.status);
            return Some(Err(SandboxError::Other(message.trim().to_string())));
        }
        let body = match self.json_value(&reply) {
            Ok(body) => body,
            Err(error) => return Some(Err(error)),
        };
        Some(Ok(TerminalSession {
            headers: Default::default(),
            tunnel: None,
            url: body
                .get("terminalUrl")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string(),
        }))
    }

    async fn send_input(
        &self,
        computer: &ComputerRef,
        input: ComputerInput,
        lease: &ControlLeaseRef,
        context: &AdapterContext,
    ) -> Result<(), SandboxError> {
        let reply = self
            .send(
                reqwest::Method::POST,
                &format!("/computers/{}/input", computer.id),
                context,
                &computer.bot_id,
                Some(serde_json::json!({
                    "input": serde_json::to_value(&input).unwrap_or(serde_json::Value::Null),
                    "leaseId": lease.lease_id,
                })),
                std::time::Duration::from_secs(30),
                JSON_CAP,
                &[],
            )
            .await?;
        if reply.status == 200 {
            return Ok(());
        }
        let detail = safe_body_detail(&reply.body);
        if let Some(err) = screens_full(&detail) {
            return Err(err);
        }
        let message = format!("sandbox input failed: {} {detail}", reply.status);
        Err(SandboxError::Other(message.trim().to_string()))
    }

    async fn observe(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
    ) -> Result<ComputerObservation, SandboxError> {
        let reply = self
            .send(
                reqwest::Method::POST,
                &format!("/computers/{}/observe", computer.id),
                context,
                &computer.bot_id,
                None,
                std::time::Duration::from_secs(30),
                OBSERVE_CAP,
                &[],
            )
            .await?;
        if reply.status != 200 {
            let detail = safe_body_detail(&reply.body);
            if let Some(err) = screens_full(&detail) {
                return Err(err);
            }
            let message = format!("sandbox observation failed: {} {detail}", reply.status);
            return Err(SandboxError::Other(message.trim().to_string()));
        }
        let body = self.json_value(&reply)?;
        parse_observation_json(&body)
    }

    async fn act(
        &self,
        computer: &ComputerRef,
        request: crate::computers::ComputerActionRequest,
        context: &AdapterContext,
    ) -> Result<crate::computers::ComputerActionResult, SandboxError> {
        if request.actions.len() > 24 {
            return Err(SandboxError::Other(
                "computer action batch exceeds 24 actions".to_string(),
            ));
        }
        let reply = self
            .send(
                reqwest::Method::POST,
                &format!("/computers/{}/actions", computer.id),
                context,
                &computer.bot_id,
                Some(serde_json::json!({
                    "actions": serde_json::to_value(&request.actions).unwrap_or(serde_json::Value::Array(vec![])),
                    "observe": request.observe,
                    "settleMs": request.settle_ms.unwrap_or(0).min(5_000),
                })),
                std::time::Duration::from_secs(60),
                OBSERVE_CAP,
                &[],
            )
            .await?;
        if reply.status != 200 {
            let detail = safe_body_detail(&reply.body);
            if let Some(err) = screens_full(&detail) {
                return Err(err);
            }
            let message = format!("sandbox action failed: {} {detail}", reply.status);
            return Err(SandboxError::Other(message.trim().to_string()));
        }
        let body = self.json_value(&reply)?;
        let completed = body.get("completed").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
        let observation = match body.get("observation") {
            Some(obs) => Some(parse_observation_json(obs)?),
            None => None,
        };
        Ok(crate::computers::ComputerActionResult {
            completed,
            observation,
        })
    }

    async fn list_files(
        &self,
        computer: &ComputerRef,
        path: &str,
        context: &AdapterContext,
    ) -> Result<Vec<ComputerFileEntry>, SandboxError> {
        let normalized = crate::fake_sandbox::normalize_workspace_path(path)?;
        let encoded = percent_encode_component(&normalized);
        let reply = self
            .send(
                reqwest::Method::GET,
                &format!("/computers/{}/files?path={encoded}&mode=list", computer.id),
                context,
                &computer.bot_id,
                None,
                std::time::Duration::from_secs(30),
                JSON_CAP,
                &[],
            )
            .await?;
        if reply.status != 200 {
            if reply.status == 404 {
                return Err(SandboxError::FileNotFound);
            }
            return Err(SandboxError::Other(format!(
                "sandbox file listing failed: {}",
                reply.status
            )));
        }
        let body = self.json_value(&reply)?;
        let Some(arr) = body.as_array() else {
            return Err(SandboxError::Other(
                "sandbox file listing invalid".to_string(),
            ));
        };
        Ok(arr
            .iter()
            .map(|e| ComputerFileEntry {
                path: e
                    .get("path")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_string(),
                kind: e
                    .get("kind")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_string(),
                size: e.get("size").and_then(|v| v.as_u64()).unwrap_or(0),
                executable: e
                    .get("executable")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false),
            })
            .collect())
    }

    async fn read_file(
        &self,
        computer: &ComputerRef,
        path: &str,
        context: &AdapterContext,
        max_bytes: Option<u64>,
    ) -> Result<Vec<u8>, SandboxError> {
        let normalized = crate::fake_sandbox::normalize_workspace_path(path)?;
        let encoded = percent_encode_component(&normalized);
        let mut path_q = format!("/computers/{}/files?path={encoded}&mode=read", computer.id);
        if let Some(limit) = max_bytes {
            path_q.push_str(&format!("&maxBytes={limit}"));
        }
        let cap = match max_bytes {
            Some(limit) => ((limit / 3) * 4 + 1024) as usize,
            None => EXEC_CAP,
        };
        let reply = self
            .send(
                reqwest::Method::GET,
                &path_q,
                context,
                &computer.bot_id,
                None,
                std::time::Duration::from_secs(60),
                cap,
                &[],
            )
            .await?;
        if reply.status != 200 {
            if reply.status == 413
                && let Some(limit) = max_bytes
            {
                return Err(SandboxError::FileTooLarge { max_bytes: limit });
            }
            if reply.status == 404 {
                return Err(SandboxError::FileNotFound);
            }
            let detail = safe_body_detail(&reply.body);
            let message = format!("sandbox file read failed: {} {detail}", reply.status);
            return Err(SandboxError::Other(message.trim().to_string()));
        }
        let body = self.json_value(&reply)?;
        let content = body
            .get("content")
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        BASE64
            .decode(content.as_bytes())
            .map_err(|e| SandboxError::Other(format!("sandbox file content invalid: {e}")))
    }

    async fn write_file(
        &self,
        computer: &ComputerRef,
        file: PortableFile,
        context: &AdapterContext,
    ) -> Result<(), SandboxError> {
        let normalized = crate::fake_sandbox::normalize_workspace_path(&file.path)?;
        let reply = self
            .send(
                reqwest::Method::POST,
                &format!("/computers/{}/files", computer.id),
                context,
                &computer.bot_id,
                Some(serde_json::json!({
                    "path": normalized,
                    "content": BASE64.encode(&file.content),
                    "executable": file.executable,
                })),
                std::time::Duration::from_secs(60),
                JSON_CAP,
                &[],
            )
            .await?;
        if reply.status != 200 {
            return Err(SandboxError::Other(format!(
                "sandbox file write failed: {}",
                reply.status
            )));
        }
        Ok(())
    }

    async fn export_workspace(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
        limits: Option<WorkspaceExportLimits>,
    ) -> Result<Vec<PortableFile>, SandboxError> {
        let max_bytes = limits.as_ref().map(|l| l.max_bytes).unwrap_or(u64::MAX);
        let max_files = limits.as_ref().map(|l| l.max_files).unwrap_or(u64::MAX);
        let mut out: Vec<PortableFile> = Vec::new();
        let mut total: u64 = 0;
        let mut queue: Vec<String> = vec![String::new()];
        let mut depth: usize = 0;
        while !queue.is_empty() && depth < 32 {
            depth += 1;
            let mut next_queue: Vec<String> = Vec::new();
            for dir in queue {
                let entries = self.list_files(computer, &dir, context).await?;
                for entry in entries {
                    if entry.kind == "dir" {
                        next_queue.push(entry.path.clone());
                        continue;
                    }
                    if out.len() as u64 >= max_files {
                        return Err(SandboxError::FileTooLarge { max_bytes });
                    }
                    let content = self
                        .read_file(computer, &entry.path, context, Some(max_bytes))
                        .await?;
                    total += content.len() as u64;
                    if total > max_bytes {
                        return Err(SandboxError::FileTooLarge { max_bytes });
                    }
                    out.push(PortableFile {
                        path: entry.path.clone(),
                        content,
                        executable: entry.executable,
                    });
                }
            }
            queue = next_queue;
        }
        out.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(out)
    }

    async fn import_workspace(
        &self,
        computer: &ComputerRef,
        files: Vec<PortableFile>,
        context: &AdapterContext,
    ) -> Result<(), SandboxError> {
        for file in files {
            self.write_file(computer, file, context).await?;
        }
        Ok(())
    }

    async fn snapshot(
        &self,
        computer: &ComputerRef,
        _context: &AdapterContext,
    ) -> Result<SnapshotRef, SandboxError> {
        // TS returns metadata only; there is no supervisor snapshot route.
        // This is not a recoverable disk image.
        Ok(SnapshotRef {
            id: format!("docker-snap-{}", computer.id),
            created_at: chrono::Utc::now().to_rfc3339(),
        })
    }

    async fn release_screen(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
    ) -> Result<(), SandboxError> {
        if context.bot_id.is_none() {
            return Ok(());
        }
        let mut extra: Vec<(String, String)> = Vec::new();
        if context.keep_screen_warm && !context.cancel_run_work {
            extra.push(("x-rakazo-preserve-screen".to_string(), "1".to_string()));
        }
        let reply = self
            .send(
                reqwest::Method::DELETE,
                &format!("/computers/{}/screen", computer.id),
                context,
                &computer.bot_id,
                None,
                SCREEN_RELEASE_TIMEOUT,
                JSON_CAP,
                &extra,
            )
            .await?;
        if reply.status == 200 {
            return Ok(());
        }
        let body = safe_body_detail(&reply.body);
        if reply.status == 404 && body.contains("computer not found") {
            return Ok(());
        }
        let message = format!("sandbox screen release failed: {} {body}", reply.status);
        Err(SandboxError::Other(message.trim().to_string()))
    }

    async fn page_browser(
        &self,
        computer: &ComputerRef,
        request: crate::computers::PageBrowserCommand,
        context: &AdapterContext,
    ) -> Option<Result<crate::computers::PageBrowserResult, SandboxError>> {
        let payload = if request.payload.is_null() {
            serde_json::json!({ "command": request.action })
        } else {
            let mut value = request.payload.clone();
            if let Some(obj) = value.as_object_mut() {
                obj.insert(
                    "command".to_string(),
                    serde_json::Value::String(request.action.clone()),
                );
            } else {
                value = serde_json::json!({ "command": request.action, "payload": value });
            }
            value
        };
        let reply = match self
            .send(
                reqwest::Method::POST,
                &format!("/computers/{}/browser", computer.id),
                context,
                &computer.bot_id,
                Some(payload),
                std::time::Duration::from_secs(60),
                512 * 1024,
                &[],
            )
            .await
        {
            Ok(reply) => reply,
            Err(error) => return Some(Err(error)),
        };
        if reply.status != 200 {
            return Some(Err(SandboxError::Other(format!(
                "page browser failed: {}",
                reply.status
            ))));
        }
        match self.json_value(&reply) {
            Ok(payload) => Some(Ok(crate::computers::PageBrowserResult { payload })),
            Err(error) => Some(Err(error)),
        }
    }

    async fn stop(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
        discard_unsaved: bool,
    ) -> Result<(), SandboxError> {
        let extra: Vec<(String, String)> = if discard_unsaved {
            vec![("x-rakazo-discard-unsaved".to_string(), "1".to_string())]
        } else {
            Vec::new()
        };
        let reply = self
            .send(
                reqwest::Method::POST,
                &format!("/computers/{}/stop", computer.id),
                context,
                &computer.bot_id,
                None,
                std::time::Duration::from_secs(60),
                JSON_CAP,
                &extra,
            )
            .await?;
        if reply.status == 200 || reply.status == 404 {
            return Ok(());
        }
        let detail = safe_body_detail(&reply.body);
        let message = format!("sandbox stop failed: {} {detail}", reply.status);
        Err(SandboxError::Other(message.trim().to_string()))
    }

    async fn destroy(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
        _discard_unsaved: bool,
    ) -> Result<(), SandboxError> {
        let reply = self
            .send(
                reqwest::Method::DELETE,
                &format!("/computers/{}", computer.id),
                context,
                &computer.bot_id,
                None,
                std::time::Duration::from_secs(60),
                JSON_CAP,
                &[],
            )
            .await?;
        if reply.status == 200 {
            return Ok(());
        }
        let body = safe_body_detail(&reply.body);
        if reply.status == 404 && body.contains("computer not found") {
            return Ok(());
        }
        let message = format!("sandbox destroy failed: {} {body}", reply.status);
        Err(SandboxError::Other(message.trim().to_string()))
    }
}

/// A provider built by [`create`]. An enum (not `dyn SandboxProvider`)
/// because the trait's async methods are not dyn-compatible.
pub enum CreatedProvider {
    Fake(FakeSandboxProvider),
    None(NoneSandboxProvider),
    DockerSupervisor(DockerSupervisorHttp),
    Desktop(crate::sandbox::desktop::DesktopSandboxProvider),
    HostBridge(crate::sandbox::host_bridge::HostBridgeSandbox),
}

impl std::fmt::Debug for CreatedProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "CreatedProvider({})", self.kind())
    }
}

impl CreatedProvider {
    pub fn kind(&self) -> &'static str {
        match self {
            CreatedProvider::Fake(_) => "fake",
            CreatedProvider::None(_) => "none",
            CreatedProvider::DockerSupervisor(_) => "docker",
            CreatedProvider::Desktop(_) => "desktop",
            CreatedProvider::HostBridge(_) => "desktop",
        }
    }
}

#[allow(async_fn_in_trait)]
impl SandboxProvider for CreatedProvider {
    fn describe(&self) -> AdapterDescriptor<crate::computers::SandboxCapabilities> {
        match self {
            CreatedProvider::Fake(p) => p.describe(),
            CreatedProvider::None(p) => p.describe(),
            CreatedProvider::Desktop(p) => p.describe(),
            CreatedProvider::HostBridge(p) => p.describe(),
            CreatedProvider::DockerSupervisor(p) => p.describe(),
        }
    }

    async fn provision_kind(
        &self,
        home_key: Option<&str>,
    ) -> Option<Result<crate::computers::SandboxKind, SandboxError>> {
        match self {
            CreatedProvider::Fake(p) => p.provision_kind(home_key).await,
            CreatedProvider::None(p) => p.provision_kind(home_key).await,
            CreatedProvider::Desktop(p) => p.provision_kind(home_key).await,
            CreatedProvider::HostBridge(p) => p.provision_kind(home_key).await,
            CreatedProvider::DockerSupervisor(p) => p.provision_kind(home_key).await,
        }
    }

    async fn provision(
        &self,
        request: ProvisionRequest,
        context: &AdapterContext,
    ) -> Result<ComputerRef, SandboxError> {
        match self {
            CreatedProvider::Fake(p) => p.provision(request, context).await,
            CreatedProvider::None(p) => p.provision(request, context).await,
            CreatedProvider::Desktop(p) => p.provision(request, context).await,
            CreatedProvider::HostBridge(p) => p.provision(request, context).await,
            CreatedProvider::DockerSupervisor(p) => p.provision(request, context).await,
        }
    }

    async fn prepare(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
    ) -> Result<(), SandboxError> {
        match self {
            CreatedProvider::Fake(p) => p.prepare(computer, context).await,
            CreatedProvider::None(p) => p.prepare(computer, context).await,
            CreatedProvider::Desktop(p) => p.prepare(computer, context).await,
            CreatedProvider::HostBridge(p) => p.prepare(computer, context).await,
            CreatedProvider::DockerSupervisor(p) => p.prepare(computer, context).await,
        }
    }

    async fn execute(
        &self,
        computer: &ComputerRef,
        request: CommandRequest,
        context: &AdapterContext,
    ) -> Result<Vec<ProcessEvent>, SandboxError> {
        match self {
            CreatedProvider::Fake(p) => p.execute(computer, request, context).await,
            CreatedProvider::None(p) => p.execute(computer, request, context).await,
            CreatedProvider::Desktop(p) => p.execute(computer, request, context).await,
            CreatedProvider::HostBridge(p) => p.execute(computer, request, context).await,
            CreatedProvider::DockerSupervisor(p) => p.execute(computer, request, context).await,
        }
    }

    async fn connect_screen(
        &self,
        computer: &ComputerRef,
        request: ScreenRequest,
        context: &AdapterContext,
    ) -> Result<ScreenSession, SandboxError> {
        match self {
            CreatedProvider::Fake(p) => p.connect_screen(computer, request, context).await,
            CreatedProvider::None(p) => p.connect_screen(computer, request, context).await,
            CreatedProvider::Desktop(p) => {
                p.connect_screen(computer, request, context).await
            }
            CreatedProvider::HostBridge(p) => {
                p.connect_screen(computer, request, context).await
            }
            CreatedProvider::DockerSupervisor(p) => {
                p.connect_screen(computer, request, context).await
            }
        }
    }

    async fn connect_terminal(
        &self,
        computer: &ComputerRef,
        request: TerminalRequest,
        context: &AdapterContext,
    ) -> Option<Result<TerminalSession, SandboxError>> {
        match self {
            CreatedProvider::Fake(p) => p.connect_terminal(computer, request, context).await,
            CreatedProvider::None(p) => p.connect_terminal(computer, request, context).await,
            CreatedProvider::Desktop(p) => {
                p.connect_terminal(computer, request, context).await
            }
            CreatedProvider::HostBridge(p) => {
                p.connect_terminal(computer, request, context).await
            }
            CreatedProvider::DockerSupervisor(p) => {
                p.connect_terminal(computer, request, context).await
            }
        }
    }

    async fn send_input(
        &self,
        computer: &ComputerRef,
        input: ComputerInput,
        lease: &ControlLeaseRef,
        context: &AdapterContext,
    ) -> Result<(), SandboxError> {
        match self {
            CreatedProvider::Fake(p) => p.send_input(computer, input, lease, context).await,
            CreatedProvider::None(p) => p.send_input(computer, input, lease, context).await,
            CreatedProvider::Desktop(p) => {
                p.send_input(computer, input, lease, context).await
            }
            CreatedProvider::HostBridge(p) => {
                p.send_input(computer, input, lease, context).await
            }
            CreatedProvider::DockerSupervisor(p) => {
                p.send_input(computer, input, lease, context).await
            }
        }
    }

    async fn observe(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
    ) -> Result<ComputerObservation, SandboxError> {
        match self {
            CreatedProvider::Fake(p) => p.observe(computer, context).await,
            CreatedProvider::None(p) => p.observe(computer, context).await,
            CreatedProvider::Desktop(p) => p.observe(computer, context).await,
            CreatedProvider::HostBridge(p) => p.observe(computer, context).await,
            CreatedProvider::DockerSupervisor(p) => p.observe(computer, context).await,
        }
    }

    async fn act(
        &self,
        computer: &ComputerRef,
        request: ComputerActionRequest,
        context: &AdapterContext,
    ) -> Result<ComputerActionResult, SandboxError> {
        match self {
            CreatedProvider::Fake(p) => p.act(computer, request, context).await,
            CreatedProvider::None(p) => p.act(computer, request, context).await,
            CreatedProvider::Desktop(p) => p.act(computer, request, context).await,
            CreatedProvider::HostBridge(p) => p.act(computer, request, context).await,
            CreatedProvider::DockerSupervisor(p) => p.act(computer, request, context).await,
        }
    }

    async fn list_files(
        &self,
        computer: &ComputerRef,
        path: &str,
        context: &AdapterContext,
    ) -> Result<Vec<ComputerFileEntry>, SandboxError> {
        match self {
            CreatedProvider::Fake(p) => p.list_files(computer, path, context).await,
            CreatedProvider::None(p) => p.list_files(computer, path, context).await,
            CreatedProvider::Desktop(p) => p.list_files(computer, path, context).await,
            CreatedProvider::HostBridge(p) => p.list_files(computer, path, context).await,
            CreatedProvider::DockerSupervisor(p) => p.list_files(computer, path, context).await,
        }
    }

    async fn read_file(
        &self,
        computer: &ComputerRef,
        path: &str,
        context: &AdapterContext,
        max_bytes: Option<u64>,
    ) -> Result<Vec<u8>, SandboxError> {
        match self {
            CreatedProvider::Fake(p) => p.read_file(computer, path, context, max_bytes).await,
            CreatedProvider::None(p) => p.read_file(computer, path, context, max_bytes).await,
            CreatedProvider::Desktop(p) => {
                p.read_file(computer, path, context, max_bytes).await
            }
            CreatedProvider::HostBridge(p) => {
                p.read_file(computer, path, context, max_bytes).await
            }
            CreatedProvider::DockerSupervisor(p) => {
                p.read_file(computer, path, context, max_bytes).await
            }
        }
    }

    async fn write_file(
        &self,
        computer: &ComputerRef,
        file: PortableFile,
        context: &AdapterContext,
    ) -> Result<(), SandboxError> {
        match self {
            CreatedProvider::Fake(p) => p.write_file(computer, file, context).await,
            CreatedProvider::None(p) => p.write_file(computer, file, context).await,
            CreatedProvider::Desktop(p) => p.write_file(computer, file, context).await,
            CreatedProvider::HostBridge(p) => p.write_file(computer, file, context).await,
            CreatedProvider::DockerSupervisor(p) => p.write_file(computer, file, context).await,
        }
    }

    async fn export_workspace(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
        limits: Option<WorkspaceExportLimits>,
    ) -> Result<Vec<PortableFile>, SandboxError> {
        match self {
            CreatedProvider::Fake(p) => p.export_workspace(computer, context, limits).await,
            CreatedProvider::None(p) => p.export_workspace(computer, context, limits).await,
            CreatedProvider::Desktop(p) => {
                p.export_workspace(computer, context, limits).await
            }
            CreatedProvider::HostBridge(p) => {
                p.export_workspace(computer, context, limits).await
            }
            CreatedProvider::DockerSupervisor(p) => {
                p.export_workspace(computer, context, limits).await
            }
        }
    }

    async fn import_workspace(
        &self,
        computer: &ComputerRef,
        files: Vec<PortableFile>,
        context: &AdapterContext,
    ) -> Result<(), SandboxError> {
        match self {
            CreatedProvider::Fake(p) => p.import_workspace(computer, files, context).await,
            CreatedProvider::None(p) => p.import_workspace(computer, files, context).await,
            CreatedProvider::Desktop(p) => {
                p.import_workspace(computer, files, context).await
            }
            CreatedProvider::HostBridge(p) => {
                p.import_workspace(computer, files, context).await
            }
            CreatedProvider::DockerSupervisor(p) => {
                p.import_workspace(computer, files, context).await
            }
        }
    }

    async fn snapshot(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
    ) -> Result<SnapshotRef, SandboxError> {
        match self {
            CreatedProvider::Fake(p) => p.snapshot(computer, context).await,
            CreatedProvider::None(p) => p.snapshot(computer, context).await,
            CreatedProvider::Desktop(p) => p.snapshot(computer, context).await,
            CreatedProvider::HostBridge(p) => p.snapshot(computer, context).await,
            CreatedProvider::DockerSupervisor(p) => p.snapshot(computer, context).await,
        }
    }

    async fn stop(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
        discard_unsaved: bool,
    ) -> Result<(), SandboxError> {
        match self {
            CreatedProvider::Fake(p) => p.stop(computer, context, discard_unsaved).await,
            CreatedProvider::None(p) => p.stop(computer, context, discard_unsaved).await,
            CreatedProvider::Desktop(p) => {
                p.stop(computer, context, discard_unsaved).await
            }
            CreatedProvider::HostBridge(p) => {
                p.stop(computer, context, discard_unsaved).await
            }
            CreatedProvider::DockerSupervisor(p) => {
                p.stop(computer, context, discard_unsaved).await
            }
        }
    }

    async fn destroy(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
        discard_unsaved: bool,
    ) -> Result<(), SandboxError> {
        match self {
            CreatedProvider::Fake(p) => p.destroy(computer, context, discard_unsaved).await,
            CreatedProvider::None(p) => p.destroy(computer, context, discard_unsaved).await,
            CreatedProvider::Desktop(p) => {
                p.destroy(computer, context, discard_unsaved).await
            }
            CreatedProvider::HostBridge(p) => {
                p.destroy(computer, context, discard_unsaved).await
            }
            CreatedProvider::DockerSupervisor(p) => {
                p.destroy(computer, context, discard_unsaved).await
            }
        }
    }

    // Remaining trait methods forward too (factory qualification:
    // is_running/is_stopped probes must reach the real provider,
    // not the trait defaults that answer "unknown").
    async fn keeps_home(&self, computer: &ComputerRef) -> Option<bool> {
        match self {
            CreatedProvider::Fake(p) => p.keeps_home(computer).await,
            CreatedProvider::None(p) => p.keeps_home(computer).await,
            CreatedProvider::Desktop(p) => p.keeps_home(computer).await,
            CreatedProvider::HostBridge(p) => p.keeps_home(computer).await,
            CreatedProvider::DockerSupervisor(p) => p.keeps_home(computer).await,
        }
    }

    async fn workspace_directories(
        &self,
        computer: &ComputerRef,
        request: crate::computers::WorkspaceDirectoryRequest,
        context: &AdapterContext,
    ) -> Option<Result<Vec<String>, SandboxError>> {
        match self {
            CreatedProvider::Fake(p) => p.workspace_directories(computer, request, context).await,
            CreatedProvider::None(p) => p.workspace_directories(computer, request, context).await,
            CreatedProvider::Desktop(p) => {
                p.workspace_directories(computer, request, context).await
            }
            CreatedProvider::HostBridge(p) => {
                p.workspace_directories(computer, request, context).await
            }
            CreatedProvider::DockerSupervisor(p) => {
                p.workspace_directories(computer, request, context).await
            }
        }
    }

    async fn environment(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
    ) -> Option<Result<Option<crate::computers::NativeEnvironment>, SandboxError>> {
        match self {
            CreatedProvider::Fake(p) => p.environment(computer, context).await,
            CreatedProvider::None(p) => p.environment(computer, context).await,
            CreatedProvider::Desktop(p) => p.environment(computer, context).await,
            CreatedProvider::HostBridge(p) => p.environment(computer, context).await,
            CreatedProvider::DockerSupervisor(p) => p.environment(computer, context).await,
        }
    }

    async fn own_connection(&self, home_key: &str) -> Option<Result<bool, SandboxError>> {
        match self {
            CreatedProvider::Fake(p) => p.own_connection(home_key).await,
            CreatedProvider::None(p) => p.own_connection(home_key).await,
            CreatedProvider::Desktop(p) => p.own_connection(home_key).await,
            CreatedProvider::HostBridge(p) => p.own_connection(home_key).await,
            CreatedProvider::DockerSupervisor(p) => p.own_connection(home_key).await,
        }
    }

    async fn is_running(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
    ) -> Option<Result<bool, SandboxError>> {
        match self {
            CreatedProvider::Fake(p) => p.is_running(computer, context).await,
            CreatedProvider::None(p) => p.is_running(computer, context).await,
            CreatedProvider::Desktop(p) => p.is_running(computer, context).await,
            CreatedProvider::HostBridge(p) => p.is_running(computer, context).await,
            CreatedProvider::DockerSupervisor(p) => p.is_running(computer, context).await,
        }
    }

    async fn is_stopped(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
    ) -> Option<Result<bool, SandboxError>> {
        match self {
            CreatedProvider::Fake(p) => p.is_stopped(computer, context).await,
            CreatedProvider::None(p) => p.is_stopped(computer, context).await,
            CreatedProvider::Desktop(p) => p.is_stopped(computer, context).await,
            CreatedProvider::HostBridge(p) => p.is_stopped(computer, context).await,
            CreatedProvider::DockerSupervisor(p) => p.is_stopped(computer, context).await,
        }
    }

    async fn has_mounted_home(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
    ) -> Option<Result<bool, SandboxError>> {
        match self {
            CreatedProvider::Fake(p) => p.has_mounted_home(computer, context).await,
            CreatedProvider::None(p) => p.has_mounted_home(computer, context).await,
            CreatedProvider::Desktop(p) => p.has_mounted_home(computer, context).await,
            CreatedProvider::HostBridge(p) => p.has_mounted_home(computer, context).await,
            CreatedProvider::DockerSupervisor(p) => p.has_mounted_home(computer, context).await,
        }
    }

    async fn cancel_run_work(
        &self,
        computer: &ComputerRef,
        computer_id: &str,
        run_id: &str,
        context: &AdapterContext,
    ) -> Result<(), SandboxError> {
        match self {
            CreatedProvider::Fake(p) => {
                p.cancel_run_work(computer, computer_id, run_id, context)
                    .await
            }
            CreatedProvider::None(p) => {
                p.cancel_run_work(computer, computer_id, run_id, context)
                    .await
            }
            CreatedProvider::Desktop(p) => {
                p.cancel_run_work(computer, computer_id, run_id, context)
                    .await
            }
            CreatedProvider::HostBridge(p) => {
                p.cancel_run_work(computer, computer_id, run_id, context)
                    .await
            }
            CreatedProvider::DockerSupervisor(p) => {
                p.cancel_run_work(computer, computer_id, run_id, context)
                    .await
            }
        }
    }

    async fn inspect_background_work(
        &self,
        computer: &ComputerRef,
        marker_id: &str,
        context: &AdapterContext,
    ) -> crate::computers::BackgroundWorkState {
        match self {
            CreatedProvider::Fake(p) => {
                p.inspect_background_work(computer, marker_id, context)
                    .await
            }
            CreatedProvider::None(p) => {
                p.inspect_background_work(computer, marker_id, context)
                    .await
            }
            CreatedProvider::Desktop(p) => {
                p.inspect_background_work(computer, marker_id, context)
                    .await
            }
            CreatedProvider::HostBridge(p) => {
                p.inspect_background_work(computer, marker_id, context)
                    .await
            }
            CreatedProvider::DockerSupervisor(p) => {
                p.inspect_background_work(computer, marker_id, context)
                    .await
            }
        }
    }

    async fn set_screen_control(
        &self,
        computer: &ComputerRef,
        interactive: bool,
        context: &AdapterContext,
        control_token: Option<&str>,
    ) -> Result<(), SandboxError> {
        match self {
            CreatedProvider::Fake(p) => {
                p.set_screen_control(computer, interactive, context, control_token)
                    .await
            }
            CreatedProvider::None(p) => {
                p.set_screen_control(computer, interactive, context, control_token)
                    .await
            }
            CreatedProvider::Desktop(p) => {
                p.set_screen_control(computer, interactive, context, control_token)
                    .await
            }
            CreatedProvider::HostBridge(p) => {
                p.set_screen_control(computer, interactive, context, control_token)
                    .await
            }
            CreatedProvider::DockerSupervisor(p) => {
                p.set_screen_control(computer, interactive, context, control_token)
                    .await
            }
        }
    }

    async fn list_stopped_files(
        &self,
        computer: &ComputerRef,
        path: &str,
        context: &AdapterContext,
        saved_at: Option<&str>,
    ) -> Option<Result<Option<Vec<crate::computers::ComputerFileEntry>>, SandboxError>> {
        match self {
            CreatedProvider::Fake(p) => {
                p.list_stopped_files(computer, path, context, saved_at)
                    .await
            }
            CreatedProvider::None(p) => {
                p.list_stopped_files(computer, path, context, saved_at)
                    .await
            }
            CreatedProvider::Desktop(p) => {
                p.list_stopped_files(computer, path, context, saved_at)
                    .await
            }
            CreatedProvider::HostBridge(p) => {
                p.list_stopped_files(computer, path, context, saved_at)
                    .await
            }
            CreatedProvider::DockerSupervisor(p) => {
                p.list_stopped_files(computer, path, context, saved_at)
                    .await
            }
        }
    }

    async fn read_stopped_file(
        &self,
        computer: &ComputerRef,
        path: &str,
        context: &AdapterContext,
        max_bytes: u64,
        saved_at: Option<&str>,
    ) -> Option<Result<Option<Vec<u8>>, SandboxError>> {
        match self {
            CreatedProvider::Fake(p) => {
                p.read_stopped_file(computer, path, context, max_bytes, saved_at)
                    .await
            }
            CreatedProvider::None(p) => {
                p.read_stopped_file(computer, path, context, max_bytes, saved_at)
                    .await
            }
            CreatedProvider::Desktop(p) => {
                p.read_stopped_file(computer, path, context, max_bytes, saved_at)
                    .await
            }
            CreatedProvider::HostBridge(p) => {
                p.read_stopped_file(computer, path, context, max_bytes, saved_at)
                    .await
            }
            CreatedProvider::DockerSupervisor(p) => {
                p.read_stopped_file(computer, path, context, max_bytes, saved_at)
                    .await
            }
        }
    }

    async fn keep_alive(&self, computer: &ComputerRef) -> Result<(), SandboxError> {
        match self {
            CreatedProvider::Fake(p) => p.keep_alive(computer).await,
            CreatedProvider::None(p) => p.keep_alive(computer).await,
            CreatedProvider::Desktop(p) => p.keep_alive(computer).await,
            CreatedProvider::HostBridge(p) => p.keep_alive(computer).await,
            CreatedProvider::DockerSupervisor(p) => p.keep_alive(computer).await,
        }
    }

    async fn release_screen(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
    ) -> Result<(), SandboxError> {
        match self {
            CreatedProvider::Fake(p) => p.release_screen(computer, context).await,
            CreatedProvider::None(p) => p.release_screen(computer, context).await,
            CreatedProvider::Desktop(p) => p.release_screen(computer, context).await,
            CreatedProvider::HostBridge(p) => p.release_screen(computer, context).await,
            CreatedProvider::DockerSupervisor(p) => p.release_screen(computer, context).await,
        }
    }

    async fn page_browser(
        &self,
        computer: &ComputerRef,
        request: crate::computers::PageBrowserCommand,
        context: &AdapterContext,
    ) -> Option<Result<crate::computers::PageBrowserResult, SandboxError>> {
        match self {
            CreatedProvider::Fake(p) => p.page_browser(computer, request, context).await,
            CreatedProvider::None(p) => p.page_browser(computer, request, context).await,
            CreatedProvider::Desktop(p) => {
                p.page_browser(computer, request, context).await
            }
            CreatedProvider::HostBridge(p) => {
                p.page_browser(computer, request, context).await
            }
            CreatedProvider::DockerSupervisor(p) => {
                p.page_browser(computer, request, context).await
            }
        }
    }

    async fn delete_machine(
        &self,
        machine: crate::computers::UnreferencedMachine,
        signal: crate::types::AbortSignal,
    ) -> Option<Result<(), SandboxError>> {
        match self {
            CreatedProvider::Fake(p) => p.delete_machine(machine, signal).await,
            CreatedProvider::None(p) => p.delete_machine(machine, signal).await,
            CreatedProvider::Desktop(p) => p.delete_machine(machine, signal).await,
            CreatedProvider::HostBridge(p) => p.delete_machine(machine, signal).await,
            CreatedProvider::DockerSupervisor(p) => p.delete_machine(machine, signal).await,
        }
    }
}

/// TS descriptor `create(options)`. Implemented for `fake` and `none`;
/// `docker` builds the supervisor stub; other known live kinds fail with
/// [`ComputerProviderError::NotYetPorted`] until their port lands.
pub fn create(
    kind: &str,
    options: &SandboxProviderOptions,
) -> Result<CreatedProvider, ComputerProviderError> {
    // The sandbox factory (TOOL-44) answers kinds with no Rust
    // provider yet and kinds missing required settings.
    if is_known_kind(kind)
        && let Some(Ok(provider)) = crate::sandbox::decide(kind, options, None)
    {
        return Ok(provider);
    }
    match kind {
        "fake" => Ok(CreatedProvider::Fake(FakeSandboxProvider::new())),
        "none" => Ok(CreatedProvider::None(NoneSandboxProvider::new())),
        "docker" => Ok(CreatedProvider::DockerSupervisor(
            DockerSupervisorHttp::new(
                options.supervisor_url.clone(),
                options.supervisor_token.clone(),
            ),
        )),
        known if is_known_kind(known) => Err(ComputerProviderError::NotYetPorted {
            kind: known.to_string(),
            detail: "live provider port pending".to_string(),
        }),
        unknown => Err(ComputerProviderError::UnknownKind(unknown.to_string())),
    }
}

/// Resolves env bindings for `kind`, then [`create`]s. For `docker` the
/// wired supervisor URL/token also come from `SANDBOX_SUPERVISOR_URL` and
/// `SANDBOX_SUPERVISOR_TOKEN` in the same source when present.
pub fn create_from_env(
    kind: &str,
    source: &HashMap<String, String>,
) -> Result<CreatedProvider, ComputerProviderError> {
    let mut options = resolve_options(kind, source)?;
    if kind == "docker" {
        options.supervisor_url =
            optional_trimmed(source.get("SANDBOX_SUPERVISOR_URL")).or(options.supervisor_url);
        options.supervisor_token =
            optional_trimmed(source.get("SANDBOX_SUPERVISOR_TOKEN")).or(options.supervisor_token);
    }
    create(kind, &options)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn registry_completeness_eighteen_kinds_in_ts_order() {
        let providers = computer_providers();
        assert_eq!(providers.len(), 18);
        let kinds: Vec<&str> = providers.iter().map(|d| d.kind).collect();
        assert_eq!(kinds, KNOWN_KINDS.to_vec());
        for kind in KNOWN_KINDS {
            assert!(is_known_kind(kind), "{kind} must be known");
            assert!(descriptor(kind).is_some(), "{kind} needs a descriptor");
        }
        assert!(!is_known_kind("hyper-v"));
        assert!(!is_known_kind(""));
        assert!(descriptor("hyper-v").is_none());
        // Every binding option is assignable (resolve would debug-assert,
        // but check statically too via a full-source resolve below).
        assert_eq!(descriptor("local-vm").unwrap().kind, "local-vm");
    }

    #[test]
    fn capabilities_spot_checks_match_ts_descriptors() {
        let none = descriptor("none").unwrap();
        assert_eq!(none.capabilities.unavailable, Some(true));
        assert!(!none.capabilities.terminal);

        let docker = descriptor("docker").unwrap();
        assert_eq!(
            docker.capabilities.server_home_mount,
            ServerHomeMount::Always
        );
        assert_eq!(docker.capabilities.offers_host_computer, Some(true));
        assert!(docker.capabilities.terminal && docker.capabilities.stored_home_is_backup);

        let boat = descriptor("boat").unwrap();
        assert_eq!(
            (
                boat.capabilities.screen_width,
                boat.capabilities.screen_height
            ),
            (1920, 1080)
        );
        assert_eq!(boat.capabilities.read_stopped_files, Some(true));
        assert_eq!(boat.capabilities.sized_usage, Some(true));
        assert_eq!(boat.capabilities.browser_vm_memory, Some(true));
        assert_eq!(
            boat.capabilities.remote_disk_mount,
            Some(RemoteDiskMount::InGuest)
        );

        let wuying = descriptor("wuying").unwrap();
        assert!(wuying.capabilities.native_shell && !wuying.capabilities.terminal);
        assert!(wuying.capabilities.stored_home_is_backup);

        let kubernetes = descriptor("kubernetes").unwrap();
        assert_eq!(
            kubernetes.capabilities.server_home_mount,
            ServerHomeMount::Optional
        );

        let desktop = descriptor("desktop").unwrap();
        assert!(desktop.capabilities.runs_on_user_machine && desktop.capabilities.native_shell);
        assert_eq!(desktop.capabilities.max_file_bytes, Some(8 * 1024 * 1024));

        let fake = descriptor("fake").unwrap();
        assert_eq!(
            (
                fake.capabilities.screen_width,
                fake.capabilities.screen_height
            ),
            (1280, 800)
        );
        assert_eq!(fake.capabilities.server_home_mount, ServerHomeMount::Never);

        for kind in ["e2b", "novita", "daytona", "createos", "boxd", "instabox"] {
            let def = descriptor(kind).unwrap();
            assert_eq!(
                def.capabilities.remote_disk_mount,
                Some(RemoteDiskMount::InGuest),
                "{kind} mounts remote disks in-guest"
            );
            assert!(def.capabilities.server_owns_stored_team_home, "{kind}");
        }
        assert_eq!(
            descriptor("railway")
                .unwrap()
                .capabilities
                .remote_disk_mount,
            None
        );
    }

    #[test]
    fn settings_fields_required_matches_env_binding() {
        for def in computer_providers() {
            let Some(settings) = &def.settings else {
                continue;
            };
            for field in &settings.fields {
                let binding = def
                    .env
                    .iter()
                    .find(|b| b.option == field.option)
                    .unwrap_or_else(|| panic!("{} field {} has no binding", def.kind, field.key));
                assert_eq!(
                    field.required, binding.required,
                    "{}:{}",
                    def.kind, field.key
                );
            }
        }
        let boat = descriptor("boat").unwrap();
        let sign_in = boat.settings.unwrap().sign_in.unwrap();
        assert_eq!(sign_in.credential_option, "boatApiKey");
        assert_eq!(sign_in.client_id_option, "boatOAuthClientId");
        assert_eq!(sign_in.scopes.len(), 13);
        let wuying = descriptor("wuying").unwrap();
        let fields = wuying.settings.unwrap().fields;
        assert_eq!(fields.len(), 7);
        assert_eq!(
            fields
                .iter()
                .find(|f| f.key == "mcpToken")
                .unwrap()
                .destination,
            Some("mcpUrl")
        );
        for kind in [
            "none",
            "docker",
            "kubernetes",
            "incus",
            "exe",
            "local-vm",
            "desktop",
            "fake",
        ] {
            assert!(
                descriptor(kind).unwrap().settings.is_none(),
                "{kind} has no settings"
            );
        }
    }

    #[test]
    fn env_required_validation_per_kind() {
        let empty = HashMap::new();
        // Kinds with required bindings fail and name every missing env var.
        let cases: &[(&str, &[&str])] = &[
            ("boat", &["BOAT_API_KEY"]),
            (
                "wuying",
                &[
                    "WUYING_ACCESS_KEY_ID",
                    "WUYING_ACCESS_KEY_SECRET",
                    "WUYING_DESKTOP_ID",
                    "WUYING_END_USER_ID",
                    "WUYING_MCP_URL",
                    "WUYING_MCP_TOKEN",
                ],
            ),
            ("e2b", &["E2B_API_KEY"]),
            ("novita", &["NOVITA_API_KEY"]),
            ("daytona", &["DAYTONA_API_KEY"]),
            ("createos", &["CREATEOS_SANDBOX_API_KEY"]),
            ("boxd", &["BOXD_API_KEY"]),
            ("instabox", &["INSTABOX_API_KEY"]),
            ("railway", &["RAILWAY_API_TOKEN", "RAILWAY_ENVIRONMENT_ID"]),
            ("digitalocean", &["DIGITALOCEAN_TOKEN"]),
            (
                "incus",
                &[
                    "INCUS_SANDBOX_URL",
                    "INCUS_SANDBOX_CLIENT_CERT",
                    "INCUS_SANDBOX_CLIENT_KEY",
                ],
            ),
            ("exe", &["EXE_SANDBOX_KEY"]),
        ];
        for (kind, names) in cases {
            let error = resolve_options(kind, &empty).unwrap_err();
            assert_eq!(
                error,
                ComputerProviderError::MissingRequiredEnv {
                    kind: kind.to_string(),
                    names: names.iter().map(|n| n.to_string()).collect(),
                },
                "{kind}"
            );
        }
        // Kinds without required bindings resolve from an empty source.
        for kind in [
            "none",
            "docker",
            "kubernetes",
            "local-vm",
            "desktop",
            "fake",
        ] {
            assert!(
                resolve_options(kind, &empty).is_ok(),
                "{kind} must resolve empty"
            );
        }
        // Blank optional-read values count as missing; raw values do not trim.
        let blank = source(&[("BOAT_API_KEY", "   ")]);
        assert!(matches!(
            resolve_options("boat", &blank),
            Err(ComputerProviderError::MissingRequiredEnv { .. })
        ));
        let raw = source(&[("E2B_API_KEY", "  padded  ")]);
        assert_eq!(
            resolve_options("e2b", &raw).unwrap().e2b_api_key.as_deref(),
            Some("  padded  ")
        );
        // Satisfied required sets land in options (trimmed for optional-read).
        let boat = source(&[
            ("BOAT_API_KEY", " key-1 "),
            ("BOAT_API_URL", "https://api.boat.dev"),
        ]);
        let resolved = resolve_options("boat", &boat).unwrap();
        assert_eq!(resolved.boat_api_key.as_deref(), Some("key-1"));
        assert_eq!(
            resolved.boat_api_url.as_deref(),
            Some("https://api.boat.dev")
        );
    }

    #[test]
    fn env_read_modes_pem_string_map_positive_integer_home_claim() {
        let incus = source(&[
            ("INCUS_SANDBOX_URL", "https://127.0.0.1:8443"),
            ("INCUS_SANDBOX_CLIENT_CERT", "CERT\\nLINE2\\n"),
            ("INCUS_SANDBOX_CLIENT_KEY", "KEY"),
        ]);
        let resolved = resolve_options("incus", &incus).unwrap();
        assert_eq!(resolved.incus_client_cert.as_deref(), Some("CERT\nLINE2\n"));

        let kube = source(&[
            ("KUBERNETES_SANDBOX_POD_LABELS", "{\"team\":\"bots\"}"),
            ("KUBERNETES_SANDBOX_READY_TIMEOUT_MS", "45000"),
            ("KUBERNETES_SANDBOX_HOME_CLAIM", "claim-1"),
        ]);
        let resolved = resolve_options("kubernetes", &kube).unwrap();
        assert_eq!(
            resolved
                .kubernetes_pod_labels
                .unwrap()
                .get("team")
                .map(String::as_str),
            Some("bots")
        );
        assert_eq!(resolved.kubernetes_ready_timeout_ms, Some(45000));
        assert_eq!(resolved.kubernetes_home_claim.as_deref(), Some("claim-1"));

        // Object storage suppresses the home claim, as in TS.
        let suppressed = source(&[
            ("KUBERNETES_SANDBOX_HOME_CLAIM", "claim-1"),
            ("OBJECT_STORAGE_BUCKET", "bucket-1"),
        ]);
        assert_eq!(
            resolve_options("kubernetes", &suppressed)
                .unwrap()
                .kubernetes_home_claim,
            None
        );

        for bad in ["not-json", "[1,2]", "{\"a\":1}"] {
            let error = resolve_options(
                "kubernetes",
                &source(&[("KUBERNETES_SANDBOX_POD_LABELS", bad)]),
            )
            .unwrap_err();
            assert_eq!(
                error,
                ComputerProviderError::InvalidStringMap {
                    name: "KUBERNETES_SANDBOX_POD_LABELS".to_string()
                },
                "{bad}"
            );
        }
        for bad in ["0", "-1", "1.5", "soon"] {
            let error = resolve_options(
                "exe",
                &source(&[("EXE_SANDBOX_KEY", "k"), ("EXE_SANDBOX_CPUS", bad)]),
            )
            .unwrap_err();
            assert_eq!(
                error,
                ComputerProviderError::InvalidPositiveInteger {
                    name: "EXE_SANDBOX_CPUS".to_string()
                },
                "{bad}"
            );
        }
        let exe = resolve_options(
            "exe",
            &source(&[("EXE_SANDBOX_KEY", "k"), ("EXE_SANDBOX_CPUS", "4")]),
        )
        .unwrap();
        assert_eq!(exe.exe_cpus, Some(4));
    }

    #[test]
    fn docker_unavailable_only_in_production_without_token() {
        assert!(is_unavailable(
            "docker",
            &source(&[("NODE_ENV", "production")])
        ));
        assert!(!is_unavailable(
            "docker",
            &source(&[
                ("NODE_ENV", "production"),
                ("SANDBOX_SUPERVISOR_TOKEN", "tok")
            ])
        ));
        assert!(!is_unavailable(
            "docker",
            &source(&[("NODE_ENV", "development")])
        ));
        assert!(!is_unavailable(
            "e2b",
            &source(&[("NODE_ENV", "production")])
        ));
        assert!(is_unavailable(
            "docker",
            &source(&[
                ("NODE_ENV", "production"),
                ("SANDBOX_SUPERVISOR_TOKEN", "  ")
            ])
        ));
    }

    #[test]
    fn wuying_region_validation_matches_ts() {
        assert!(validate_settings("wuying", &HashMap::new()).is_ok());
        assert!(validate_settings("wuying", &source(&[("regionId", "cn-hangzhou")])).is_ok());
        for bad in ["cn_hangzhou", "CN-hangzhou", "cn", "cn-"] {
            let error = validate_settings("wuying", &source(&[("regionId", bad)])).unwrap_err();
            assert_eq!(
                error,
                ComputerProviderError::InvalidSettings("Invalid region".to_string()),
                "{bad}"
            );
        }
        assert!(validate_settings("boat", &source(&[("regionId", "bogus!!")])).is_ok());
    }

    #[tokio::test]
    async fn fake_creation_provisions_and_executes() {
        let provider = create("fake", &SandboxProviderOptions::default()).unwrap();
        assert_eq!(provider.kind(), "fake");
        assert_eq!(provider.describe().id, "fake");
        let context = AdapterContext::new("op-1", "space-1", "user-1");
        let computer = provider
            .provision(
                ProvisionRequest {
                    bot_id: "bot-1".to_string(),
                    home_path: "/home/rakazo".to_string(),
                    ..ProvisionRequest::default()
                },
                &context,
            )
            .await
            .unwrap();
        assert_eq!(computer.kind, "fake");
        let events = provider
            .execute(
                &computer,
                CommandRequest {
                    argv: vec!["echo".to_string(), "hello".to_string()],
                    ..CommandRequest::default()
                },
                &context,
            )
            .await
            .unwrap();
        assert_eq!(
            events,
            vec![
                ProcessEvent::Stdout {
                    data: "hello\n".to_string()
                },
                ProcessEvent::Exit { code: 0 },
            ]
        );
        // Env-resolved creation of fake also works (no bindings).
        let from_env = create_from_env("fake", &HashMap::new()).unwrap();
        assert_eq!(from_env.kind(), "fake");
    }

    #[tokio::test]
    async fn none_creation_fails_closed_with_ts_message() {
        let provider = create("none", &SandboxProviderOptions::default()).unwrap();
        assert_eq!(provider.kind(), "none");
        assert_eq!(provider.describe().id, "none");
        assert!(!provider.describe().capabilities.graphical);
        assert_eq!(
            provider.provision_kind(None).await,
            Some(Ok("none".to_string()))
        );
        let context = AdapterContext::new("op-2", "space-1", "user-1");
        let error = provider
            .provision(
                ProvisionRequest {
                    bot_id: "bot-1".to_string(),
                    home_path: "/home/rakazo".to_string(),
                    ..ProvisionRequest::default()
                },
                &context,
            )
            .await
            .unwrap_err();
        assert_eq!(error, SandboxError::Other(NO_SANDBOX_MESSAGE.to_string()));
        assert!(NO_SANDBOX_MESSAGE.contains("SANDBOX_PROVIDER=docker"));
    }

    /// Minimal hand-rolled fake supervisor HTTP server for the factory test.
    async fn spawn_fake_supervisor() -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen: std::sync::Arc<std::sync::Mutex<Vec<String>>> =
            std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen_task = seen.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let seen_conn = seen_task.clone();
                tokio::spawn(async move {
                    let mut buf: Vec<u8> = Vec::new();
                    let mut chunk = [0u8; 4096];
                    // Read headers, then exactly content-length body bytes.
                    let header_end = loop {
                        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            break pos + 4;
                        }
                        match socket.read(&mut chunk).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => buf.extend_from_slice(&chunk[..n]),
                        }
                    };
                    let headers_text = String::from_utf8_lossy(&buf[..header_end]).to_string();
                    let content_length: usize = headers_text
                        .lines()
                        .find_map(|l| {
                            let (k, v) = l.split_once(':')?;
                            k.trim()
                                .eq_ignore_ascii_case("content-length")
                                .then(|| v.trim().parse().ok())
                                .flatten()
                        })
                        .unwrap_or(0);
                    while buf.len() < header_end + content_length {
                        match socket.read(&mut chunk).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => buf.extend_from_slice(&chunk[..n]),
                        }
                    }
                    let request_line = headers_text.lines().next().unwrap_or_default().to_string();
                    let body = String::from_utf8_lossy(&buf[header_end..]).to_string();
                    seen_conn
                        .lock()
                        .unwrap()
                        .push(format!("{request_line}\n{headers_text}\n{body}"));
                    let (status, content_type, reply) = fake_supervisor_reply(&request_line);
                    let response = format!(
                        "HTTP/1.1 {status}\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{reply}",
                        reply.len()
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                });
            }
        });
        (format!("http://{addr}"), seen)
    }

    fn fake_supervisor_reply(request_line: &str) -> (String, String, String) {
        let mut parts = request_line.split_whitespace();
        let method = parts.next().unwrap_or_default();
        let path = parts.next().unwrap_or_default();
        let route = path.split('?').next().unwrap_or_default();
        match (method, route) {
            ("POST", "/computers") => (
                "200 OK".to_string(),
                "application/json".to_string(),
                r#"{"id":"comp-1","image":"img:1","resumed":false}"#.to_string(),
            ),
            ("GET", "/computers/comp-1") => (
                "200 OK".to_string(),
                "application/json".to_string(),
                r#"{"id":"comp-1","running":true,"image":"img:1"}"#.to_string(),
            ),
            ("POST", "/computers/comp-1/exec") => (
                "200 OK".to_string(),
                "application/x-ndjson; charset=utf-8".to_string(),
                "{\"type\":\"stdout\",\"data\":\"hello\\n\"}\n{\"type\":\"exit\",\"code\":0}\n"
                    .to_string(),
            ),
            ("POST", "/computers/comp-1/files") => (
                "200 OK".to_string(),
                "application/json".to_string(),
                r#"{"ok":true}"#.to_string(),
            ),
            ("GET", "/computers/comp-1/files") => {
                if path.contains("mode=read") {
                    (
                        "200 OK".to_string(),
                        "application/json".to_string(),
                        r#"{"content":"ZmlsZS1ib2R5"}"#.to_string(), // "file-body"
                    )
                } else {
                    (
                        "200 OK".to_string(),
                        "application/json".to_string(),
                        r#"[{"path":"a.txt","kind":"file","size":9}]"#.to_string(),
                    )
                }
            }
            ("POST", "/computers/comp-1/stop") => (
                "200 OK".to_string(),
                "application/json".to_string(),
                r#"{"ok":true}"#.to_string(),
            ),
            ("DELETE", "/computers/comp-1") => (
                "200 OK".to_string(),
                "application/json".to_string(),
                r#"{"ok":true}"#.to_string(),
            ),
            _ => (
                "404 Not Found".to_string(),
                "application/json".to_string(),
                r#"{"error":"computer not found"}"#.to_string(),
            ),
        }
    }

    #[tokio::test]
    async fn docker_http_provider_provisions_and_runs_through_fake_supervisor() {
        let (base_url, seen) = spawn_fake_supervisor().await;
        let options = SandboxProviderOptions {
            supervisor_url: Some(base_url.clone()),
            supervisor_token: Some("tok-1".to_string()),
            ..Default::default()
        };
        let provider = create("docker", &options).unwrap();
        assert_eq!(provider.kind(), "docker");
        assert!(provider.describe().capabilities.pty);
        let CreatedProvider::DockerSupervisor(http) = &provider else {
            panic!("docker must build the supervisor HTTP provider");
        };
        assert_eq!(http.supervisor_url, base_url);
        assert_eq!(http.supervisor_token.as_deref(), Some("tok-1"));

        let context = AdapterContext::new("op-3", "space-1", "user-1");
        let computer = provider
            .provision(
                ProvisionRequest {
                    bot_id: "bot-1".to_string(),
                    home_path: "/data/homes/bot-1".to_string(),
                    ..ProvisionRequest::default()
                },
                &context,
            )
            .await
            .unwrap();
        assert_eq!(computer.id, "comp-1");
        assert_eq!(computer.kind, "docker");
        assert_eq!(computer.fresh, Some(true));

        let events = provider
            .execute(
                &computer,
                CommandRequest {
                    argv: vec!["echo".to_string(), "hi".to_string()],
                    ..CommandRequest::default()
                },
                &context,
            )
            .await
            .unwrap();
        assert_eq!(
            events,
            vec![
                crate::computers::ProcessEvent::Stdout {
                    data: "hello\n".to_string()
                },
                crate::computers::ProcessEvent::Exit { code: 0 },
            ]
        );

        provider
            .write_file(
                &computer,
                PortableFile {
                    path: "a.txt".to_string(),
                    content: b"file-body".to_vec(),
                    executable: false,
                },
                &context,
            )
            .await
            .unwrap();
        let read = provider
            .read_file(&computer, "a.txt", &context, None)
            .await
            .unwrap();
        assert_eq!(read, b"file-body".to_vec());

        provider.stop(&computer, &context, false).await.unwrap();
        provider.destroy(&computer, &context, false).await.unwrap();

        let seen = seen.lock().unwrap().join("\n---\n");
        assert!(seen.contains("POST /computers HTTP"), "{seen}");
        assert!(seen.contains("\"botId\":\"bot-1\""), "{seen}");
        assert!(seen.contains("\"spaceId\":\"space-1\""), "{seen}");
        assert!(
            seen.to_lowercase().contains("authorization: bearer tok-1"),
            "{seen}"
        );
        assert!(
            seen.to_lowercase().contains("x-rakazo-space-id: space-1"),
            "{seen}"
        );
        assert!(seen.contains("POST /computers/comp-1/exec"), "{seen}");
        assert!(seen.contains("DELETE /computers/comp-1"), "{seen}");

        // Env creation reads the wired supervisor pair; trailing slash trims.
        let from_env = create_from_env(
            "docker",
            &source(&[
                ("SANDBOX_SUPERVISOR_URL", "http://127.0.0.1:7091/"),
                ("SANDBOX_SUPERVISOR_TOKEN", "tok-2"),
            ]),
        )
        .unwrap();
        let CreatedProvider::DockerSupervisor(http) = &from_env else {
            panic!("docker env creation must build the HTTP provider");
        };
        assert_eq!(http.supervisor_url, "http://127.0.0.1:7091");
        assert_eq!(http.supervisor_token.as_deref(), Some("tok-2"));
    }

    #[test]
    fn create_rejects_unknown_and_unported_live_kinds() {
        assert_eq!(
            create("hyper-v", &SandboxProviderOptions::default()).unwrap_err(),
            ComputerProviderError::UnknownKind("hyper-v".to_string())
        );
        assert_eq!(
            resolve_options("hyper-v", &HashMap::new()).unwrap_err(),
            ComputerProviderError::UnknownKind("hyper-v".to_string())
        );
        // TOOL-44: kinds with no Rust provider yet boot as the none
        // provider named by the factory sentence, not an error.
        for kind in ["boat", "e2b", "kubernetes", "desktop"] {
            let CreatedProvider::None(provider) =
                create(kind, &SandboxProviderOptions::default()).unwrap()
            else {
                panic!("{kind} must boot as none");
            };
            assert!(
                provider
                    .message
                    .contains(&format!("SANDBOX_PROVIDER={kind}")),
                "{kind}: {}",
                provider.message
            );
            assert!(
                provider.message.starts_with("Computers unavailable:"),
                "{kind}: {}",
                provider.message
            );
        }
        // Missing env still fails in resolve before the factory.
        assert!(matches!(
            create_from_env("e2b", &HashMap::new()),
            Err(ComputerProviderError::MissingRequiredEnv { .. })
        ));
        // With its key, e2b still boots as none until TOOL-45 lands it.
        let CreatedProvider::None(provider) =
            create_from_env("e2b", &source(&[("E2B_API_KEY", "k")])).unwrap()
        else {
            panic!("e2b with key must boot as none");
        };
        assert!(
            provider.message.contains("SANDBOX_PROVIDER=e2b"),
            "{}",
            provider.message
        );
    }
}
