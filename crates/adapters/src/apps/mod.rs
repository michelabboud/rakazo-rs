//! App integrations (CON-10): the connector trait and
//! registry every provider answers through, the saved
//! provider credentials settings, account-scoped tool
//! naming, and the recording fake for tests. TS
//! `packages/adapter-kit/src/interfaces.ts` the connector
//! surface, `packages/adapters/src/integrations/`.

pub mod accounts;
pub mod cleanup;
pub mod reconcile;
pub mod health;
pub mod directory;
pub mod scope;
pub mod fake;
pub mod identity;
pub mod provider;
pub mod composio;
pub mod registry;
pub mod settings;

pub use provider::{
    AccountIdentity, AccountIdentityLookup, AccountRef, AppConnector, AppContext, AppError,
    BeginOutcome, BeginRequest, BeginSignInResult,
    CancelSignal, CatalogItem, ConnectedAccount, ConnectorApp, ConnectorCallSpec, ConnectorEvent,
    ConnectorRoute, ConnectorStream, ConnectorTraits, OutgoingDraft, PreparedConnector,
    PreparedRecheck, ToolBatch, ToolSpec,
};
pub use registry::{DEFAULT_CONNECTOR_ID, ProviderRegistry, collect_stream};
pub use settings::{
    ConnectorFactory, IntegrationProviderSettings, NOT_SET_UP, prepare_managed_for_transaction,
};
