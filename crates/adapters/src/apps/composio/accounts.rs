//! Connected accounts (A1-A5, B5-B7, I1): id listings,
//! the session's connected toolkits, readiness, waiting,
//! resolution, removal, cancellation, and the Gmail
//! profile identity through the proxy.

use std::collections::HashSet;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::client::{ComposioClient, joined};
use super::directory::collect_pages;
use super::errors::{ApiError, is_stale_account, redact_text};
use super::sessions::SessionCache;
use crate::apps::provider::CancelSignal;

pub const RECONNECT_STATUSES: [&str; 4] = ["EXPIRED", "INACTIVE", "FAILED", "REVOKED"];
const MAX_ACCOUNT_PAGES: u32 = 20;
const WAIT_BUDGET: Duration = Duration::from_secs(20);
const WAIT_POLL: Duration = Duration::from_secs(1);

/// `key(slug)`: trimmed, lower case.
pub fn slug_key(slug: &str) -> String {
    slug.trim().to_lowercase()
}

/// S1: the owner id at the provider — the organization for
/// shared accounts, else the person. Never the space.
pub fn owner_id(user_id: &str, organization_id: Option<&str>) -> String {
    match organization_id {
        Some(org) if !org.is_empty() => format!("organization:{org}"),
        _ => user_id.to_string(),
    }
}

/// One toolkit row of a session (wire shape mapped the way
/// the vendor core maps it).
#[derive(Clone, Debug)]
pub struct SessionToolkit {
    pub slug: String,
    pub name: String,
    pub logo: Option<String>,
    pub no_auth: bool,
    pub connected_account_id: Option<String>,
    pub connected_active: bool,
}

fn required_str(item: &Value, field: &str) -> Result<String, ApiError> {
    item.get(field)
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| ApiError::new(None, format!("provider answer has no {field}")))
}

fn parse_session_toolkit(item: &Value) -> Result<SessionToolkit, ApiError> {
    let no_auth = item
        .get("is_no_auth")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let connected = item.get("connected_account");
    Ok(SessionToolkit {
        slug: required_str(item, "slug")?,
        name: item
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        logo: item
            .pointer("/meta/logo")
            .and_then(Value::as_str)
            .map(str::to_string),
        no_auth,
        connected_account_id: connected
            .and_then(|account| account.get("id"))
            .and_then(Value::as_str)
            .map(str::to_string),
        connected_active: !no_auth
            && connected
                .and_then(|account| account.get("status"))
                .and_then(Value::as_str)
                == Some("ACTIVE"),
    })
}

/// Pages of one session's toolkits (50 at a time; the
/// extra query carries `is_connected` / `search`).
pub async fn session_toolkit_pages(
    client: &ComposioClient,
    session_id: &str,
    extra: &[(&str, &str)],
    max_pages: u32,
    signal: &CancelSignal,
    deadline: Option<Instant>,
) -> Result<Vec<SessionToolkit>, ApiError> {
    let path = format!("/api/v3.1/tool_router/session/{session_id}/toolkits");
    let mut params: Vec<(&str, &str)> = vec![("limit", "50")];
    params.extend_from_slice(extra);
    let items = collect_pages(client, &path, &params, max_pages, signal, deadline).await?;
    items.iter().map(parse_session_toolkit).collect()
}

/// The owner's connected toolkits through its session.
pub async fn connected_toolkits(
    client: &ComposioClient,
    sessions: &SessionCache,
    owner: &str,
    signal: &CancelSignal,
    deadline: Option<Instant>,
) -> Result<Vec<SessionToolkit>, ApiError> {
    let session_id = sessions.session_for(owner, signal, deadline).await?;
    session_toolkit_pages(
        client,
        &session_id,
        &[("is_connected", "true")],
        200,
        signal,
        deadline,
    )
    .await
}

/// A1: account ids of an owner (optionally per toolkit),
/// all pages, at most 20.
pub async fn account_ids(
    client: &ComposioClient,
    owner: &str,
    toolkits: &[String],
    statuses: &[&str],
    signal: &CancelSignal,
    deadline: Option<Instant>,
) -> Result<Vec<String>, ApiError> {
    let mut params: Vec<(String, String)> =
        vec![("user_ids".to_string(), owner.to_string())];
    if !toolkits.is_empty() {
        params.push(("toolkit_slugs".to_string(), joined(toolkits)));
    }
    params.push((
        "statuses".to_string(),
        joined(&statuses.iter().map(|s| s.to_string()).collect::<Vec<_>>()),
    ));
    let query_refs: Vec<(&str, &str)> =
        params.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    let items = collect_pages(
        client,
        "/api/v3.1/connected_accounts",
        &query_refs,
        MAX_ACCOUNT_PAGES,
        signal,
        deadline,
    )
    .await?;
    Ok(items
        .iter()
        .filter_map(|item| item.get("id").and_then(Value::as_str).map(str::to_string))
        .collect())
}

/// A3: the app's connected account ids. An empty list or a
/// failed list falls back to the session's connected
/// toolkits (active account of that app); a cancelled
/// caller gets its own error, never the fallback.
pub async fn list_connected_account_ids(
    client: &ComposioClient,
    sessions: &SessionCache,
    owner: &str,
    slug: &str,
    signal: &CancelSignal,
    deadline: Option<Instant>,
) -> Result<Vec<String>, ApiError> {
    match account_ids(client, owner, &[slug.to_string()], &["ACTIVE"], signal, deadline).await {
        Ok(ids) if !ids.is_empty() => return Ok(ids),
        Ok(_) => {}
        Err(_) => {
            if signal.is_cancelled() {
                return Err(ApiError::new(None, "cancelled"));
            }
        }
    }
    let toolkits = connected_toolkits(client, sessions, owner, signal, deadline).await?;
    let found = toolkits
        .iter()
        .find(|toolkit| slug_key(&toolkit.slug) == slug_key(slug) && toolkit.connected_active)
        .and_then(|toolkit| toolkit.connected_account_id.clone());
    Ok(found.into_iter().collect())
}

/// A5 (vendor core behavior): ask once, then every second
/// until the budget ends. `ACTIVE` answers the account id;
/// terminal states and call failures are errors; the end
/// of the budget answers `None`.
pub async fn wait_for_connection(
    client: &ComposioClient,
    id: &str,
    signal: &CancelSignal,
    deadline: Option<Instant>,
) -> Result<Option<String>, ApiError> {
    let path = format!("/api/v3.1/connected_accounts/{id}");
    let started = Instant::now();
    loop {
        if signal.is_cancelled() {
            return Err(ApiError::new(None, "cancelled"));
        }
        let item = client
            .request(reqwest::Method::GET, &path, &[], None, true, signal, deadline)
            .await?;
        match item.get("status").and_then(Value::as_str) {
            Some("ACTIVE") => {
                return Ok(item
                    .get("id")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .or_else(|| Some(id.to_string())));
            }
            Some(status @ ("FAILED" | "EXPIRED" | "REVOKED")) => {
                return Err(ApiError::new(
                    None,
                    format!("connection request failed with status: {status}"),
                ));
            }
            _ => {}
        }
        if started.elapsed() >= WAIT_BUDGET
            || deadline.is_some_and(|end| Instant::now() >= end)
        {
            return Ok(None);
        }
        tokio::time::sleep(WAIT_POLL).await;
    }
}

/// A4: one search page of the owner's session; the active
/// account of the slug, or no sign-in needed.
pub async fn connection_ready(
    client: &ComposioClient,
    sessions: &SessionCache,
    owner: &str,
    slug: &str,
    signal: &CancelSignal,
    deadline: Option<Instant>,
) -> Result<bool, ApiError> {
    let session_id = sessions.session_for(owner, signal, deadline).await?;
    let page = session_toolkit_pages(
        client,
        &session_id,
        &[("search", slug)],
        1,
        signal,
        deadline,
    )
    .await?;
    Ok(page
        .iter()
        .find(|toolkit| slug_key(&toolkit.slug) == slug_key(slug))
        .is_some_and(|toolkit| toolkit.connected_active || toolkit.no_auth))
}

/// B5: resolve a stored ref or slug to the one concrete
/// account id, skipping excluded ids. A ref that is not
/// the slug waits; it never falls back to another account.
#[allow(clippy::too_many_arguments)]
pub async fn resolve_connected_account(
    client: &ComposioClient,
    sessions: &SessionCache,
    owner: &str,
    slug: &str,
    current_ref: Option<&str>,
    exclude_ids: &[String],
    signal: &CancelSignal,
    deadline: Option<Instant>,
) -> Result<Option<String>, ApiError> {
    let excluded: HashSet<&str> = exclude_ids.iter().map(String::as_str).collect();
    let current = current_ref.map(str::trim).filter(|ref_text| !ref_text.is_empty());
    if let Some(current) = current
        && slug_key(current) != slug_key(slug)
    {
        return match wait_for_connection(client, current, signal, deadline).await {
            Ok(Some(id)) if !excluded.contains(id.as_str()) => Ok(Some(id)),
            _ => Ok(None),
        };
    }
    let ids = list_connected_account_ids(client, sessions, owner, slug, signal, deadline).await?;
    let available: Vec<String> = ids
        .into_iter()
        .filter(|id| !excluded.contains(id.as_str()))
        .collect();
    Ok(if available.len() == 1 {
        available.into_iter().next()
    } else {
        None
    })
}

/// B6: revoke by stored ref. Resolution failures before
/// any DELETE are `BeforeDelete` at the caller; a DELETE
/// transport failure is `Uncertain`; 404 counts as done.
pub async fn revoke_ref(
    client: &ComposioClient,
    sessions: &SessionCache,
    owner: &str,
    reference: &str,
    signal: &CancelSignal,
    deadline: Option<Instant>,
) -> Result<(), RevokeFailure> {
    let listed = list_connected_account_ids(client, sessions, owner, reference, signal, deadline)
        .await
        .map_err(|error| RevokeFailure::BeforeDelete(redact_text(&error.message)))?;
    let mut account_id = listed.into_iter().next();
    if account_id.is_none() {
        match wait_for_connection(client, reference, signal, deadline).await {
            Ok(Some(id)) => account_id = Some(id),
            Ok(None) => {}
            Err(_) => {}
        }
    }
    let target = account_id.as_deref().unwrap_or(reference);
    let path = format!("/api/v3.1/connected_accounts/{target}");
    match client
        .request(reqwest::Method::DELETE, &path, &[], None, true, signal, deadline)
        .await
    {
        Ok(_) => Ok(()),
        Err(error) if error.is_not_found() => Ok(()),
        Err(error) if error.status.is_none() => {
            Err(RevokeFailure::Uncertain(redact_text(&error.message)))
        }
        Err(error) => Err(RevokeFailure::Plain(redact_text(&error.message))),
    }
}

/// B7: cancel an unfinished authorization by its id.
/// 404 counts as done; an empty id does nothing.
pub async fn cancel_authorization(
    client: &ComposioClient,
    request_id: &str,
    signal: &CancelSignal,
    deadline: Option<Instant>,
) -> Result<(), ApiError> {
    let id = request_id.trim();
    if id.is_empty() {
        return Ok(());
    }
    let path = format!("/api/v3.1/connected_accounts/{id}");
    match client
        .request(reqwest::Method::DELETE, &path, &[], None, true, signal, deadline)
        .await
    {
        Ok(_) => Ok(()),
        Err(error) if error.is_not_found() => Ok(()),
        Err(error) => Err(error),
    }
}

pub enum RevokeFailure {
    BeforeDelete(String),
    Uncertain(String),
    Plain(String),
}

/// I1's answer rule for a profile response.
pub fn identity_from_response(status: u16, identity: Option<&str>) -> Result<Option<String>, String> {
    if matches!(status, 401 | 403 | 404) {
        return Ok(None);
    }
    if status != 200 {
        return Err(format!("Mailbox profile lookup returned HTTP {status}"));
    }
    Ok(identity
        .map(|text| text.trim().to_lowercase())
        .filter(|text| !text.is_empty()))
}

/// I1: the verified identity (trimmed, lower-case email)
/// of one active account ref, Gmail only. The caller has
/// already checked the ref is active where TS does.
pub async fn account_identity(
    client: &ComposioClient,
    reference: &str,
    signal: &CancelSignal,
    deadline: Option<Instant>,
) -> Result<Option<String>, ApiError> {
    let body = json!({
        "endpoint": "https://gmail.googleapis.com/gmail/v1/users/me/profile",
        "method": "GET",
        "connected_account_id": reference,
    });
    match client
        .request(
            reqwest::Method::POST,
            "/api/v3.1/tools/execute/proxy",
            &[],
            Some(&body),
            false,
            signal,
            deadline,
        )
        .await
    {
        Ok(answer) => {
            let status = answer.get("status").and_then(Value::as_u64).unwrap_or(0) as u16;
            let address = answer
                .pointer("/data/emailAddress")
                .and_then(Value::as_str);
            identity_from_response(status, address)
                .map_err(|message| ApiError::new(None, message))
        }
        Err(error) => {
            if signal.is_cancelled() {
                return Err(ApiError::new(None, "cancelled"));
            }
            if is_stale_account(&error) {
                return Ok(None);
            }
            match error.status {
                Some(status) => identity_from_response(status, None)
                    .map_err(|message| ApiError::new(Some(status), message)),
                None => Err(ApiError::new(None, redact_text(&error.message))),
            }
        }
    }
}
