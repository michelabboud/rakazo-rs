#![allow(dead_code)]
//! In-process Stripe stand-in for the billing read tests
//! (BIL-6): an `HttpTransport` answering fixture routes
//! with `limit`/`starting_after` pagination, a failure
//! queue (status, message, headers, error fields), a
//! deleted-customer set, and a request log. Mirrors the
//! fixture style of TS `stripe-emulator.ts` for the read
//! endpoints; the stateful write behaviour (customers,
//! checkout sessions, idempotent replay) lands with BIL-7.

use std::collections::{HashMap, HashSet, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::Mutex;

use serde_json::{Value, json};

use rakazo_adapters::billing::{
    HttpMethod, HttpRequest, HttpResponse, HttpTransport, HttpTransportError,
};

#[derive(Clone, Debug)]
pub struct RecordedRequest {
    pub method: HttpMethod,
    pub path: String,
    pub query: String,
    pub headers: Vec<(String, String)>,
    pub body: String,
}

impl RecordedRequest {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    pub fn query_param(&self, name: &str) -> Option<String> {
        parse_pairs(&self.query)
            .into_iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value)
    }

    /// The form body as decoded pairs (BIL-6 tests read
    /// `items[0][price]` and friends back out of it).
    pub fn form(&self) -> Vec<(String, String)> {
        parse_pairs(&self.body)
    }

    pub fn form_get(&self, key: &str) -> Option<String> {
        self.form()
            .into_iter()
            .find(|(k, _)| k == key)
            .map(|(_, value)| value)
    }
}

/// One queued failure answer: matches TS `StripeFailure`.
#[derive(Clone, Debug)]
pub struct Failure {
    pub status: u16,
    pub message: Option<String>,
    pub headers: Vec<(String, String)>,
    pub error_type: Option<String>,
    pub code: Option<String>,
    pub param: Option<String>,
}

impl Failure {
    pub fn new(status: u16, message: impl Into<String>) -> Self {
        Failure {
            status,
            message: Some(message.into()),
            headers: Vec::new(),
            error_type: None,
            code: None,
            param: None,
        }
    }

    pub fn header(mut self, name: &str, value: &str) -> Self {
        self.headers.push((name.to_owned(), value.to_owned()));
        self
    }

    pub fn error_type(mut self, error_type: &str) -> Self {
        self.error_type = Some(error_type.to_owned());
        self
    }

    pub fn code(mut self, code: &str) -> Self {
        self.code = Some(code.to_owned());
        self
    }

    pub fn param(mut self, param: &str) -> Self {
        self.param = Some(param.to_owned());
        self
    }
}

struct State {
    routes: HashMap<String, Value>,
    failures: VecDeque<Failure>,
    requests: Vec<RecordedRequest>,
    deleted_customers: HashSet<String>,
    page_size: Option<usize>,
    break_next: bool,
    oversized_next: bool,
}

/// The stand-in transport. Register fixtures by route key —
/// `"GET /v1/charges"`, `"/v1/charges"`, a scoped
/// `"/v1/disputes?pi_x"` (the `invoice`, `payment_intent`,
/// or `charge` query value), or an exact path such as
/// `"/v1/charges/ch_1"`.
pub struct StripeEmulator {
    state: Mutex<State>,
}

impl StripeEmulator {
    pub fn new() -> Self {
        StripeEmulator {
            state: Mutex::new(State {
                routes: HashMap::new(),
                failures: VecDeque::new(),
                requests: Vec::new(),
                deleted_customers: HashSet::new(),
                page_size: None,
                break_next: false,
                oversized_next: false,
            }),
        }
    }

    pub fn route(&self, key: &str, body: Value) {
        self.state
            .lock()
            .unwrap()
            .routes
            .insert(key.to_owned(), body);
    }

    pub fn fail_next(&self, failure: Failure) {
        self.state.lock().unwrap().failures.push_back(failure);
    }

    pub fn delete_customer(&self, customer_id: &str) {
        self.state
            .lock()
            .unwrap()
            .deleted_customers
            .insert(customer_id.to_owned());
    }

    pub fn set_page_size(&self, page_size: usize) {
        self.state.lock().unwrap().page_size = Some(page_size);
    }

    /// The next request is recorded, then the connection
    /// "breaks": the transport errors without an answer.
    pub fn break_next_request(&self) {
        self.state.lock().unwrap().break_next = true;
    }

    /// The next answer declares an oversized body.
    pub fn oversized_next_response(&self) {
        self.state.lock().unwrap().oversized_next = true;
    }

    pub fn requests(&self) -> Vec<RecordedRequest> {
        self.state.lock().unwrap().requests.clone()
    }
}

impl HttpTransport for StripeEmulator {
    fn send<'a>(
        &'a self,
        request: HttpRequest,
    ) -> Pin<Box<dyn Future<Output = Result<HttpResponse, HttpTransportError>> + Send + 'a>> {
        Box::pin(async move {
            let (path, query) = split_url(&request.url);
            let query_pairs = parse_pairs(&query);
            let mut state = self.state.lock().unwrap();
            state.requests.push(RecordedRequest {
                method: request.method,
                path: path.clone(),
                query: query.clone(),
                headers: request
                    .headers
                    .iter()
                    .map(|(name, value)| (name.to_lowercase(), value.clone()))
                    .collect(),
                body: request.body.clone().unwrap_or_default(),
            });

            if state.break_next {
                state.break_next = false;
                return Err(HttpTransportError(
                    "connection broke mid-request".to_owned(),
                ));
            }
            if state.oversized_next {
                state.oversized_next = false;
                return Ok(HttpResponse {
                    status: 200,
                    headers: vec![
                        ("content-type".to_owned(), "application/json".to_owned()),
                        ("content-length".to_owned(), "1073741824".to_owned()),
                    ],
                    body: b"{}".to_vec(),
                    unreadable: false,
                });
            }
            if let Some(failure) = state.failures.pop_front() {
                let mut error = json!({});
                if let Some(message) = &failure.message {
                    error["message"] = Value::String(message.clone());
                }
                if let Some(error_type) = &failure.error_type {
                    error["type"] = Value::String(error_type.clone());
                }
                if let Some(code) = &failure.code {
                    error["code"] = Value::String(code.clone());
                }
                if let Some(param) = &failure.param {
                    error["param"] = Value::String(param.clone());
                }
                return Ok(HttpResponse {
                    status: failure.status,
                    headers: failure.headers,
                    body: serde_json::to_vec(&json!({ "error": error })).unwrap(),
                    unreadable: false,
                });
            }

            // A deleted customer answers resource_missing on
            // its subscriptions, as Stripe does.
            let customer_param = query_pairs
                .iter()
                .find(|(key, _)| key == "customer")
                .map(|(_, value)| value.clone());
            if path == "/v1/subscriptions"
                && customer_param
                    .as_ref()
                    .is_some_and(|customer| state.deleted_customers.contains(customer))
            {
                return Ok(HttpResponse {
                    status: 404,
                    headers: vec![("content-type".to_owned(), "application/json".to_owned())],
                    body: serde_json::to_vec(&json!({
                        "error": {
                            "type": "invalid_request_error",
                            "code": "resource_missing",
                            "param": "customer",
                            "message": "No such customer",
                        }
                    }))
                    .unwrap(),
                    unreadable: false,
                });
            }

            let method_key = format!("{} {}", request.method.as_str(), path);
            let mut candidates = vec![method_key, path.clone()];
            for scope_name in ["invoice", "payment_intent", "charge"] {
                if let Some((_, value)) = query_pairs.iter().find(|(key, _)| key == scope_name) {
                    candidates.push(format!("{path}?{value}"));
                }
            }
            let fixture = candidates
                .iter()
                .find_map(|key| state.routes.get(key).cloned());
            let Some(fixture) = fixture else {
                let is_list = [
                    "/v1/charges",
                    "/v1/invoices",
                    "/v1/subscriptions",
                    "/v1/checkout/sessions",
                    "/v1/disputes",
                    "/v1/invoice_payments",
                ]
                .iter()
                .any(|prefix| path.starts_with(prefix));
                let body = if is_list {
                    json!({ "data": [], "has_more": false })
                } else {
                    json!({ "error": { "type": "invalid_request_error", "code": "resource_missing", "param": "id", "message": "No such fixture" } })
                };
                return Ok(HttpResponse {
                    status: if is_list { 200 } else { 404 },
                    headers: vec![("content-type".to_owned(), "application/json".to_owned())],
                    body: serde_json::to_vec(&body).unwrap(),
                    unreadable: false,
                });
            };

            // List fixtures page by limit/starting_after.
            if let Value::Object(object) = &fixture
                && let Some(Value::Array(data)) = object.get("data")
            {
                let limit: usize = query_pairs
                    .iter()
                    .find(|(key, _)| key == "limit")
                    .and_then(|(_, value)| value.parse().ok())
                    .unwrap_or(100);
                let effective = limit.min(state.page_size.unwrap_or(usize::MAX));
                let start = match query_pairs
                    .iter()
                    .find(|(key, _)| key == "starting_after")
                {
                    Some((_, after)) => data
                        .iter()
                        .position(|row| row.get("id").and_then(Value::as_str) == Some(after.as_str()))
                        .map(|index| index + 1)
                        .unwrap_or(data.len()),
                    None => 0,
                };
                let end = (start + effective).min(data.len());
                let page_body = json!({
                    "data": data[start..end].to_vec(),
                    "has_more": end < data.len(),
                });
                return Ok(HttpResponse {
                    status: 200,
                    headers: vec![("content-type".to_owned(), "application/json".to_owned())],
                    body: serde_json::to_vec(&page_body).unwrap(),
                    unreadable: false,
                });
            }

            Ok(HttpResponse {
                status: 200,
                headers: vec![("content-type".to_owned(), "application/json".to_owned())],
                body: serde_json::to_vec(&fixture).unwrap(),
                unreadable: false,
            })
        })
    }
}

fn split_url(url: &str) -> (String, String) {
    let after_scheme = url.split("://").nth(1).unwrap_or(url);
    let path_start = after_scheme.find('/').unwrap_or(after_scheme.len());
    let rest = &after_scheme[path_start..];
    match rest.split_once('?') {
        Some((path, query)) => (path.to_owned(), query.to_owned()),
        None => (rest.to_owned(), String::new()),
    }
}

/// `a=b&c=d` with percent-decoding and `+` as space.
fn parse_pairs(text: &str) -> Vec<(String, String)> {
    if text.is_empty() {
        return Vec::new();
    }
    text.split('&')
        .map(|pair| {
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            (percent_decode(key), percent_decode(value))
        })
        .collect()
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
                match u8::from_str_radix(hex, 16) {
                    Ok(byte) => {
                        out.push(byte);
                        i += 3;
                    }
                    Err(_) => {
                        out.push(bytes[i]);
                        i += 1;
                    }
                }
            }
            byte => {
                out.push(byte);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}
