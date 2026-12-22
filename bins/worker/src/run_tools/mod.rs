//! How a bot's run gets its tools (TOOL-1): the per-run
//! registry, the context each tool receives, and the one
//! path every call takes. Areas add one `register` fn here
//! plus one line in `register_areas`, in alphabetical
//! order between the markers.

pub mod approval_rules;
pub mod ask_user;
pub mod agent_connections;
pub mod bot_messages;
pub mod browser;
pub mod cloud_agents;
pub mod context;
pub mod execute;
pub mod facts;
pub mod feedback;
pub mod files;
pub mod gate;
pub mod media;
pub mod occurrence;
pub mod owner_device;
pub mod pay_click;
pub mod phone_calls;
pub mod post;
pub mod preferences;
pub mod purchases;
pub mod read_usage;
pub mod probe;
pub mod receipts;
pub mod registry;
pub mod replay;
pub mod reply;
pub mod schema;
pub mod screen;
pub mod email;
pub mod team_chat;
pub mod user_computer;

pub use context::{RunSource, RunToolContext, RunToolScope, ToolDeps};
pub use execute::{CallGate, Decision, GatePlan, NoPersonGate, RunToolExecutor};
pub use registry::{Registry, ToolRegistrar};

/// Register every area's tools. Empty until the first
/// tool area lands (ACC-23); the framework itself needs
/// no lines of its own.
pub fn register_areas(registrar: &mut ToolRegistrar, _deps: &ToolDeps) {
    // areas:start
    agent_connections::register(registrar, _deps);
    approval_rules::register(registrar, _deps);
    ask_user::register(registrar, _deps);
    bot_messages::register(registrar, _deps);
    browser::register(registrar, _deps);
    cloud_agents::register(registrar, _deps);
    feedback::register(registrar, _deps);
    files::register(registrar, _deps);
    media::register(registrar, _deps);
    phone_calls::register(registrar, _deps);
    preferences::register(registrar, _deps);
    purchases::register(registrar, _deps);
    read_usage::register(registrar, _deps);
    screen::register(registrar, _deps);
    team_chat::register(registrar, _deps);
    email::register(registrar, _deps);
    user_computer::register(registrar, _deps);
    // areas:end
    let _ = registrar;
}
