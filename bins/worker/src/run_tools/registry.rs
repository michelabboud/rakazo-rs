//! The per-run tool registry (TOOL-1 T1-1 to T1-4): built-in
//! registrations in order, then per-run sources. A static
//! name registered twice is a start-up error; a source tool
//! whose name equals a built-in is dropped and logged by
//! name. `offer` decides per run what the model is told.

use std::borrow::Cow;
use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use rakazo_adapters::agent_runtime::ConnectorTool;
use rakazo_adapters::types::BoxFuture;
use serde_json::Value;

use super::context::{RunToolContext, ToolDeps};
use super::reply::{PrepareFn, RecoverFn, ToolError, ToolHandler};

/// Whether a call writes an effect row: read-only tools that
/// need no decision write none; every other call writes one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolAccess {
    ReadOnly,
    Effect,
}

/// Parallel calls of one response run at the same time;
/// a Sequential call waits for the calls before it and
/// blocks the calls after it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolOrder {
    Parallel,
    Sequential,
}

/// Deferred tools sit behind `find_tool` (TOOL-4 moves them).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolListing {
    Listed,
    Deferred,
}

/// What a run is told about one tool.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Offer {
    Offered,
    Hidden,
    /// The text is what the model reads as the reason.
    Unavailable(String),
}

pub type OfferFn = Arc<dyn Fn(&RunToolContext) -> Offer + Send + Sync>;

/// One registered tool.
pub struct ToolSpec {
    pub name: Cow<'static, str>,
    pub description: String,
    /// JSON Schema object, as the model receives it.
    pub input_schema: Value,
    pub access: ToolAccess,
    pub order: ToolOrder,
    pub listing: ToolListing,
    /// Connector tools only (the connector route JSON).
    pub route: Option<Value>,
    pub offer: OfferFn,
    pub prepare: Option<PrepareFn>,
    pub recover: Option<RecoverFn>,
    pub handler: ToolHandler,
}

impl ToolSpec {
    /// A listed, effect, parallel tool offered in every run.
    pub fn effect(name: &'static str, description: impl Into<String>, handler: ToolHandler) -> Self {
        Self {
            name: Cow::Borrowed(name),
            description: description.into(),
            input_schema: Value::Object(Default::default()),
            access: ToolAccess::Effect,
            order: ToolOrder::Parallel,
            listing: ToolListing::Listed,
            route: None,
            offer: Arc::new(|_| Offer::Offered),
            prepare: None,
            recover: None,
            handler,
        }
    }

    /// A listed, read-only, parallel tool offered in every run.
    pub fn read_only(name: &'static str, description: impl Into<String>, handler: ToolHandler) -> Self {
        let mut spec = Self::effect(name, description, handler);
        spec.access = ToolAccess::ReadOnly;
        spec
    }
}

/// Tools only known per run (connected services), loaded
/// once when the turn starts.
pub trait RunToolSource: Send + Sync {
    fn load(
        &self,
        ctx: Arc<RunToolContext>,
    ) -> BoxFuture<'static, Result<Vec<ToolSpec>, ToolError>>;
}

/// Collects static registrations and sources. One
/// `register` fn per area adds its line here (see mod.rs).
#[derive(Default)]
pub struct ToolRegistrar {
    specs: Vec<ToolSpec>,
    sources: Vec<Arc<dyn RunToolSource>>,
}

impl ToolRegistrar {
    pub fn tool(&mut self, spec: ToolSpec) {
        self.specs.push(spec);
    }

    pub fn source(&mut self, source: Arc<dyn RunToolSource>) {
        self.sources.push(source);
    }

    pub fn into_parts(self) -> (Vec<ToolSpec>, Vec<Arc<dyn RunToolSource>>) {
        (self.specs, self.sources)
    }
}

/// One area's registrations: the only thing an area adds,
/// plus one line in `register_areas`.
pub type RegisterFn = fn(&mut ToolRegistrar, &ToolDeps);

/// The registry built for one run: specs in model order,
/// the offered set, and why the rest is unavailable.
pub struct Registry {
    specs: Vec<ToolSpec>,
    pub offered: BTreeSet<String>,
    pub unavailable_reasons: HashMap<String, String>,
}

impl Registry {
    /// Build the per-run registry: built-ins in registration
    /// order, then source tools (a name collision with a
    /// built-in drops the source tool, logged by name). A
    /// static name registered twice is a start-up error.
    pub async fn build(
        registrar: ToolRegistrar,
        ctx: Arc<RunToolContext>,
    ) -> Result<Registry, String> {
        let (mut specs, sources) = registrar.into_parts();
        let mut seen: BTreeSet<String> = BTreeSet::new();
        for spec in &specs {
            if !seen.insert(spec.name.to_string()) {
                return Err(format!("tool registered twice: {}", spec.name));
            }
        }
        for source in sources {
            let loaded = source
                .load(Arc::clone(&ctx))
                .await
                .map_err(|error| format!("tool source failed to load: {error}"))?;
            for spec in loaded {
                if seen.contains(spec.name.as_ref()) {
                    tracing::warn!(tool = %spec.name, "source tool dropped: name already registered");
                    continue;
                }
                seen.insert(spec.name.to_string());
                specs.push(spec);
            }
        }
        let mut offered = BTreeSet::new();
        let mut unavailable_reasons = HashMap::new();
        for spec in &specs {
            match (spec.offer)(&ctx) {
                Offer::Offered => {
                    offered.insert(spec.name.to_string());
                }
                Offer::Hidden => {}
                Offer::Unavailable(reason) => {
                    unavailable_reasons.insert(spec.name.to_string(), reason);
                }
            }
        }
        Ok(Registry {
            specs,
            offered,
            unavailable_reasons,
        })
    }

    pub fn spec(&self, name: &str) -> Option<&ToolSpec> {
        self.specs.iter().find(|spec| spec.name == name)
    }

    pub fn is_offered(&self, name: &str) -> bool {
        self.offered.contains(name)
    }

    /// The catalog the model sees: offered, listed tools in
    /// registration order.
    pub fn catalog(&self) -> Vec<ConnectorTool> {
        self.specs
            .iter()
            .filter(|spec| spec.listing == ToolListing::Listed && self.offered.contains(spec.name.as_ref()))
            .map(|spec| ConnectorTool {
                name: spec.name.to_string(),
                previous_name: None,
                description: spec.description.clone(),
                input_schema: spec.input_schema.clone(),
                read_only: Some(spec.access == ToolAccess::ReadOnly),
                label: None,
            })
            .collect()
    }

    pub fn specs(&self) -> &[ToolSpec] {
        &self.specs
    }
}

/// The refusal text for a call whose name is not offered
/// (T1-4): the unavailable reason when one exists.
pub fn not_offered_text(registry: &Registry, name: &str) -> String {
    registry
        .unavailable_reasons
        .get(name)
        .cloned()
        .unwrap_or_else(|| format!("{name} is not available in this run."))
}
