//! Client lookup by Client ID Metadata Document (CON-31): routing
//! (U1–U5), the bounded conditional fetch applied (F1/F2), joining
//! and starting fetches (F6), and saving or refreshing the document
//! client (D1–D4). The cache and permits live in
//! `client_document_cache`; document validation in `client_document`.

use std::time::Duration;

use chrono::{DateTime, Utc};
use serde_json::Value;
use url::Url;

use rakazo_auth::mcp_oauth::MCP_SCOPES;
use rakazo_db::mcp_oauth_clients::{DocumentRefresh, NewOAuthClient, OAuthClientRow};

use super::client_document::{
    CimDocument, is_cimd_candidate, validate_cimd_metadata, validate_client_id_url,
};
use super::client_document_fetch::{DocumentResponse, FetchProblem};
use super::client_document_cache::{
    CacheEntry, FetchFailure, FetchOutcome, FetchedDocument, headers_from_pairs, now_ms,
};
use super::error::OAuthFailure;
use super::keys::validate_public_jwks;
use super::redirect_uri::{
    ApplicationType, is_public_routable_host, validate_client_redirect_uri,
    validate_post_logout_uri,
};
use super::McpOAuth;

const MAX_DOCUMENT_BYTES: usize = 5120;
const FETCH_JOIN_WAIT: Duration = Duration::from_secs(10);
const SUPPORTED_GRANTS: [&str; 2] = ["authorization_code", "refresh_token"];
const SUPPORTED_AUTH_METHODS: [&str; 4] = [
    "none",
    "client_secret_basic",
    "client_secret_post",
    "private_key_jwt",
];
const CIMD_DISCOVERY_ID: &str = "cimd";

/// The routing result for one presented client id.
pub enum ClientLookup {
    Found(Box<OAuthClientRow>),
    /// No client answers for this id (U1–U4): the caller fails as
    /// the library does at each site (CON-30/32 shape the errors).
    Missing,
}

fn icm(description: impl Into<String>) -> OAuthFailure {
    OAuthFailure::invalid_client(description)
}

fn both_scopes() -> Vec<String> {
    MCP_SCOPES.iter().map(|scope| scope.to_string()).collect()
}

fn content_type_is_json(value: &str) -> bool {
    // /^application\/(?:[-\w.]+\+)?json\s*(?:;|$)/i
    let lowered = value.to_ascii_lowercase();
    let Some(rest) = lowered.strip_prefix("application/") else {
        return false;
    };
    let rest = if let Some(plus) = rest.find('+') {
        let suffix = &rest[..plus];
        if suffix.is_empty()
            || !suffix
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'.' || byte == b'_')
        {
            return false;
        }
        &rest[plus + 1..]
    } else {
        rest
    };
    let Some(tail) = rest.strip_prefix("json") else {
        return false;
    };
    let tail = tail.trim_start_matches([' ', '\t', '\n', '\r', '\x0c']);
    tail.is_empty() || tail.starts_with(';')
}

fn declared_content_length(response: &DocumentResponse) -> Option<i64> {
    let text = response.header("content-length")?;
    text.trim().parse::<i64>().ok()
}

impl McpOAuth {
    /// U1–U5: resolve one client id to its row, following Client ID
    /// Metadata Documents when the id is one.
    pub async fn client(&self, client_id: &str) -> Result<ClientLookup, OAuthFailure> {
        if client_id.is_empty()
            || !client_id.bytes().all(|byte| (0x20..=0x7e).contains(&byte))
        {
            return Ok(ClientLookup::Missing);
        }
        let row = rakazo_db::mcp_oauth_clients::find_client(&self.pool, client_id)
            .await
            .map_err(OAuthFailure::from)?;
        match row {
            Some(row) if row.client_discovery_id.is_none() => {
                Ok(ClientLookup::Found(Box::new(row)))
            }
            Some(row) => {
                if row.client_discovery_id.as_deref() != Some(CIMD_DISCOVERY_ID)
                    || !is_cimd_candidate(client_id)
                {
                    return Ok(ClientLookup::Missing);
                }
                Ok(ClientLookup::Found(Box::new(
                    self.resolve_document(client_id, Some(row)).await?,
                )))
            }
            None => {
                if !is_cimd_candidate(client_id) {
                    return Ok(ClientLookup::Missing);
                }
                Ok(ClientLookup::Found(Box::new(
                    self.resolve_document(client_id, None).await?,
                )))
            }
        }
    }

    async fn resolve_document(
        &self,
        client_id: &str,
        existing: Option<OAuthClientRow>,
    ) -> Result<OAuthClientRow, OAuthFailure> {
        let existing = existing;
        let mut resolving_again = false;
        loop {
            if let Some(entry) = self.cache.read(client_id)
                && entry.is_fresh(now_ms())
            {
                    if let Some(row) = &existing
                        && entry.saved
                        && !resolving_again
                    {
                        return Ok(row.clone());
                    }
                    return self.persist_cached(client_id, &entry, existing.as_ref()).await;
            }
            if let Some(flight) = self.cache.join_in_flight(client_id) {
                let mut receiver = flight.subscribe();
                let _ = tokio::time::timeout(
                    FETCH_JOIN_WAIT,
                    receiver.wait_for(|value| value.is_some()),
                )
                .await;
                match flight.outcome() {
                    Some(FetchOutcome::Fetched(fetched)) => {
                        return self
                            .persist_fetched(client_id, &fetched, existing.as_ref())
                            .await;
                    }
                    Some(FetchOutcome::Failed(failure)) => {
                        return Err(failure.to_oauth_failure());
                    }
                    None => {
                        self.cache.retire_in_flight(client_id, &flight);
                        resolving_again = true;
                        continue;
                    }
                }
            }
            return self.start_fetch(client_id, &existing).await;
        }
    }

    async fn persist_cached(
        &self,
        client_id: &str,
        entry: &CacheEntry,
        existing: Option<&OAuthClientRow>,
    ) -> Result<OAuthClientRow, OAuthFailure> {
        let (document, _) = validate_cimd_metadata(client_id, &entry.metadata)
            .map_err(icm)?;
        let fetched = FetchedDocument {
            metadata: entry.metadata.clone(),
            document,
            next_entry: Some(entry.clone()),
        };
        match self.save_document(client_id, &fetched.document, existing).await {
            Ok(row) => {
                self.cache.mark_saved(client_id);
                Ok(row)
            }
            Err(failure) => {
                self.cache.delete_entry(client_id);
                Err(failure)
            }
        }
    }

    async fn persist_fetched(
        &self,
        client_id: &str,
        fetched: &FetchedDocument,
        existing: Option<&OAuthClientRow>,
    ) -> Result<OAuthClientRow, OAuthFailure> {
        match self.save_document(client_id, &fetched.document, existing).await {
            Ok(row) => {
                self.cache.mark_saved(client_id);
                Ok(row)
            }
            Err(failure) => {
                self.cache.delete_entry(client_id);
                self.cache.settle_mark(
                    client_id,
                    &FetchOutcome::Failed(FetchFailure {
                        status: failure.status,
                        error: "invalid_client",
                        description: failure.description.clone().unwrap_or_default(),
                        restore_mark: false,
                    }),
                    None,
                    now_ms(),
                );
                Err(failure)
            }
        }
    }

    async fn start_fetch(
        &self,
        client_id: &str,
        existing: &Option<OAuthClientRow>,
    ) -> Result<OAuthClientRow, OAuthFailure> {
        let origin = Url::parse(client_id)
            .map(|url| url.origin().ascii_serialization())
            .unwrap_or_default();
        let (permit, previous_start) =
            self.cache.acquire_permit(client_id, &origin, now_ms())?;
        let cached = self.cache.read(client_id);
        let flight = self.cache.begin_in_flight(client_id, now_ms());
        let outcome = self.fetch_document(client_id, cached.as_ref()).await;
        let discarded = flight.is_retired();
        if !discarded {
            if let FetchOutcome::Fetched(fetched) = &outcome {
                self.cache.store(client_id, fetched.next_entry.clone());
            }
            self.cache
                .settle_mark(client_id, &outcome, previous_start, now_ms());
        }
        flight.complete(outcome.clone());
        self.cache.end_in_flight(client_id, &flight);
        drop(permit);
        match &outcome {
            FetchOutcome::Fetched(fetched) => {
                match self
                    .save_document(client_id, &fetched.document, existing.as_ref())
                    .await
                {
                    Ok(row) => {
                        self.cache.mark_saved(client_id);
                        Ok(row)
                    }
                    Err(failure) => {
                        self.cache.delete_entry(client_id);
                        self.cache.settle_mark(
                            client_id,
                            &FetchOutcome::Failed(FetchFailure {
                                status: failure.status,
                                error: "invalid_client",
                                description: failure
                                    .description
                                    .clone()
                                    .unwrap_or_default(),
                                restore_mark: false,
                            }),
                            previous_start,
                            now_ms(),
                        );
                        Err(failure)
                    }
                }
            }
            FetchOutcome::Failed(failure) => Err(failure.to_oauth_failure()),
        }
    }

    /// One bounded conditional fetch, applied (F1/F2). Never errors
    /// at the Rust level: every failure is a `FetchOutcome::Failed`
    /// carrying the library's text.
    async fn fetch_document(
        &self,
        client_id: &str,
        cached: Option<&CacheEntry>,
    ) -> FetchOutcome {
        let failed = |status: u16, error: &'static str, description: String| FetchOutcome::Failed(FetchFailure {
            status,
            error,
            description,
            restore_mark: false,
        });
        if let Some(problem) = validate_client_id_url(client_id) {
            return failed(400, "invalid_client", problem.to_string());
        }
        for warning in super::client_document::client_id_url_warnings(client_id) {
            tracing::warn!(client_id, warning, "CIMD client_id URL warning");
        }
        let mut headers: Vec<(String, String)> =
            vec![("accept".to_string(), "application/json".to_string())];
        let mut sent_validators = false;
        if let Some(entry) = cached {
            if let Some(etag) = &entry.etag {
                headers.push(("if-none-match".to_string(), etag.clone()));
                sent_validators = true;
            }
            if let Some(last_modified) = &entry.last_modified {
                headers.push(("if-modified-since".to_string(), last_modified.clone()));
                sent_validators = true;
            }
        }
        let response = match self
            .fetcher
            .get(client_id, &headers, MAX_DOCUMENT_BYTES)
            .await
        {
            Ok(response) => response,
            Err(FetchProblem::TimedOut) => {
                return failed(
                    400,
                    "invalid_client",
                    "Metadata document fetch timed out".to_string(),
                );
            }
            Err(FetchProblem::Busy) => {
                return FetchOutcome::Failed(FetchFailure {
                    status: 429,
                    error: "temporarily_unavailable",
                    description: "metadata DNS lookup capacity exceeded".to_string(),
                    restore_mark: true,
                });
            }
            Err(FetchProblem::Failed) => {
                return failed(
                    400,
                    "invalid_client",
                    "Failed to fetch metadata document (network error or redirect blocked)"
                        .to_string(),
                );
            }
        };
        if response.status == 304 {
            if !sent_validators {
                return failed(
                    400,
                    "invalid_client",
                    "Metadata document returned 304 without a conditional validator"
                        .to_string(),
                );
            }
            let Some(cached_entry) = cached else {
                return failed(
                    400,
                    "invalid_client",
                    "Metadata document returned 304 without a validated cached document"
                        .to_string(),
                );
            };
            let merged = cached_entry
                .headers
                .merged_with(&headers_from_pairs(&response.headers));
            let entry = CacheEntry {
                metadata: cached_entry.metadata.clone(),
                expires_at_ms: merged.compute_expires_at(now_ms()),
                etag: merged.etag.clone(),
                last_modified: merged.last_modified.clone(),
                headers: merged,
                saved: cached_entry.saved,
            };
            let (document, _) = match validate_cimd_metadata(client_id, &cached_entry.metadata) {
                Ok(pair) => pair,
                Err(text) => return failed(400, "invalid_client", text),
            };
            return FetchOutcome::Fetched(Box::new(FetchedDocument {
                metadata: cached_entry.metadata.clone(),
                document,
                next_entry: Some(entry),
            }));
        }
        if response.status != 200 {
            return failed(
                400,
                "invalid_client",
                format!("Metadata document fetch returned HTTP {}", response.status),
            );
        }
        let content_type = response.header("content-type").unwrap_or_default();
        if !content_type_is_json(&content_type) {
            let shown = if content_type.is_empty() {
                "(none)".to_string()
            } else {
                content_type
            };
            return failed(
                400,
                "invalid_client",
                format!(
                    "Metadata document has unacceptable Content-Type \"{shown}\": \
                     expected application/json (RFC 8414 §3.1)"
                ),
            );
        }
        if declared_content_length(&response)
            .is_some_and(|length| length as usize > MAX_DOCUMENT_BYTES)
        {
            return failed(
                400,
                "invalid_client",
                format!("Metadata document exceeds the {MAX_DOCUMENT_BYTES}-byte limit"),
            );
        }
        if response.truncated || response.body.len() > MAX_DOCUMENT_BYTES {
            return failed(
                400,
                "invalid_client",
                format!("Metadata document exceeds the {MAX_DOCUMENT_BYTES}-byte limit"),
            );
        }
        let raw: Value = match serde_json::from_slice(&response.body) {
            Ok(value) => value,
            Err(_) => {
                return failed(
                    400,
                    "invalid_client",
                    "Metadata document is not valid JSON".to_string(),
                );
            }
        };
        let (document, warnings) = match validate_cimd_metadata(client_id, &raw) {
            Ok(pair) => pair,
            Err(text) => return failed(400, "invalid_client", text),
        };
        for warning in warnings {
            tracing::warn!(client_id, warning, "CIMD client_id URL warning");
        }
        let headers = headers_from_pairs(&response.headers);
        let next_entry = headers.is_cacheable().then(|| CacheEntry {
            metadata: raw.clone(),
            expires_at_ms: headers.compute_expires_at(now_ms()),
            etag: headers.etag.clone(),
            last_modified: headers.last_modified.clone(),
            headers: headers.clone(),
            saved: false,
        });
        FetchOutcome::Fetched(Box::new(FetchedDocument {
            metadata: raw,
            document,
            next_entry,
        }))
    }

    fn is_trusted_origin(&self, uri: &Url) -> bool {
        let origin = uri.origin().ascii_serialization();
        if origin == self.config.issuer {
            return true;
        }
        Url::parse(&self.config.resource)
            .is_ok_and(|resource| resource.origin().ascii_serialization() == origin)
    }

    /// D1–D4: save a validated document as the client row, or
    /// refresh it when one already exists.
    async fn save_document(
        &self,
        client_id: &str,
        doc: &CimDocument,
        existing: Option<&OAuthClientRow>,
    ) -> Result<OAuthClientRow, OAuthFailure> {
        if doc.backchannel_logout_uri.is_some() || doc.backchannel_logout_session_required.is_some() {
            return Err(icm(
                "Client ID Metadata Documents cannot register a back-channel logout target",
            ));
        }
        let method = doc.token_endpoint_auth_method.clone();
        if !SUPPORTED_AUTH_METHODS.contains(&method.as_str()) {
            return Err(icm(format!(
                "unsupported token_endpoint_auth_method {method}"
            )));
        }
        let grants = doc
            .grant_types
            .clone()
            .unwrap_or_else(|| vec!["authorization_code".to_string()]);
        if !grants
            .iter()
            .any(|grant| SUPPORTED_GRANTS.contains(&grant.as_str()))
        {
            return Err(icm(format!(
                "no mutually supported grant_type among {}",
                grants.join(", ")
            )));
        }
        let redirect_uris = doc.redirect_uris.clone().unwrap_or_default();
        if grants.iter().any(|grant| grant == "authorization_code") && redirect_uris.is_empty() {
            return Err(OAuthFailure::bad_request(
                "invalid_redirect_uri",
                "Redirect URIs are required for authorization_code and implicit grant types",
            ));
        }
        let application_type = match doc.application_type.as_deref() {
            Some("web") => ApplicationType::Web,
            _ => ApplicationType::Native,
        };
        for uri in &redirect_uris {
            validate_client_redirect_uri(uri, application_type)
                .map_err(|text| OAuthFailure::bad_request("invalid_redirect_uri", text))?;
        }
        for uri in doc.post_logout_redirect_uris.as_deref().unwrap_or(&[]) {
            validate_post_logout_uri(uri)
                .map_err(|text| OAuthFailure::bad_request("invalid_redirect_uri", text))?;
        }
        let response_types: Option<Vec<String>> = doc.response_types.clone().or_else(|| {
            grants
                .iter()
                .any(|grant| grant == "authorization_code")
                .then(|| vec!["code".to_string()])
        });
        let has_code_response = response_types
            .as_deref()
            .is_some_and(|types| types.iter().any(|kind| kind == "code"));
        if grants.iter().any(|grant| grant == "authorization_code") && !has_code_response {
            return Err(icm(
                "When 'authorization_code' grant type is used, 'code' response type \
                 must be included",
            ));
        }
        if !grants.iter().any(|grant| grant == "authorization_code") && has_code_response {
            return Err(icm(
                "When 'code' response type is used, 'authorization_code' grant type \
                 must be included",
            ));
        }
        if doc.subject_type.as_deref() == Some("pairwise") {
            return Err(icm("pairwise subject_type requires server pairwiseSecret configuration"));
        }
        if let Some(scope) = &doc.scope {
            for requested in scope.split(' ').filter(|scope| !scope.is_empty()) {
                if !MCP_SCOPES.contains(&requested) {
                    return Err(OAuthFailure::bad_request(
                        "invalid_scope",
                        format!("cannot request scope {requested}"),
                    ));
                }
            }
        }
        if doc.jwks.is_some() && doc.jwks_uri.is_some() {
            return Err(icm("jwks and jwks_uri are mutually exclusive"));
        }
        if let Some(jwks_uri) = &doc.jwks_uri {
            let parsed = Url::parse(jwks_uri)
                .map_err(|_| icm("jwks_uri must be a valid URL"))?;
            if parsed.scheme() != "https" {
                return Err(icm("jwks_uri must use HTTPS"));
            }
            if !parsed.username().is_empty()
                || parsed.password().is_some_and(|pass| !pass.is_empty())
            {
                return Err(icm("jwks_uri must not contain credentials"));
            }
            if jwks_uri.contains('#') {
                return Err(icm("jwks_uri must not include a fragment component"));
            }
            if !is_public_routable_host(parsed.host_str().unwrap_or("")) {
                return Err(icm("jwks_uri must not point to a private or reserved address"));
            }
            let same_origin = Url::parse(client_id)
                .is_ok_and(|id| id.origin() == parsed.origin());
            if !same_origin && !self.is_trusted_origin(&parsed) {
                return Err(icm(
                    "jwks_uri must belong to a trusted origin or the Client ID \
                     Metadata Document origin",
                ));
            }
        }
        if let Some(jwks) = &doc.jwks {
            validate_public_jwks(jwks).map_err(|text| icm(text.to_string()))?;
        }
        if method == "private_key_jwt" && doc.jwks.is_none() && doc.jwks_uri.is_none() {
            return Err(icm("private_key_jwt requires either jwks or jwks_uri"));
        }

        let resource_row = self.resource().await?;
        let resource_id = match &resource_row {
            None => {
                return Err(OAuthFailure::bad_request(
                    "invalid_target",
                    format!(
                        "requested resource {} does not exist",
                        self.config.resource
                    ),
                ));
            }
            Some(row) if row.disabled == Some(true) => {
                return Err(OAuthFailure::bad_request(
                    "invalid_target",
                    format!("requested resource {} is disabled", self.config.resource),
                ));
            }
            Some(row) => row.identifier.clone(),
        };

        if existing.is_some() {
            return self.refresh_document(client_id, doc, &method, &grants, &response_types, &resource_id).await;
        }
        let stamp = DateTime::from_timestamp(Utc::now().timestamp(), 0).expect("current time");
        let new_client = NewOAuthClient {
            client_id: client_id.to_string(),
            client_secret: None,
            client_discovery_id: Some(CIMD_DISCOVERY_ID.to_string()),
            subject_type: doc.subject_type.clone(),
            scopes: both_scopes(),
            user_id: None,
            created_at: stamp,
            updated_at: stamp,
            name: doc.client_name.clone(),
            uri: doc.client_uri.clone(),
            icon: doc.logo_uri.clone(),
            contacts: doc.contacts.clone().unwrap_or_default(),
            tos: doc.tos_uri.clone(),
            policy: doc.policy_uri.clone(),
            software_id: doc.software_id.clone(),
            software_version: doc.software_version.clone(),
            software_statement: doc.software_statement.clone(),
            redirect_uris,
            post_logout_redirect_uris: doc.post_logout_redirect_uris.clone().unwrap_or_default(),
            backchannel_logout_uri: None,
            backchannel_logout_session_required: None,
            token_endpoint_auth_method: Some(method.clone()),
            application_type: doc.application_type.clone(),
            jwks: doc.jwks.as_ref().map(|jwks| jwks.to_string()),
            jwks_uri: doc.jwks_uri.clone(),
            grant_types: grants.clone(),
            response_types: response_types.clone().unwrap_or_default(),
            dpop_bound_access_tokens: Some(doc.dpop_bound_access_tokens.unwrap_or(false)),
        };
        match rakazo_db::mcp_oauth_clients::insert_client_with_link(
            &self.pool,
            &new_client,
            Some(&resource_id),
        )
        .await
        {
            Ok(row) => Ok(row),
            Err(rakazo_db::error::DbError::Sqlx(sqlx::Error::Database(database)))
                if database.code().as_deref() == Some("23505") =>
            {
                let current = rakazo_db::mcp_oauth_clients::find_client(&self.pool, client_id)
                    .await
                    .map_err(OAuthFailure::from)?;
                match current {
                    Some(row) if row.client_discovery_id.as_deref() == Some(CIMD_DISCOVERY_ID) => {
                        self.refresh_document(
                            client_id,
                            doc,
                            &method,
                            &grants,
                            &response_types,
                            &resource_id,
                        )
                        .await
                    }
                    _ => Err(icm(
                        "client_id is already owned by a different registration source",
                    )),
                }
            }
            Err(error) => Err(OAuthFailure::from(error)),
        }
    }

    async fn refresh_document(
        &self,
        client_id: &str,
        doc: &CimDocument,
        method: &str,
        grants: &[String],
        response_types: &Option<Vec<String>>,
        resource_id: &str,
    ) -> Result<OAuthClientRow, OAuthFailure> {
        let stamp = DateTime::from_timestamp(Utc::now().timestamp(), 0).expect("current time");
        let refresh = DocumentRefresh {
            scopes: both_scopes(),
            name: doc.client_name.clone(),
            uri: doc.client_uri.clone(),
            icon: doc.logo_uri.clone(),
            contacts: doc.contacts.clone().unwrap_or_default(),
            tos: doc.tos_uri.clone(),
            policy: doc.policy_uri.clone(),
            software_id: doc.software_id.clone(),
            software_version: doc.software_version.clone(),
            software_statement: doc.software_statement.clone(),
            redirect_uris: doc.redirect_uris.clone().unwrap_or_default(),
            post_logout_redirect_uris: doc.post_logout_redirect_uris.clone().unwrap_or_default(),
            token_endpoint_auth_method: method.to_string(),
            application_type: doc.application_type.clone(),
            jwks: doc.jwks.as_ref().map(|jwks| jwks.to_string()),
            jwks_uri: doc.jwks_uri.clone(),
            grant_types: grants.to_vec(),
            response_types: response_types.clone().unwrap_or_default(),
            dpop_bound_access_tokens: doc.dpop_bound_access_tokens,
            subject_type: doc.subject_type.clone().map(Some),
            metadata: doc.metadata_member.clone(),
            updated_at: stamp,
        };
        let refreshed = rakazo_db::mcp_oauth_clients::refresh_client_with_link(
            &self.pool,
            client_id,
            &refresh,
            Some(resource_id),
        )
        .await
        .map_err(OAuthFailure::from)?;
        match refreshed {
            Some(row) => Ok(row),
            None => Err(icm("client no longer exists")),
        }
    }
}
