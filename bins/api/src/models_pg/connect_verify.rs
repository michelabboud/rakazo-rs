//! Key verification and error sanitizing for the connect path:
//! preset endpoint probes and the secrets removed from any error
//! text shown to the member.

use std::collections::BTreeMap;

use super::{bad_request, ModelsPgState};
use crate::rpc::RpcError;

pub(crate) async fn verify_preset_key(
    state: &ModelsPgState,
    base_url: &str,
    api_key: &str,
) -> Result<(), RpcError> {
    let parsed = reqwest::Url::parse(base_url).map_err(|_| bad_request("Could not verify the API key. Try again."))?;
    let host = parsed.host_str().unwrap_or("");
    let check_url = match host {
        "ollama.com" => "https://ollama.com/api/balance",
        "api.deepinfra.com" => "https://api.deepinfra.com/v1/me",
        _ => return Ok(()),
    };
    let url = reqwest::Url::parse(check_url).map_err(|_| bad_request("Could not verify the API key. Try again."))?;
    let response = state
        .http
        .send(
            &state.policy,
            rakazo_adapters::models::endpoint_transport::ModelHttpRequest {
                method: reqwest::Method::GET,
                url,
                headers: vec![("Authorization".to_owned(), format!("Bearer {api_key}"))],
                custom_headers: None,
                body: None,
                stream: false,
                deadline: Some(std::time::Duration::from_secs(30)),
            },
        )
        .await
        .map_err(|_| bad_request("Could not verify the API key. Try again."))?;
    rakazo_adapters::models::model_list::preset_key_verdict(response.status().as_u16())
        .map_err(|error| bad_request(error.message()))
}

pub(crate) fn sanitize_connection_error(
    message: &str,
    api_key: Option<&str>,
    headers: Option<&BTreeMap<String, String>>,
) -> String {
    let mut secrets: Vec<&str> = Vec::new();
    if let Some(key) = api_key.filter(|key| !key.trim().is_empty()) {
        secrets.push(key);
    }
    if let Some(headers) = headers {
        for value in headers.values() {
            if value.trim().len() < 8 {
                return "Invalid model connection".to_owned();
            }
            secrets.push(value);
        }
    }
    let mut out = message.to_owned();
    for secret in secrets {
        out = out.replace(secret, "•••");
    }
    out
}
