//! The recording fake connector (CON-10): scripted
//! replies per method and a call log, so registry and
//! settings tests need no provider. TS
//! `connector-registry.test.ts`'s fakes, in Rust shape.

use std::sync::{Arc, Mutex};

use std::collections::HashMap;

use super::provider::{
    AccountIdentity, AccountIdentityLookup, AccountRef, AppConnector, AppContext, AppError,
    BeginOutcome, BeginRequest, BeginSignInResult, CatalogItem, ConnectedAccount,
    ConnectorCallSpec, ConnectorEvent, ConnectorStream, ConnectorTraits, ToolSpec,
};

/// A connector with recorded calls and scripted replies.
#[derive(Clone)]
pub struct FakeConnector {
    pub id: String,
    pub traits: ConnectorTraits,
    pub calls: Arc<Mutex<Vec<String>>>,
    pub catalog_items: Vec<CatalogItem>,
    pub catalog_error: Option<AppError>,
    pub tools: Vec<ToolSpec>,
    pub stream_events: Vec<Result<ConnectorEvent, AppError>>,
    pub begin_outcome: Option<BeginOutcome>,
    pub begin_error: Option<AppError>,
    pub identity: Option<AccountIdentity>,
    pub resolved_call: Option<(ConnectorCallSpec, ToolSpec)>,
    pub external_ids: Vec<String>,
    pub refs: Vec<AccountRef>,
    /// Scripted failure for `revoke_ref` (CON-12).
    pub revoke_error: Option<AppError>,
    /// Scripted failure for `cancel_authorization_ref`.
    pub cancel_error: Option<AppError>,
    /// Scripted resolve outcome for a ref (CON-12 D2).
    pub resolved_account_id: Option<Option<String>>,
    /// Scripted failure for `resolve_account_id_for_ref`.
    pub resolve_error: Option<AppError>,
    /// Scripted failure for `revoke_unreferenced_for`.
    pub unreferenced_error: Option<AppError>,
    /// Scripted account ids before sign-in (CON-12 H3);
    /// `None` means the connector does not list them.
    pub before_sign_in_accounts: Option<Vec<String>>,
    /// Scripted failure for listing accounts.
    pub before_sign_in_error: Option<AppError>,
    /// Scripted legacy hosted-link lifetime (ms).
    pub legacy_lifetime_ms: Option<u64>,
    /// Scripted `begin_sign_in` result (CON-11).
    pub begin_sign_in_result: Option<BeginSignInResult>,
    /// Scripted `begin_sign_in` failure.
    pub begin_sign_in_error: Option<AppError>,
    /// Scripted `complete_sign_in` failure.
    pub complete_error: Option<AppError>,
    /// Scripted resolve outcomes by ref (CON-11 C8); an
    /// unscripted ref resolves to itself unless excluded.
    pub resolve_script: HashMap<String, Option<String>>,
    /// Scripted resolve outcome for a null ref.
    pub resolve_for_null: Option<Option<String>>,
    /// Whether `connection_ready` answers true.
    pub ready_result: bool,
    /// Scripted person identities by account ref (D1).
    pub identity_by_ref: HashMap<String, String>,
    /// Scripted identity lookup failure.
    pub identity_error: Option<AppError>,
    /// Scripted signed-in refs (O4); `None` = cannot say.
    pub connected_refs: Option<Vec<String>>,
    /// Scripted dead refs (O4).
    pub reconnect_refs: Vec<String>,
}

impl FakeConnector {
    pub fn new(id: &str) -> Self {
        Self {
            id: id.to_string(),
            traits: ConnectorTraits {
                catalog: true,
                begin: true,
                discover: true,
                app_tools: true,
                execute: true,
                identity: true,
                ..Default::default()
            },
            calls: Arc::new(Mutex::new(Vec::new())),
            catalog_items: Vec::new(),
            catalog_error: None,
            tools: Vec::new(),
            stream_events: vec![Ok(ConnectorEvent::Result {
                data: serde_json::json!({ "ok": true }),
            })],
            begin_outcome: None,
            begin_error: None,
            identity: None,
            resolved_call: None,
            external_ids: Vec::new(),
            refs: Vec::new(),
            revoke_error: None,
            cancel_error: None,
            resolved_account_id: None,
            resolve_error: None,
            unreferenced_error: None,
            before_sign_in_accounts: None,
            before_sign_in_error: None,
            legacy_lifetime_ms: None,
            begin_sign_in_result: None,
            begin_sign_in_error: None,
            complete_error: None,
            resolve_script: HashMap::new(),
            resolve_for_null: None,
            ready_result: true,
            identity_by_ref: HashMap::new(),
            identity_error: None,
            connected_refs: None,
            reconnect_refs: Vec::new(),
        }
    }

    pub fn calls(&self) -> Vec<String> {
        self.calls.lock().expect("call log lock").clone()
    }

    fn record(&self, method: &str) {
        self.calls.lock().expect("call log lock").push(method.to_string());
    }

    pub fn tool(name: &str) -> ToolSpec {
        ToolSpec {
            name: name.to_string(),
            previous_name: None,
            description: format!("Does {name}"),
            input_schema: serde_json::json!({ "type": "object", "properties": {} }),
            outgoing_draft: None,
            read_only: Some(true),
            tool_discovery: false,
            explicit_approval: false,
            batch: None,
            label: None,
            route: None,
            app_resource_uri: None,
        }
    }
}

#[async_trait::async_trait]
impl AppConnector for FakeConnector {
    fn connector_id(&self) -> &str {
        &self.id
    }

    fn traits(&self) -> ConnectorTraits {
        self.traits
    }

    async fn catalog(&self, _context: &AppContext) -> Result<Vec<CatalogItem>, AppError> {
        self.record("catalog");
        if let Some(error) = &self.catalog_error {
            return Err(error.clone());
        }
        Ok(self.catalog_items.clone())
    }

    async fn list_app_tools(
        &self,
        _context: &AppContext,
        _account_slug: &str,
    ) -> Result<Vec<ToolSpec>, AppError> {
        self.record("listAppTools");
        Ok(self.tools.clone())
    }

    async fn discover_tools(&self, _context: &AppContext) -> Result<Vec<ToolSpec>, AppError> {
        self.record("discoverTools");
        Ok(self.tools.clone())
    }

    async fn resolve_call(
        &self,
        _context: &AppContext,
        call: &ConnectorCallSpec,
    ) -> Result<Option<(ConnectorCallSpec, ToolSpec)>, AppError> {
        self.record(&format!("resolveCall:{}", call.tool));
        Ok(self.resolved_call.clone())
    }

    async fn execute(
        &self,
        context: &AppContext,
        call: &ConnectorCallSpec,
    ) -> Result<ConnectorStream, AppError> {
        self.record(&format!(
            "execute:{}:{}",
            call.tool,
            context.connected_accounts.len()
        ));
        let items: Vec<Result<ConnectorEvent, AppError>> = self.stream_events.clone();
        Ok(Box::pin(futures_util::stream::iter(items)))
    }

    async fn connected_external_ids(&self, _context: &AppContext) -> Result<Vec<String>, AppError> {
        self.record("connectedExternalIds");
        Ok(self.external_ids.clone())
    }

    async fn connected_refs(&self, _context: &AppContext) -> Result<Vec<AccountRef>, AppError> {
        self.record("connectedRefs");
        Ok(self.refs.clone())
    }

    async fn begin(
        &self,
        _context: &AppContext,
        request: &BeginRequest,
    ) -> Result<BeginOutcome, AppError> {
        self.record(&format!("begin:{}", request.connector));
        if let Some(error) = &self.begin_error {
            return Err(error.clone());
        }
        Ok(self
            .begin_outcome
            .clone()
            .unwrap_or(BeginOutcome::Redirect {
                url: format!("https://{}.example.test/sign-in", self.id),
            }))
    }

    async fn account_identity(
        &self,
        _context: &AppContext,
        _account: &ConnectedAccount,
    ) -> Result<Option<AccountIdentity>, AppError> {
        self.record("accountIdentity");
        Ok(self.identity.clone())
    }

    async fn revoke(&self, _context: &AppContext, _account: &ConnectedAccount) -> Result<(), AppError> {
        self.record("revoke");
        Ok(())
    }

    fn legacy_sign_in_lifetime_ms(&self) -> Option<u64> {
        self.legacy_lifetime_ms
    }

    async fn revoke_ref(
        &self,
        _context: &AppContext,
        provider: &str,
        reference: &str,
    ) -> Result<(), AppError> {
        self.record(&format!("revokeRef:{provider}:{reference}"));
        match &self.revoke_error {
            Some(error) => Err(error.clone()),
            None => Ok(()),
        }
    }

    async fn cancel_authorization_ref(
        &self,
        _context: &AppContext,
        _provider: &str,
        reference: &str,
    ) -> Result<(), AppError> {
        self.record(&format!("cancelAuthorization:{reference}"));
        match &self.cancel_error {
            Some(error) => Err(error.clone()),
            None => Ok(()),
        }
    }

    async fn resolve_account_id_for_ref(
        &self,
        _context: &AppContext,
        _provider: &str,
        reference: &str,
    ) -> Result<Option<String>, AppError> {
        self.record(&format!("resolveAccount:{reference}"));
        if let Some(error) = &self.resolve_error {
            return Err(error.clone());
        }
        Ok(self.resolved_account_id.clone().unwrap_or_else(|| Some(reference.to_string())))
    }

    async fn revoke_unreferenced_for(
        &self,
        _context: &AppContext,
        provider: &str,
        keep_ids: &[String],
    ) -> Result<(), AppError> {
        self.record(&format!(
            "revokeUnreferenced:{provider}:{}",
            keep_ids.join(",")
        ));
        match &self.unreferenced_error {
            Some(error) => Err(error.clone()),
            None => Ok(()),
        }
    }

    async fn list_account_ids_before_sign_in(
        &self,
        _context: &AppContext,
        provider: &str,
    ) -> Result<Option<Vec<String>>, AppError> {
        self.record(&format!("listAccountsBeforeSignIn:{provider}"));
        if let Some(error) = &self.before_sign_in_error {
            return Err(error.clone());
        }
        Ok(self.before_sign_in_accounts.clone())
    }

    async fn complete(&self, _context: &AppContext, _account: &ConnectedAccount) -> Result<(), AppError> {
        self.record("complete");
        Ok(())
    }

    async fn end_run(&self, _context: &AppContext) -> Result<(), AppError> {
        self.record("endRun");
        Ok(())
    }

    async fn begin_sign_in(
        &self,
        _context: &AppContext,
        provider: &str,
        redirect_url: &str,
    ) -> Result<BeginSignInResult, AppError> {
        self.record(&format!("beginSignIn:{provider}:{redirect_url}"));
        if let Some(error) = &self.begin_sign_in_error {
            return Err(error.clone());
        }
        Ok(self.begin_sign_in_result.clone().unwrap_or_else(|| BeginSignInResult {
            state: provider.to_string(),
            authorization_url: Some(format!(
                "https://{}.example.test/sign-in",
                self.id
            )),
            ..Default::default()
        }))
    }

    async fn complete_sign_in(
        &self,
        _context: &AppContext,
        _provider: &str,
        state: &str,
        code: Option<&str>,
    ) -> Result<(), AppError> {
        self.record(&format!("completeSignIn:{state}:{}", code.unwrap_or("-")));
        match &self.complete_error {
            Some(error) => Err(error.clone()),
            None => Ok(()),
        }
    }

    async fn connection_ready(
        &self,
        _context: &AppContext,
        account: &ConnectedAccount,
    ) -> Result<bool, AppError> {
        self.record(&format!("connectionReady:{}", account.external_id));
        Ok(self.ready_result)
    }

    async fn resolve_account_id_excluding(
        &self,
        _context: &AppContext,
        _provider: &str,
        reference: Option<&str>,
        exclude_ids: &[String],
    ) -> Result<Option<String>, AppError> {
        self.record(&format!(
            "resolve:{}:excl={}",
            reference.unwrap_or("-"),
            exclude_ids.join(",")
        ));
        if let Some(error) = &self.resolve_error {
            return Err(error.clone());
        }
        match reference {
            // A slug ref means "the account": the provider
            // resolves it like a missing ref (CON-11 C8).
            None => Ok(self.resolve_for_null.clone().unwrap_or(None)),
            Some(reference) if reference == _provider => {
                Ok(self.resolve_for_null.clone().unwrap_or(None))
            }
            Some(reference) => match self.resolve_script.get(reference) {
                Some(scripted) => Ok(scripted.clone()),
                None => {
                    if exclude_ids.iter().any(|excluded| excluded == reference) {
                        Ok(None)
                    } else {
                        Ok(Some(reference.to_string()))
                    }
                }
            },
        }
    }

    async fn prepare_account_identity_lookup(
        &self,
        _context: &AppContext,
        _provider: &str,
    ) -> Result<Option<AccountIdentityLookup>, AppError> {
        self.record("prepareIdentityLookup");
        if !self.traits.identity_lookup {
            return Ok(None);
        }
        let by_ref = self.identity_by_ref.clone();
        let error = self.identity_error.clone();
        Ok(Some(Arc::new(move |reference: String| {
            let by_ref = by_ref.clone();
            let error = error.clone();
            Box::pin(async move {
                if let Some(error) = error {
                    return Err(error);
                }
                Ok(by_ref.get(&reference).cloned())
            })
        })))
    }

    async fn connected_account_identity(
        &self,
        _context: &AppContext,
        _provider: &str,
        reference: &str,
    ) -> Result<Option<String>, AppError> {
        self.record(&format!("accountIdentityFor:{reference}"));
        if let Some(error) = &self.identity_error {
            return Err(error.clone());
        }
        Ok(self.identity_by_ref.get(reference).cloned())
    }

    async fn list_connected_refs(
        &self,
        _context: &AppContext,
    ) -> Result<Option<Vec<String>>, AppError> {
        self.record("listConnectedRefs");
        Ok(self.connected_refs.clone())
    }

    async fn list_reconnect_refs(
        &self,
        _context: &AppContext,
    ) -> Result<Vec<String>, AppError> {
        self.record("listReconnectRefs");
        Ok(self.reconnect_refs.clone())
    }
}
