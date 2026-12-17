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

struct SessionRecord {
    id: String,
    customer: String,
    status: String,
    form: Vec<(String, String)>,
    payment_intent: Option<String>,
}

/// Stateful write-side world (BIL-7), mirroring TS
/// `stripe-emulator.ts`: customers, checkout sessions,
/// subscriptions (full wire records, with the internal
/// `cardFingerprint`/`latestInvoice` keys stripped or
/// expanded at serialization), invoices, balances,
/// prices, and saved idempotency answers.
#[derive(Default)]
struct WriteState {
    customers: HashMap<String, Value>,
    sessions: Vec<SessionRecord>,
    subscriptions: Vec<Value>,
    invoices: Vec<Value>,
    charges: Vec<Value>,
    balances: HashMap<String, i64>,
    replace_on_expire: HashSet<String>,
    balance_transactions: Vec<Value>,
    prices: Vec<Value>,
    idempotent: HashMap<String, (String, u16, Vec<u8>)>,
    declined: HashSet<String>,
    end_on_write: HashSet<String>,
    sequence: u64,
}

fn now_seconds() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

struct State {
    routes: HashMap<String, Value>,
    failures: VecDeque<Failure>,
    requests: Vec<RecordedRequest>,
    deleted_customers: HashSet<String>,
    page_size: Option<usize>,
    break_next: bool,
    oversized_next: bool,
    write: WriteState,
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
                write: WriteState::default(),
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
        let mut state = self.state.lock().unwrap();
        state
            .deleted_customers
            .insert(customer_id.to_owned());
        if let Some(customer) = state.write.customers.get_mut(customer_id) {
            customer["deleted"] = Value::Bool(true);
        }
        let now = now_seconds();
        for subscription in state
            .write
            .subscriptions
            .iter_mut()
            .filter(|s| s["customer"] == customer_id)
        {
            let status = subscription["status"].as_str().unwrap_or("");
            if !matches!(status, "canceled" | "incomplete_expired") {
                subscription["status"] = Value::String("canceled".to_owned());
                subscription["ended_at"] = json!(now);
            }
        }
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

    /// The customer finishes their open checkout (TS
    /// `completeCheckout`); an expired session cannot be paid.
    pub fn complete_checkout(
        &self,
        customer_id: &str,
        status: Option<&str>,
        card_fingerprint: &str,
    ) -> String {
        let mut state = self.state.lock().unwrap();
        let write = &mut state.write;
        let index = write
            .sessions
            .iter()
            .rposition(|s| s.customer == customer_id && s.status == "open")
            .unwrap_or_else(|| panic!("No open checkout for {customer_id}"));
        write.sessions[index].status = "complete".to_owned();
        let form: HashMap<String, String> = write.sessions[index].form.iter().cloned().collect();
        write.sequence += 1;
        let n = write.sequence;
        let now = now_seconds();
        let trial_end = form
            .get("subscription_data[trial_period_days]")
            .and_then(|days| days.parse::<i64>().ok())
            .map(|days| now + days * 86_400);
        let status = status
            .map(str::to_owned)
            .unwrap_or_else(|| {
                if trial_end.is_some() {
                    "trialing".to_owned()
                } else {
                    "active".to_owned()
                }
            });
        let price_id = form.get("line_items[0][price]").cloned().unwrap_or_default();
        let mut price_obj = write
            .prices
            .iter()
            .find(|p| p["id"] == price_id)
            .cloned()
            .unwrap_or_else(|| json!({ "id": price_id, "object": "price" }));
        if let Some(product_id) = price_obj["product"]["id"].as_str().map(str::to_owned) {
            price_obj["product"] = Value::String(product_id);
        }
        let invoice = json!({
            "id": format!("in_fake_{n}"),
            "status": "paid",
            "total": if trial_end.is_some() || status != "active" { 0 } else { 1000 },
            "status_transitions": { "paid_at": now },
        });
        let mut sub_metadata = json!({});
        for (key, value) in &form {
            if let Some(name) = key
                .strip_prefix("subscription_data[metadata][")
                .and_then(|rest| rest.strip_suffix(']'))
            {
                sub_metadata[name] = Value::String(value.clone());
            }
        }
        let subscription = json!({
            "id": format!("sub_fake_{n}"),
            "object": "subscription",
            "customer": customer_id,
            "status": status,
            "created": now + n as i64,
            "trial_end": trial_end,
            "cancel_at_period_end": false,
            "cancel_at": null,
            "ended_at": null,
            "metadata": sub_metadata,
            "default_payment_method": format!("pm_fake_{n}"),
            "cardFingerprint": card_fingerprint,
            "latestInvoice": invoice.clone(),
            "items": {
                "object": "list",
                "data": [{
                    "id": format!("si_fake_{n}"),
                    "object": "subscription_item",
                    "price": price_obj,
                    "quantity": form.get("line_items[0][quantity]")
                        .and_then(|q| q.parse::<i64>().ok()).unwrap_or(0),
                    "current_period_start": now,
                    "current_period_end": trial_end.unwrap_or(now + 30 * 86_400),
                }],
            },
        });
        let sub_id = subscription["id"].as_str().unwrap().to_owned();
        let period_end = trial_end.unwrap_or(now + 30 * 86_400);
        let amount_paid = sub_metadata["rakazo_credit_cents"]
            .as_str()
            .and_then(|v| v.parse::<i64>().ok())
            .unwrap_or_else(|| invoice["total"].as_i64().unwrap_or(0));
        let payment_intent = format!("pi_fake_{n}");
        write.sessions[index].payment_intent = Some(payment_intent.clone());
        write.charges.push(json!({
            "id": format!("ch_fake_{n}"),
            "customer": customer_id,
            "payment_intent": payment_intent,
            "currency": "usd",
            "paid": true,
            "captured": true,
            "disputed": false,
            "amount": amount_paid,
            "amount_refunded": 0,
        }));
        let mut invoice_row = invoice;
        invoice_row["subscription"] = Value::String(sub_id.clone());
        invoice_row["customer"] = Value::String(customer_id.to_owned());
        invoice_row["currency"] = Value::String("usd".to_owned());
        invoice_row["amount_paid"] = json!(amount_paid);
        invoice_row["billing_reason"] = Value::String("subscription_create".to_owned());
        invoice_row["payment_intent"] = Value::String(
            write.charges.last().unwrap()["payment_intent"]
                .as_str()
                .unwrap_or_default()
                .to_owned(),
        );
        invoice_row["parent"] = json!({
            "subscription_details": {
                "subscription": sub_id,
                "metadata": sub_metadata,
            }
        });
        invoice_row["lines"] = json!({
            "object": "list",
            "has_more": false,
            "data": [{
                "amount": amount_paid,
                "period": { "end": period_end },
                "parent": {
                    "type": "subscription_item_details",
                    "subscription_item_details": { "subscription": sub_id },
                },
            }],
        });
        write.subscriptions.push(subscription);
        write.invoices.push(invoice_row);
        sub_id
    }

    /// Moves the customer's newest subscription to a raw
    /// Stripe status (TS `setStatus`).
    pub fn set_status(&self, customer_id: &str, status: &str) {
        let mut state = self.state.lock().unwrap();
        let newest = newest_subscription_index(&state.write.subscriptions, customer_id)
            .unwrap_or_else(|| panic!("No subscription for {customer_id}"));
        state.write.subscriptions[newest]["status"] = Value::String(status.to_owned());
    }

    /// The newest subscription's period invoice: paid in
    /// full, or left open by a failed charge (TS `billPeriod`).
    pub fn bill_period(&self, customer_id: &str, paid: bool) {
        let mut state = self.state.lock().unwrap();
        let write = &mut state.write;
        let index = newest_subscription_index(&write.subscriptions, customer_id)
            .unwrap_or_else(|| panic!("No subscription for {customer_id}"));
        let now = now_seconds();
        write.sequence += 1;
        let invoice = json!({
            "id": format!("in_fake_{}", write.sequence),
            "status": if paid { "paid" } else { "open" },
            "total": 1000,
            "status_transitions": { "paid_at": if paid { json!(now) } else { Value::Null } },
        });
        write.subscriptions[index]["status"] =
            Value::String(if paid { "active" } else { "past_due" }.to_owned());
        write.subscriptions[index]["latestInvoice"] = invoice.clone();
        let mut row = invoice;
        row["subscription"] = write.subscriptions[index]["id"].clone();
        write.invoices.push(row);
    }

    /// Seed a full subscription wire object (byok and
    /// credit plans with lookup keys, metadata, periods).
    pub fn add_subscription(&self, wire: Value) {
        let mut state = self.state.lock().unwrap();
        let mut record = wire;
        if !record.as_object().is_some_and(|o| o.contains_key("latestInvoice")) {
            record["latestInvoice"] = json!({
                "id": "in_fake_seed",
                "status": "paid",
                "total": 1000,
                "status_transitions": { "paid_at": now_seconds() },
            });
        }
        state.write.subscriptions.push(record);
    }

    /// The subscription's card declines (402) on a payment
    /// an `error_if_incomplete` update tries to take.
    pub fn decline_card(&self, subscription_id: &str) {
        self.state
            .lock()
            .unwrap()
            .write
            .declined
            .insert(subscription_id.to_owned());
    }

    /// Open checkout session ids for a customer.
    pub fn open_sessions(&self, customer_id: &str) -> Vec<String> {
        self.state
            .lock()
            .unwrap()
            .write
            .sessions
            .iter()
            .filter(|s| s.customer == customer_id && s.status == "open")
            .map(|s| s.id.clone())
            .collect()
    }

    /// The next expiry for this customer also opens a
    /// replacement session (concurrent writer, W2 loop).
    pub fn replace_on_next_expire(&self, customer_id: &str) {
        self.state
            .lock()
            .unwrap()
            .write
            .replace_on_expire
            .insert(customer_id.to_owned());
    }

    /// Created prices, in creation order.
    pub fn created_prices(&self) -> Vec<Value> {
        self.state.lock().unwrap().write.prices.clone()
    }

    /// Invoices recorded for one subscription.
    pub fn invoices_for(&self, subscription_id: &str) -> Vec<Value> {
        self.state
            .lock()
            .unwrap()
            .write
            .invoices
            .iter()
            .filter(|i| i["subscription"] == subscription_id)
            .cloned()
            .collect()
    }

    /// The next write to this subscription first ends it
    /// (canceled), so the write itself fails as ended.
    pub fn end_on_next_write(&self, subscription_id: &str) {
        self.state
            .lock()
            .unwrap()
            .write
            .end_on_write
            .insert(subscription_id.to_owned());
    }

    /// Stored balance transactions for a customer.
    pub fn balance_transactions(&self, customer_id: &str) -> Vec<Value> {
        self.state
            .lock()
            .unwrap()
            .write
            .balance_transactions
            .iter()
            .filter(|t| t["customer"] == customer_id)
            .cloned()
            .collect()
    }

    /// One stored subscription in wire form, expanded.
    pub fn subscription(&self, subscription_id: &str) -> Option<Value> {
        let state = self.state.lock().unwrap();
        state.write.subscriptions.iter().find(|s| s["id"] == subscription_id).cloned()
    }
}

fn newest_subscription_index(subscriptions: &[Value], customer_id: &str) -> Option<usize> {
    subscriptions
        .iter()
        .enumerate()
        .filter(|(_, s)| s["customer"] == customer_id)
        .max_by_key(|(_, s)| s["created"].as_i64().unwrap_or(0))
        .map(|(index, _)| index)
}

impl HttpTransport for StripeEmulator {
    fn send<'a>(
        &'a self,
        request: HttpRequest,
    ) -> Pin<Box<dyn Future<Output = Result<HttpResponse, HttpTransportError>> + Send + 'a>> {
        Box::pin(async move {
            let (path, query) = split_url(&request.url);
            let query_pairs = parse_pairs(&query);
            let request_body = request.body.clone().unwrap_or_default();
            let form_pairs = parse_pairs(&request_body);
            let idempotency_key = request
                .headers
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case("idempotency-key"))
                .map(|(_, value)| value.clone());
            let fingerprint = format!("{} {} {}", request.method.as_str(), path, request_body);
            let method = request.method;
            let mut state = self.state.lock().unwrap();
            state.requests.push(RecordedRequest {
                method,
                path: path.clone(),
                query: query.clone(),
                headers: request
                    .headers
                    .iter()
                    .map(|(name, value)| (name.to_lowercase(), value.clone()))
                    .collect(),
                body: request_body,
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
            // Rate limiting happens before the endpoint runs,
            // so it saves no idempotent result (TS order).
            if let Some(failure) = state.failures.pop_front_if(|f| f.status == 429) {
                return Ok(failure_response(&failure));
            }
            if let Some(key) = &idempotency_key
                && let Some((saved_fingerprint, saved_status, saved_body)) =
                    state.write.idempotent.get(key)
            {
                if saved_fingerprint != &fingerprint {
                    return Ok(json_response(
                        400,
                        json!({ "error": {
                            "type": "idempotency_error",
                            "message": "Keys for idempotent requests can only be used with the same parameters.",
                        }}),
                    ));
                }
                return Ok(HttpResponse {
                    status: *saved_status,
                    headers: vec![
                        ("content-type".to_owned(), "application/json".to_owned()),
                        ("idempotent-replayed".to_owned(), "true".to_owned()),
                    ],
                    body: saved_body.clone(),
                    unreadable: false,
                });
            }

            let response = if let Some(failure) = state.failures.pop_front() {
                failure_response(&failure)
            } else {
                route_response(&mut state, method, &path, &query_pairs, &form_pairs)
            };
            // A key's first executed outcome, a 500 included,
            // replays to every later use of the key.
            if let Some(key) = &idempotency_key
                && ((200..300).contains(&response.status) || response.status >= 500)
            {
                state.write.idempotent.insert(
                    key.clone(),
                    (fingerprint, response.status, response.body.clone()),
                );
            }
            Ok(response)
        })
    }
}

fn json_response(status: u16, body: Value) -> HttpResponse {
    HttpResponse {
        status,
        headers: vec![("content-type".to_owned(), "application/json".to_owned())],
        body: serde_json::to_vec(&body).unwrap(),
        unreadable: false,
    }
}

fn failure_response(failure: &Failure) -> HttpResponse {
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
    HttpResponse {
        status: failure.status,
        headers: failure.headers.clone(),
        body: serde_json::to_vec(&json!({ "error": error })).unwrap(),
        unreadable: false,
    }
}

/// Fixture routes first (BIL-6 reads), then the stateful
/// write surface, then Stripe's empty-list/404 default.
fn route_response(
    state: &mut State,
    method: HttpMethod,
    path: &str,
    query_pairs: &[(String, String)],
    form_pairs: &[(String, String)],
) -> HttpResponse {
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
        return json_response(
            404,
            json!({
                "error": {
                    "type": "invalid_request_error",
                    "code": "resource_missing",
                    "param": "customer",
                    "message": "No such customer",
                }
            }),
        );
    }

    let method_key = format!("{} {}", method.as_str(), path);
    let mut candidates = vec![method_key, path.to_owned()];
    for scope_name in ["invoice", "payment_intent", "charge"] {
        if let Some((_, value)) = query_pairs.iter().find(|(key, _)| key == scope_name) {
            candidates.push(format!("{path}?{value}"));
        }
    }
    let fixture = candidates
        .iter()
        .find_map(|key| state.routes.get(key).cloned());
    let Some(fixture) = fixture else {
        if let Some((status, body)) = route_write(
            &mut state.write,
            method,
            path,
            query_pairs,
            form_pairs,
            state.page_size,
        ) {
            return json_response(status, body);
        }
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
        return json_response(if is_list { 200 } else { 404 }, body);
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
        return json_response(200, page_body);
    }

    json_response(200, fixture)
}

fn pair_get(pairs: &[(String, String)], key: &str) -> Option<String> {
    pairs
        .iter()
        .find(|(k, _)| k == key)
        .map(|(_, value)| value.clone())
}

fn stripe_error_body(status: u16, message: &str) -> Value {
    json!({ "error": {
        "type": if status >= 500 { "api_error" } else { "invalid_request_error" },
        "message": message,
    }})
}

fn canceled_subscription_body() -> Value {
    stripe_error_body(400, "A canceled subscription can only update its cancellation_details.")
}

fn is_terminal(status: &str) -> bool {
    matches!(status, "canceled" | "incomplete_expired")
}

/// The wire form of a stored subscription: the invoice
/// and payment method expanded only when asked.
fn subscription_wire(record: &Value, expand_invoice: bool, expand_card: bool) -> Value {
    let mut out = record.clone();
    let latest = out.get("latestInvoice").cloned().unwrap_or(Value::Null);
    if expand_invoice {
        out["latest_invoice"] = latest;
    } else {
        out["latest_invoice"] = latest.get("id").cloned().unwrap_or(Value::Null);
    }
    if expand_card
        && let Some(pm_id) = out["default_payment_method"].as_str().map(str::to_owned)
    {
        out["default_payment_method"] = json!({
            "id": pm_id,
            "object": "payment_method",
            "card": { "fingerprint": record.get("cardFingerprint").cloned().unwrap_or(Value::Null) },
        });
    }
    if let Some(object) = out.as_object_mut() {
        object.remove("latestInvoice");
        object.remove("cardFingerprint");
    }
    out
}

fn page_slice(
    items: Vec<Value>,
    query_pairs: &[(String, String)],
    page_size: Option<usize>,
) -> Value {
    let limit: usize = pair_get(query_pairs, "limit")
        .and_then(|v| v.parse().ok())
        .unwrap_or(10);
    let effective = limit.min(page_size.unwrap_or(usize::MAX));
    let start = match pair_get(query_pairs, "starting_after") {
        Some(after) => items
            .iter()
            .position(|row| row.get("id").and_then(Value::as_str) == Some(after.as_str()))
            .map(|index| index + 1)
            .unwrap_or(items.len()),
        None => 0,
    };
    let end = (start + effective).min(items.len());
    json!({
        "object": "list",
        "data": items[start..end].to_vec(),
        "has_more": end < items.len(),
    })
}

/// The stateful write surface (TS `stripe-emulator.ts`
/// route, plus generic price/subscription updates the
/// write tests drive). `None` falls through to fixtures.
#[allow(clippy::too_many_arguments)]
fn route_write(
    write: &mut WriteState,
    method: HttpMethod,
    path: &str,
    query_pairs: &[(String, String)],
    form_pairs: &[(String, String)],
    page_size: Option<usize>,
) -> Option<(u16, Value)> {
    let post = method == HttpMethod::Post;
    let get = method == HttpMethod::Get;

    if post && path == "/v1/customers" {
        let id = format!("cus_fake_{}", write.customers.len() + 1);
        let mut metadata = json!({});
        for (key, value) in form_pairs {
            if let Some(name) = key.strip_prefix("metadata[")
                && let Some(name) = name.strip_suffix(']')
            {
                metadata[name] = Value::String(value.clone());
            }
        }
        write.customers.insert(
            id.clone(),
            json!({ "id": id, "email": pair_get(form_pairs, "email").unwrap_or_default(), "deleted": false }),
        );
        return Some((
            200,
            json!({
                "id": id,
                "object": "customer",
                "email": pair_get(form_pairs, "email"),
                "metadata": metadata,
            }),
        ));
    }

    // Deleted customers are refused where the request
    // names one (TS `namesCustomer` guard, narrowed to
    // known-deleted: BIL-6 fixture tests name customers
    // they never POST, as TS tests seed `customers`).
    let customer = if get {
        pair_get(query_pairs, "customer")
    } else {
        pair_get(form_pairs, "customer")
    };
    let names_customer = matches!(
        path,
        "/v1/checkout/sessions" | "/v1/billing_portal/sessions" | "/v1/subscriptions"
    );
    if names_customer
        && let Some(customer) = &customer
        && write
            .customers
            .get(customer)
            .and_then(|c| c["deleted"].as_bool())
            == Some(true)
    {
        return Some((
            400,
            json!({ "error": {
                "type": "invalid_request_error",
                "code": "resource_missing",
                "param": "customer",
                "message": format!("No such customer: '{customer}'"),
            }}),
        ));
    }

    if post && path == "/v1/checkout/sessions" {
        // A newer session replaces the customer's open ones:
        // only the latest stays payable.
        let new_customer = customer.clone().unwrap_or_default();
        for session in write
            .sessions
            .iter_mut()
            .filter(|s| s.customer == new_customer && s.status == "open")
        {
            session.status = "expired".to_owned();
        }
        write.sequence += 1;
        let id = format!("cs_fake_{}", write.sequence);
        write.sessions.push(SessionRecord {
            id: id.clone(),
            customer: customer.clone().unwrap_or_default(),
            status: "open".to_owned(),
            form: form_pairs.to_vec(),
            payment_intent: None,
        });
        return Some((
            200,
            json!({
                "id": id,
                "object": "checkout.session",
                "status": "open",
                "url": format!("https://checkout.stripe.com/c/pay/{id}"),
            }),
        ));
    }
    if get && path == "/v1/checkout/sessions" {
        let wanted_status = pair_get(query_pairs, "status");
        let matching: Vec<Value> = write
            .sessions
            .iter()
            .filter(|s| {
                s.customer == customer.clone().unwrap_or_default()
                    && wanted_status.as_ref().is_none_or(|w| &s.status == w)
            })
            .map(|s| {
                let mut metadata = json!({});
                for (key, value) in &s.form {
                    if let Some(name) = key
                        .strip_prefix("metadata[")
                        .and_then(|rest| rest.strip_suffix(']'))
                    {
                        metadata[name] = Value::String(value.clone());
                    }
                }
                let form_get = |key: &str| {
                    s.form
                        .iter()
                        .find(|(k, _)| k == key)
                        .map(|(_, v)| v.clone())
                };
                json!({
                    "id": s.id,
                    "object": "checkout.session",
                    "status": s.status,
                    "mode": form_get("mode").unwrap_or_default(),
                    "payment_status": if s.status == "complete" { "paid" } else { "unpaid" },
                    "currency": "usd",
                    "amount_total": form_get("line_items[0][price_data][unit_amount]")
                        .and_then(|v| v.parse::<i64>().ok()),
                    "payment_intent": s.payment_intent,
                    "metadata": metadata,
                })
            })
            .collect();
        return Some((200, page_slice(matching, query_pairs, page_size)));
    }
    if post
        && let Some(id) = path
            .strip_prefix("/v1/checkout/sessions/")
            .and_then(|rest| rest.strip_suffix("/expire"))
    {
        let id = percent_decode(id);
        let expired_customer = {
            let Some(session) = write.sessions.iter_mut().find(|s| s.id == id) else {
                return Some((404, stripe_error_body(404, "No such checkout session")));
            };
            if session.status != "open" {
                return Some((
                    400,
                    stripe_error_body(
                        400,
                        &format!(
                            "This Checkout Session has a status of `{}` and cannot be expired.",
                            session.status
                        ),
                    ),
                ));
            }
            session.status = "expired".to_owned();
            session.customer.clone()
        };
        // Test hook: a writer racing the expiry loop opens
        // a replacement session (W2 must expire it too).
        if write.replace_on_expire.remove(&expired_customer) {
            write.sequence += 1;
            write.sessions.push(SessionRecord {
                id: format!("cs_fake_{}", write.sequence),
                customer: expired_customer,
                status: "open".to_owned(),
                form: Vec::new(),
                payment_intent: None,
            });
        }
        return Some((
            200,
            json!({ "id": id, "object": "checkout.session", "status": "expired" }),
        ));
    }
    if post && path == "/v1/billing_portal/sessions" {
        let customer = customer.unwrap_or_default();
        return Some((
            200,
            json!({
                "id": "bps_fake",
                "object": "billing_portal.session",
                "url": format!("https://billing.stripe.com/p/session/{customer}"),
            }),
        ));
    }
    if get && path == "/v1/subscriptions" {
        let customer = customer.unwrap_or_default();
        let want_all = pair_get(query_pairs, "status").as_deref() == Some("all");
        let mut matching: Vec<&Value> = write
            .subscriptions
            .iter()
            .filter(|s| {
                s["customer"] == customer
                    && (want_all || s["status"].as_str() != Some("canceled"))
            })
            .collect();
        matching.sort_by_key(|s| std::cmp::Reverse(s["created"].as_i64().unwrap_or(0)));
        let expand_card = query_pairs
            .iter()
            .any(|(k, v)| k.starts_with("expand[") && v == "data.default_payment_method");
        let expand_invoice = query_pairs
            .iter()
            .any(|(k, v)| k.starts_with("expand[") && v == "data.latest_invoice");
        let rows: Vec<Value> = matching
            .iter()
            .map(|s| subscription_wire(s, expand_invoice, expand_card))
            .collect();
        return Some((200, page_slice(rows, query_pairs, page_size)));
    }
    if get && path == "/v1/charges" {
        let wanted_customer = pair_get(query_pairs, "customer").unwrap_or_default();
        let matching: Vec<Value> = write
            .charges
            .iter()
            .filter(|c| c["customer"] == wanted_customer)
            .cloned()
            .collect();
        return Some((200, page_slice(matching, query_pairs, page_size)));
    }
    if get && path == "/v1/invoice_payments" {
        let invoice_id = pair_get(query_pairs, "invoice").unwrap_or_default();
        let matching: Vec<Value> = write
            .invoices
            .iter()
            .filter(|i| i["id"] == invoice_id)
            .map(|i| {
                json!({
                    "id": format!("ilp_{}", i["id"].as_str().unwrap_or_default()),
                    "payment": { "payment_intent": i["payment_intent"] },
                })
            })
            .collect();
        return Some((200, page_slice(matching, query_pairs, page_size)));
    }
    if get && path == "/v1/invoices" {
        let subscription = pair_get(query_pairs, "subscription").unwrap_or_default();
        let customer_filter = pair_get(query_pairs, "customer");
        let wanted = pair_get(query_pairs, "status");
        let mut data: Vec<Value> = write
            .invoices
            .iter()
            .filter(|invoice| {
                (subscription.is_empty() || invoice["subscription"] == subscription)
                    && customer_filter
                        .as_ref()
                        .is_none_or(|c| invoice["customer"] == *c)
                    && wanted.as_ref().is_none_or(|w| invoice["status"].as_str() == Some(w))
            })
            .cloned()
            .collect();
        data.reverse();
        return Some((200, json!({ "object": "list", "has_more": false, "data": data })));
    }
    if let Some(customer_id) = path
        .strip_prefix("/v1/customers/")
        .and_then(|rest| rest.strip_suffix("/balance_transactions"))
        .map(percent_decode)
    {
        if get {
            let data: Vec<Value> = write
                .balance_transactions
                .iter()
                .filter(|t| t["customer"] == customer_id)
                .cloned()
                .collect();
            return Some((200, json!({ "object": "list", "has_more": false, "data": data })));
        }
        if post {
            let deleted = write
                .customers
                .get(&customer_id)
                .and_then(|c| c["deleted"].as_bool())
                != Some(false);
            if deleted {
                return Some((
                    404,
                    json!({ "error": {
                        "type": "invalid_request_error",
                        "code": "resource_missing",
                        "param": "customer",
                        "message": "No such customer",
                    }}),
                ));
            }
            let amount: i64 = pair_get(form_pairs, "amount")
                .and_then(|v| v.parse().ok())
                .unwrap_or(0);
            let next = write.balances.entry(customer_id.clone()).or_default();
            *next += amount;
            let ending = *next;
            let mut metadata = json!({});
            for (key, value) in form_pairs {
                if let Some(name) = key.strip_prefix("metadata[")
                    && let Some(name) = name.strip_suffix(']')
                {
                    metadata[name] = Value::String(value.clone());
                }
            }
            write.sequence += 1;
            let transaction = json!({
                "id": format!("cbtxn_fake_{}", write.sequence),
                "customer": customer_id,
                "amount": amount,
                "metadata": metadata,
            });
            write.balance_transactions.push(transaction.clone());
            let mut response = transaction;
            response["object"] = Value::String("customer_balance_transaction".to_owned());
            response["currency"] = pair_get(form_pairs, "currency").map_or(Value::Null, Value::from);
            response["ending_balance"] = json!(ending);
            return Some((200, response));
        }
    }
    if post
        && let Some(item_id) = path
            .strip_prefix("/v1/subscription_items/")
            .map(percent_decode)
    {
        let parent_id = write
            .subscriptions
            .iter()
            .find(|s| {
                s["items"]["data"]
                    .as_array()
                    .is_some_and(|items| items.iter().any(|i| i["id"] == item_id))
            })
            .and_then(|s| s["id"].as_str())
            .map(str::to_owned);
        if let Some(parent_id) = &parent_id
            && write.end_on_write.remove(parent_id)
        {
            let parent = write
                .subscriptions
                .iter_mut()
                .find(|s| s["id"] == *parent_id)
                .unwrap();
            if !is_terminal(parent["status"].as_str().unwrap_or("")) {
                parent["status"] = Value::String("canceled".to_owned());
                parent["ended_at"] = json!(now_seconds());
            }
        }
        let parent = write
            .subscriptions
            .iter_mut()
            .find(|s| {
                s["items"]["data"]
                    .as_array()
                    .is_some_and(|items| items.iter().any(|i| i["id"] == item_id))
            });
        let Some(parent) = parent else {
            return Some((404, stripe_error_body(404, "No such subscription item")));
        };
        if is_terminal(parent["status"].as_str().unwrap_or("")) {
            return Some((400, canceled_subscription_body()));
        }
        let item = parent["items"]["data"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|i| i["id"] == item_id)
            .unwrap();
        if let Some(quantity) = pair_get(form_pairs, "quantity").and_then(|v| v.parse::<i64>().ok()) {
            item["quantity"] = json!(quantity);
        }
        return Some((200, item.clone()));
    }
    if let Some(subscription_id) = path
        .strip_prefix("/v1/subscriptions/")
        .map(percent_decode)
        .filter(|id| !id.is_empty() && !id.contains('/'))
    {
        let record = write
            .subscriptions
            .iter_mut()
            .find(|s| s["id"] == subscription_id);
        let Some(record) = record else {
            return Some((404, stripe_error_body(404, "No such subscription")));
        };
        if write.end_on_write.remove(&subscription_id)
            && !is_terminal(record["status"].as_str().unwrap_or(""))
        {
            record["status"] = Value::String("canceled".to_owned());
            record["ended_at"] = json!(now_seconds());
        }
        if post {
            if is_terminal(record["status"].as_str().unwrap_or("")) {
                return Some((400, canceled_subscription_body()));
            }
            if pair_get(form_pairs, "payment_behavior").as_deref() == Some("error_if_incomplete")
                && write.declined.contains(&subscription_id)
            {
                return Some((
                    402,
                    json!({ "error": {
                        "type": "card_error",
                        "code": "card_declined",
                        "message": "Your card was declined.",
                    }}),
                ));
            }
            if pair_get(form_pairs, "trial_end").as_deref() == Some("now") {
                let was_trialing = record["status"].as_str() == Some("trialing");
                let now = now_seconds();
                record["status"] = Value::String("active".to_owned());
                record["trial_end"] = json!(now);
                // Ending a trial bills once; repeat calls
                // on a live subscription do not bill again.
                if was_trialing {
                    write.sequence += 1;
                    let invoice = json!({
                        "id": format!("in_fake_{}", write.sequence),
                        "status": "paid",
                        "total": 1000,
                        "status_transitions": { "paid_at": now },
                    });
                    record["latestInvoice"] = invoice.clone();
                    let mut row = invoice;
                    row["subscription"] = Value::String(subscription_id.clone());
                    write.invoices.push(row);
                }
                if let Some(items) = record["items"]["data"].as_array_mut() {
                    for item in items {
                        item["current_period_start"] = json!(now);
                        item["current_period_end"] = json!(now + 30 * 86_400);
                    }
                }
            } else {
                if let Some(value) = pair_get(form_pairs, "cancel_at_period_end") {
                    record["cancel_at_period_end"] = Value::Bool(value == "true");
                }
                if let Some(value) = pair_get(form_pairs, "cancel_at") {
                    record["cancel_at"] = if value.is_empty() {
                        Value::Null
                    } else {
                        value
                            .parse::<i64>()
                            .map_or(Value::Null, |n| json!(n))
                    };
                }
                if !record["metadata"].is_object() {
                    record["metadata"] = json!({});
                }
                for (key, value) in form_pairs {
                    if let Some(name) = key.strip_prefix("metadata[")
                        && let Some(name) = name.strip_suffix(']')
                    {
                        record["metadata"][name] = Value::String(value.clone());
                    }
                }
                if let (Some(items), Some(price)) = (
                    record["items"]["data"].as_array_mut().and_then(|a| a.first_mut()),
                    pair_get(form_pairs, "items[0][price]"),
                ) {
                    items["price"]["id"] = Value::String(price);
                }
                if let (Some(items), Some(quantity)) = (
                    record["items"]["data"].as_array_mut().and_then(|a| a.first_mut()),
                    pair_get(form_pairs, "items[0][quantity]").and_then(|v| v.parse::<i64>().ok()),
                ) {
                    items["quantity"] = json!(quantity);
                }
            }
            return Some((200, subscription_wire(record, true, true)));
        }
        if method == HttpMethod::Delete {
            if is_terminal(record["status"].as_str().unwrap_or("")) {
                return Some((400, canceled_subscription_body()));
            }
            record["status"] = Value::String("canceled".to_owned());
            record["ended_at"] = json!(now_seconds());
            return Some((200, subscription_wire(record, true, true)));
        }
    }
    if post && path == "/v1/prices" {
        write.sequence += 1;
        let n = write.sequence;
        let price = json!({
            "id": format!("price_fake_{n}"),
            "object": "price",
            "active": true,
            "currency": pair_get(form_pairs, "currency").unwrap_or_else(|| "usd".to_owned()),
            "unit_amount": pair_get(form_pairs, "unit_amount")
                .and_then(|v| v.parse::<i64>().ok()).unwrap_or(0),
            "recurring": {
                "interval": pair_get(form_pairs, "recurring[interval]").unwrap_or_default(),
                "interval_count": 1,
            },
            "lookup_key": pair_get(form_pairs, "lookup_key"),
            "product": {
                "id": format!("prod_fake_{n}"),
                "object": "product",
                "active": true,
                "name": pair_get(form_pairs, "product_data[name]").unwrap_or_default(),
            },
        });
        write.prices.push(price.clone());
        return Some((200, price));
    }
    if get && path == "/v1/prices" {
        let wanted_key = pair_get(query_pairs, "lookup_keys[0]");
        let data: Vec<Value> = write
            .prices
            .iter()
            .filter(|price| {
                wanted_key.is_none()
                    || price["lookup_key"].as_str()
                        == wanted_key.as_deref()
            })
            .cloned()
            .collect();
        return Some((200, page_slice(data, query_pairs, page_size)));
    }
    if get
        && let Some(price_id) = path.strip_prefix("/v1/prices/").map(percent_decode)
        && let Some(price) = write.prices.iter().find(|p| p["id"] == price_id).cloned()
    {
        return Some((200, price));
    }

    None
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
