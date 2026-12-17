//! PostgreSQL handlers for the account's trusted link sites.

use rakazo_contracts::ids::Actor;
use rakazo_db::trusted_link_sites::TrustedLinkSitesRepository;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{rpc::RpcError, rpc_pg, trusted_link_site::url_site};

const MAX_URL_LENGTH: usize = 8192;
const MAX_SITE_LENGTH: usize = 253;

#[derive(Deserialize)]
struct TrustInput {
    url: String,
}

#[derive(Deserialize)]
struct RemoveInput {
    site: String,
}

pub(crate) async fn dispatch(
    repo: &TrustedLinkSitesRepository,
    actor: &Actor,
    method: &str,
    input: &Value,
) -> Result<Value, RpcError> {
    let tenant = rpc_pg::tenant(actor);
    match method {
        "list" => {
            let sites = repo
                .list(tenant)
                .await
                .map_err(|error| rpc_pg::tenant_error("trustedLinkSites.list", error))?;
            rpc_pg::output(sites)
        }
        "trust" => {
            let input: TrustInput = rpc_pg::input(input, &[])?;
            let url = rpc_pg::validate_text(&input.url, 1..=MAX_URL_LENGTH)?;
            let site = url_site(url).ok_or_else(|| RpcError::bad_request("Not a web link."))?;
            repo.trust(tenant, &site)
                .await
                .map_err(|error| rpc_pg::tenant_error("trustedLinkSites.trust", error))?;
            Ok(json!({ "site": site }))
        }
        "remove" => {
            let input: RemoveInput = rpc_pg::input(input, &[])?;
            let site = rpc_pg::validate_text(&input.site, 1..=MAX_SITE_LENGTH)?;
            repo.remove(tenant, site)
                .await
                .map_err(|error| rpc_pg::tenant_error("trustedLinkSites.remove", error))?;
            Ok(json!({ "ok": true }))
        }
        _ => Err(RpcError::not_found("trustedLinkSites")),
    }
}
