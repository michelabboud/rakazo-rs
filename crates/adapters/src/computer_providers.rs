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
//! and `none` (fails closed with the TS message). `docker` returns a
//! documented supervisor-HTTP stub whose operations fail with a typed
//! not-yet-ported error; every other live kind fails the same way at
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

/// Registry and construction failures. `NotYetPorted` messages name the
/// kind; docker-stub operations reuse the same wording via
/// [`not_yet_ported_message`].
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

fn not_yet_ported_message(kind: &str, detail: &str) -> String {
    format!("computer provider {kind} not yet ported: {detail}")
}

fn optional_trimmed(value: Option<&String>) -> Option<String> {
    value.and_then(|v| {
        let trimmed = v.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        }
    })
}

enum ParsedValue {
    Text(Option<String>),
    Map(Option<HashMap<String, String>>),
    Int(Option<u64>),
}

fn parse_binding(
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

fn assign(options: &mut SandboxProviderOptions, option: &str, value: ParsedValue) -> bool {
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

fn option_is_set(options: &SandboxProviderOptions, option: &str) -> bool {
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

/// Documented stub for TS `DockerSandboxProvider` (docker-sandbox.ts).
/// Holds the supervisor HTTP shape — base URL (default
/// [`DOCKER_DEFAULT_SUPERVISOR_URL`]), `Authorization: Bearer <token>`
/// header, and paths `/computers/{id}` plus `/browser`, `/screen-mode`,
/// `/terminal`, `/input`, `/observe`, `/actions`, `/files`, `/screen`,
/// `/stop` — but performs no requests: every operation fails with the
/// typed not-yet-ported message until the supervisor client is ported.
#[derive(Clone, Debug)]
pub struct DockerSupervisorStub {
    pub supervisor_url: String,
    pub supervisor_token: Option<String>,
}

impl DockerSupervisorStub {
    pub fn new(supervisor_url: Option<String>, supervisor_token: Option<String>) -> Self {
        let url = optional_trimmed(supervisor_url.as_ref())
            .unwrap_or_else(|| DOCKER_DEFAULT_SUPERVISOR_URL.to_string());
        Self {
            supervisor_url: url.trim_end_matches('/').to_string(),
            supervisor_token,
        }
    }

    fn fail<T>(&self, operation: &str) -> Result<T, SandboxError> {
        Err(SandboxError::Other(not_yet_ported_message(
            "docker",
            &format!(
                "supervisor HTTP {operation} at {} not yet ported",
                self.supervisor_url
            ),
        )))
    }
}

#[allow(async_fn_in_trait)]
impl SandboxProvider for DockerSupervisorStub {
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
        _request: ProvisionRequest,
        _context: &AdapterContext,
    ) -> Result<ComputerRef, SandboxError> {
        self.fail("provision POST /computers")
    }

    async fn prepare(
        &self,
        _computer: &ComputerRef,
        _context: &AdapterContext,
    ) -> Result<(), SandboxError> {
        self.fail("prepare")
    }

    async fn execute(
        &self,
        _computer: &ComputerRef,
        _request: CommandRequest,
        _context: &AdapterContext,
    ) -> Result<Vec<ProcessEvent>, SandboxError> {
        self.fail("execute")
    }

    async fn connect_screen(
        &self,
        _computer: &ComputerRef,
        _request: ScreenRequest,
        _context: &AdapterContext,
    ) -> Result<ScreenSession, SandboxError> {
        self.fail("connect screen GET /computers/{id}/screen")
    }

    async fn connect_terminal(
        &self,
        _computer: &ComputerRef,
        _request: TerminalRequest,
        _context: &AdapterContext,
    ) -> Option<Result<TerminalSession, SandboxError>> {
        Some(self.fail("terminal POST /computers/{id}/terminal"))
    }

    async fn send_input(
        &self,
        _computer: &ComputerRef,
        _input: ComputerInput,
        _lease: &ControlLeaseRef,
        _context: &AdapterContext,
    ) -> Result<(), SandboxError> {
        self.fail("input POST /computers/{id}/input")
    }

    async fn observe(
        &self,
        _computer: &ComputerRef,
        _context: &AdapterContext,
    ) -> Result<ComputerObservation, SandboxError> {
        self.fail("observe POST /computers/{id}/observe")
    }

    async fn act(
        &self,
        _computer: &ComputerRef,
        _request: ComputerActionRequest,
        _context: &AdapterContext,
    ) -> Result<ComputerActionResult, SandboxError> {
        self.fail("actions POST /computers/{id}/actions")
    }

    async fn list_files(
        &self,
        _computer: &ComputerRef,
        _path: &str,
        _context: &AdapterContext,
    ) -> Result<Vec<ComputerFileEntry>, SandboxError> {
        self.fail("files GET /computers/{id}/files")
    }

    async fn read_file(
        &self,
        _computer: &ComputerRef,
        _path: &str,
        _context: &AdapterContext,
        _max_bytes: Option<u64>,
    ) -> Result<Vec<u8>, SandboxError> {
        self.fail("read file")
    }

    async fn write_file(
        &self,
        _computer: &ComputerRef,
        _file: PortableFile,
        _context: &AdapterContext,
    ) -> Result<(), SandboxError> {
        self.fail("write file")
    }

    async fn export_workspace(
        &self,
        _computer: &ComputerRef,
        _context: &AdapterContext,
        _limits: Option<WorkspaceExportLimits>,
    ) -> Result<Vec<PortableFile>, SandboxError> {
        self.fail("export workspace")
    }

    async fn import_workspace(
        &self,
        _computer: &ComputerRef,
        _files: Vec<PortableFile>,
        _context: &AdapterContext,
    ) -> Result<(), SandboxError> {
        self.fail("import workspace")
    }

    async fn snapshot(
        &self,
        _computer: &ComputerRef,
        _context: &AdapterContext,
    ) -> Result<SnapshotRef, SandboxError> {
        self.fail("snapshot")
    }

    async fn stop(
        &self,
        _computer: &ComputerRef,
        _context: &AdapterContext,
        _discard_unsaved: bool,
    ) -> Result<(), SandboxError> {
        self.fail("stop POST /computers/{id}/stop")
    }

    async fn destroy(
        &self,
        _computer: &ComputerRef,
        _context: &AdapterContext,
        _discard_unsaved: bool,
    ) -> Result<(), SandboxError> {
        self.fail("destroy DELETE /computers/{id}")
    }
}

/// A provider built by [`create`]. An enum (not `dyn SandboxProvider`)
/// because the trait's async methods are not dyn-compatible.
pub enum CreatedProvider {
    Fake(FakeSandboxProvider),
    None(NoneSandboxProvider),
    DockerSupervisor(DockerSupervisorStub),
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
        }
    }
}

#[allow(async_fn_in_trait)]
impl SandboxProvider for CreatedProvider {
    fn describe(&self) -> AdapterDescriptor<crate::computers::SandboxCapabilities> {
        match self {
            CreatedProvider::Fake(p) => p.describe(),
            CreatedProvider::None(p) => p.describe(),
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
            CreatedProvider::DockerSupervisor(p) => {
                p.destroy(computer, context, discard_unsaved).await
            }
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
    match kind {
        "fake" => Ok(CreatedProvider::Fake(FakeSandboxProvider::new())),
        "none" => Ok(CreatedProvider::None(NoneSandboxProvider::new())),
        "docker" => Ok(CreatedProvider::DockerSupervisor(
            DockerSupervisorStub::new(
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

    #[tokio::test]
    async fn docker_stub_holds_supervisor_shape_and_fails_not_yet_ported() {
        let options = SandboxProviderOptions {
            supervisor_token: Some("tok-1".to_string()),
            ..Default::default()
        };
        let provider = create("docker", &options).unwrap();
        assert_eq!(provider.kind(), "docker");
        assert_eq!(provider.describe().id, "docker");
        assert!(provider.describe().capabilities.pty);
        let CreatedProvider::DockerSupervisor(stub) = &provider else {
            panic!("docker must build the supervisor stub");
        };
        assert_eq!(stub.supervisor_url, DOCKER_DEFAULT_SUPERVISOR_URL);
        assert_eq!(stub.supervisor_token.as_deref(), Some("tok-1"));

        let context = AdapterContext::new("op-3", "space-1", "user-1");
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
        let text = error.to_string();
        assert!(text.contains("not yet ported"), "{text}");
        assert!(text.contains("supervisor"), "{text}");
        assert!(text.contains(DOCKER_DEFAULT_SUPERVISOR_URL), "{text}");

        // Env creation reads the wired supervisor pair; trailing slash trims.
        let from_env = create_from_env(
            "docker",
            &source(&[
                ("SANDBOX_SUPERVISOR_URL", "http://127.0.0.1:7091/"),
                ("SANDBOX_SUPERVISOR_TOKEN", "tok-2"),
            ]),
        )
        .unwrap();
        let CreatedProvider::DockerSupervisor(stub) = &from_env else {
            panic!("docker env creation must build the stub");
        };
        assert_eq!(stub.supervisor_url, "http://127.0.0.1:7091");
        assert_eq!(stub.supervisor_token.as_deref(), Some("tok-2"));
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
        for kind in ["boat", "e2b", "kubernetes", "desktop"] {
            assert_eq!(
                create(kind, &SandboxProviderOptions::default()).unwrap_err(),
                ComputerProviderError::NotYetPorted {
                    kind: kind.to_string(),
                    detail: "live provider port pending".to_string(),
                },
                "{kind}"
            );
        }
        // Missing env still fails before the not-yet-ported live create.
        assert!(matches!(
            create_from_env("e2b", &HashMap::new()),
            Err(ComputerProviderError::MissingRequiredEnv { .. })
        ));
        let with_key = create_from_env("e2b", &source(&[("E2B_API_KEY", "k")])).unwrap_err();
        assert!(matches!(
            with_key,
            ComputerProviderError::NotYetPorted { .. }
        ));
    }
}
