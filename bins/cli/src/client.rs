//! TS source: ~/projects/rakazo/apps/cli/src/client.ts
//! (task shapes: ~/projects/rakazo/packages/contracts/src/bot-access/bot-access.ts
//! `PublicTaskSchema`; that contract module has no Rust twin yet, so the two
//! wire structs live here, field for field.)
//!
//! The few calls the CLI makes, all under the server's `/api/v1` and
//! authorized by the key as a bearer credential. The key only travels over
//! HTTPS, or plain HTTP to this machine, and redirects are refused so a
//! redirect cannot carry the key or the message to another host.

use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::config::CliConfig;
use crate::sse::SseParser;

/// An API refusal, carrying the server's own status and message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ApiError {
    pub(crate) status: u16,
    pub(crate) message: String,
}

impl fmt::Display for ApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ApiError {}

/// Everything the CLI can fail with. `main` prints an [`ApiError`] as
/// `message (status)`, matching the TS top level.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CliError {
    Api(ApiError),
    Message(String),
}

impl CliError {
    pub(crate) fn message(text: impl Into<String>) -> Self {
        Self::Message(text.into())
    }
}

impl fmt::Display for CliError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Api(error) => error.fmt(f),
            Self::Message(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for CliError {}

impl From<ApiError> for CliError {
    fn from(error: ApiError) -> Self {
        Self::Api(error)
    }
}

impl From<std::io::Error> for CliError {
    fn from(error: std::io::Error) -> Self {
        Self::Message(error.to_string())
    }
}

impl From<serde_json::Error> for CliError {
    fn from(error: serde_json::Error) -> Self {
        Self::Message(error.to_string())
    }
}

impl From<reqwest::Error> for CliError {
    fn from(error: reqwest::Error) -> Self {
        Self::Message(error.to_string())
    }
}

/// A bot as `GET /models` lists it (TS `Model`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Model {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) owned_by: String,
}

/// `PublicTaskSchema`: a task's state as the public API reports it.
/// `status` is the five-way TS enum (`working`, `needs_input`,
/// `completed`, `failed`, `cancelled`) kept as its wire string, which is
/// all the CLI compares.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PublicTask {
    pub(crate) id: String,
    pub(crate) object: String,
    pub(crate) bot_id: String,
    pub(crate) status: String,
    /// The bot's replies for this task, joined in order.
    pub(crate) output: String,
    /// What the bot asked, while the task needs input.
    pub(crate) question: Option<String>,
    pub(crate) error: Option<String>,
    pub(crate) created_at: String,
    pub(crate) updated_at: String,
}

impl PublicTask {
    pub(crate) fn is_working(&self) -> bool {
        self.status == "working"
    }

    /// A task that stopped without finishing, which a script should see
    /// as a failure (TS `ended` in main.ts).
    pub(crate) fn ended_badly(&self) -> bool {
        self.status == "failed" || self.status == "cancelled"
    }
}

/// What `POST /tasks` returns: the task plus, only in this reply, the
/// callback secret the server will sign callbacks with.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub(crate) struct CreatedTask {
    #[serde(flatten)]
    pub(crate) task: PublicTask,
    #[serde(default)]
    pub(crate) callback_secret: Option<String>,
}

/// The key is a bearer credential, so it only travels over HTTPS, or to
/// this machine (TS `assertSecureUrl`).
pub(crate) fn assert_secure_url(url: &str) -> Result<(), CliError> {
    let parsed =
        reqwest::Url::parse(url).map_err(|_| CliError::message(format!("Not a URL: {url}")))?;
    let local = matches!(
        parsed.host_str(),
        Some("localhost" | "127.0.0.1" | "[::1]" | "::1")
    );
    let allowed = parsed.scheme() == "https" || (parsed.scheme() == "http" && local);
    if allowed {
        Ok(())
    } else {
        Err(CliError::message(
            "Use an https:// address; only this machine may use http://",
        ))
    }
}

/// The server's error message, or the HTTP status text when a proxy or an
/// HTML error page answered instead of the API (TS `request`).
pub(crate) fn api_error_from(status: u16, body: &str, fallback: &str) -> ApiError {
    let message = serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|payload| {
            payload
                .get("error")
                .and_then(|error| error.get("message"))
                .and_then(|message| message.as_str())
                .map(str::to_string)
        })
        .unwrap_or_else(|| fallback.to_string());
    ApiError { status, message }
}

/// TS `encodeURIComponent` for one path segment (stricter: only the
/// unreserved set passes through).
fn encode_segment(segment: &str) -> String {
    let mut encoded = String::with_capacity(segment.len());
    for byte in segment.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                encoded.push(byte as char)
            }
            _ => encoded.push_str(&format!("%{byte:02X}")),
        }
    }
    encoded
}

/// What one chat-completions stream frame means (TS `chat`).
#[derive(Debug, PartialEq)]
pub(crate) enum ChatOutcome {
    Done,
    Content(String),
    /// Content (possibly none) followed by `finish_reason: "length"`:
    /// the TS generator yields the content, then throws.
    LengthLimit(Option<String>),
    Empty,
}

/// Interpret one SSE `data:` payload of a chat stream.
pub(crate) fn chat_outcome(data: &str) -> Result<ChatOutcome, CliError> {
    if data == "[DONE]" {
        return Ok(ChatOutcome::Done);
    }
    let chunk: serde_json::Value = serde_json::from_str(data)?;
    if let Some(error) = chunk.get("error").filter(|error| !error.is_null()) {
        let message = error
            .get("message")
            .and_then(|message| message.as_str())
            .unwrap_or("The stream stopped");
        return Err(ApiError {
            status: 500,
            message: message.to_string(),
        }
        .into());
    }
    let first_choice = chunk
        .get("choices")
        .and_then(|choices| choices.as_array())
        .and_then(|choices| choices.first());
    let content = first_choice
        .and_then(|choice| choice.get("delta"))
        .and_then(|delta| delta.get("content"))
        .and_then(|content| content.as_str())
        .filter(|content| !content.is_empty())
        .map(str::to_string);
    if first_choice
        .and_then(|choice| choice.get("finish_reason"))
        .and_then(|reason| reason.as_str())
        == Some("length")
    {
        return Ok(ChatOutcome::LengthLimit(content));
    }
    Ok(match content {
        Some(content) => ChatOutcome::Content(content),
        None => ChatOutcome::Empty,
    })
}

/// The API client (TS `createClient`).
pub(crate) struct Client {
    base: String,
    key: String,
    http: reqwest::Client,
}

pub(crate) fn create_client(config: &CliConfig) -> Result<Client, CliError> {
    assert_secure_url(&config.url)?;
    let http = reqwest::Client::builder()
        // A redirect could carry the key or the message to another host.
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    Ok(Client {
        base: format!("{}/api/v1", config.url),
        key: config.key.clone(),
        http,
    })
}

impl Client {
    async fn request(
        &self,
        method: reqwest::Method,
        route: &str,
        body: Option<&serde_json::Value>,
        stream: bool,
    ) -> Result<reqwest::Response, CliError> {
        let mut request = self
            .http
            .request(method, format!("{}{route}", self.base))
            .bearer_auth(&self.key);
        if stream {
            // Says it is a stream, so a server shutting down closes it at
            // once rather than waiting.
            request = request.header(reqwest::header::ACCEPT, "text/event-stream");
        }
        if let Some(body) = body {
            request = request.json(body);
        }
        let response = request.send().await?;
        if !response.status().is_success() {
            let status = response.status().as_u16();
            let fallback = response
                .status()
                .canonical_reason()
                .unwrap_or("")
                .to_string();
            let text = response.text().await.unwrap_or_default();
            return Err(api_error_from(status, &text, &fallback).into());
        }
        Ok(response)
    }

    async fn json<T: serde::de::DeserializeOwned>(
        &self,
        method: reqwest::Method,
        route: &str,
        body: Option<&serde_json::Value>,
    ) -> Result<T, CliError> {
        let response = self.request(method, route, body, false).await?;
        Ok(response.json().await?)
    }

    /// `GET /models` — the bots this key can use.
    pub(crate) async fn bots(&self) -> Result<Vec<Model>, CliError> {
        #[derive(Deserialize)]
        struct ModelsResponse {
            data: Vec<Model>,
        }
        let response: ModelsResponse = self.json(reqwest::Method::GET, "/models", None).await?;
        Ok(response.data)
    }

    /// `POST /tasks`.
    pub(crate) async fn create_task(
        &self,
        bot: &str,
        input: &str,
        callback_url: Option<&str>,
    ) -> Result<CreatedTask, CliError> {
        let mut body = json!({ "bot": bot, "input": input });
        if let Some(callback_url) = callback_url {
            body["callback_url"] = json!(callback_url);
        }
        self.json(reqwest::Method::POST, "/tasks", Some(&body))
            .await
    }

    /// `GET /tasks/:id`.
    pub(crate) async fn task(&self, id: &str) -> Result<PublicTask, CliError> {
        self.json(
            reqwest::Method::GET,
            &format!("/tasks/{}", encode_segment(id)),
            None,
        )
        .await
    }

    /// `POST /tasks/:id/messages`.
    pub(crate) async fn send_to_task(&self, id: &str, input: &str) -> Result<PublicTask, CliError> {
        let body = json!({ "input": input });
        self.json(
            reqwest::Method::POST,
            &format!("/tasks/{}/messages", encode_segment(id)),
            Some(&body),
        )
        .await
    }

    /// The task each time it changes, until the stream ends (TS
    /// `followTask`): `task` events call `on_task`; an `error` event is
    /// refused with its own status.
    pub(crate) async fn follow_task<F: FnMut(PublicTask)>(
        &self,
        id: &str,
        on_task: &mut F,
    ) -> Result<(), CliError> {
        let mut response = self
            .request(
                reqwest::Method::GET,
                &format!("/tasks/{}/events", encode_segment(id)),
                None,
                true,
            )
            .await?;
        let mut parser = SseParser::new();
        while let Some(chunk) = response.chunk().await? {
            for event in parser.push_bytes(&chunk) {
                handle_task_event(&event.event, &event.data, on_task)?;
            }
        }
        for event in parser.finish() {
            handle_task_event(&event.event, &event.data, on_task)?;
        }
        Ok(())
    }

    /// A chat turn's reply as it arrives (TS `chat`): each content delta
    /// calls `on_text`. A stream that ends before `[DONE]` is a 502, and
    /// `finish_reason: "length"` is a 504 after its last content.
    pub(crate) async fn chat<F: FnMut(&str)>(
        &self,
        bot: &str,
        message: &str,
        on_text: &mut F,
    ) -> Result<(), CliError> {
        let body = json!({
            "model": bot,
            "stream": true,
            "messages": [{ "role": "user", "content": message }],
        });
        let mut response = self
            .request(
                reqwest::Method::POST,
                "/chat/completions",
                Some(&body),
                true,
            )
            .await?;
        let mut parser = SseParser::new();
        let mut done = false;
        while let Some(chunk) = response.chunk().await? {
            for event in parser.push_bytes(&chunk) {
                match chat_outcome(&event.data)? {
                    ChatOutcome::Done => {
                        done = true;
                        break;
                    }
                    ChatOutcome::Content(content) => on_text(&content),
                    ChatOutcome::LengthLimit(content) => {
                        if let Some(content) = &content {
                            on_text(content);
                        }
                        return Err(ApiError {
                            status: 504,
                            message: "The bot is still working; follow the task for the rest"
                                .to_string(),
                        }
                        .into());
                    }
                    ChatOutcome::Empty => {}
                }
            }
            if done {
                break;
            }
        }
        if done {
            return Ok(());
        }
        // The reply stopped before it finished (TS `chat` after the loop).
        Err(ApiError {
            status: 502,
            message: "The reply stopped before it finished".to_string(),
        }
        .into())
    }
}

impl crate::wait::FollowTask for Client {
    async fn follow_task<F: FnMut(PublicTask)>(
        &self,
        id: &str,
        on_task: &mut F,
    ) -> Result<(), CliError> {
        Client::follow_task(self, id, on_task).await
    }
}

fn handle_task_event<F: FnMut(PublicTask)>(
    event: &str,
    data: &str,
    on_task: &mut F,
) -> Result<(), CliError> {
    if event == "task" {
        let task: PublicTask = serde_json::from_str(data)?;
        on_task(task);
    } else if event == "error" {
        let payload: serde_json::Value = serde_json::from_str(data)?;
        let error = payload.get("error");
        let status = error
            .and_then(|error| error.get("status"))
            .and_then(|status| status.as_u64())
            .and_then(|status| u16::try_from(status).ok())
            .unwrap_or(500);
        let message = error
            .and_then(|error| error.get("message"))
            .and_then(|message| message.as_str())
            .unwrap_or("The stream stopped");
        return Err(ApiError {
            status,
            message: message.to_string(),
        }
        .into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // TS client.test.ts: sends the key only over HTTPS, or plain HTTP to
    // this machine.
    #[test]
    fn sends_key_only_over_https_or_plain_http_to_this_machine() {
        assert!(assert_secure_url("http://rakazo.example.test").is_err());
        assert!(assert_secure_url("http://localhost:5173").is_ok());
        assert!(assert_secure_url("https://rakazo.example.test").is_ok());
        assert!(assert_secure_url("http://127.0.0.1:3100").is_ok());
        assert!(assert_secure_url("http://[::1]:3100").is_ok());
        assert_eq!(
            assert_secure_url("not a url").unwrap_err().to_string(),
            "Not a URL: not a url"
        );
        assert!(
            assert_secure_url("http://rakazo.example.test")
                .unwrap_err()
                .to_string()
                .contains("https://")
        );
    }

    // TS client.test.ts: reports the server's error message.
    #[test]
    fn reports_the_servers_error_message() {
        assert_eq!(
            api_error_from(
                401,
                "{\"error\":{\"message\":\"Invalid API key\"}}",
                "Unauthorized"
            ),
            ApiError {
                status: 401,
                message: "Invalid API key".to_string()
            }
        );
    }

    // TS client.test.ts: falls back to the status text when a proxy
    // answers instead of the API.
    #[test]
    fn falls_back_to_the_status_text_when_a_proxy_answers() {
        assert_eq!(
            api_error_from(502, "<html>Bad gateway</html>", "Bad Gateway"),
            ApiError {
                status: 502,
                message: "Bad Gateway".to_string()
            }
        );
        assert_eq!(
            api_error_from(404, "{\"error\":{}}", "Not Found").message,
            "Not Found"
        );
    }

    #[test]
    fn chat_outcomes_cover_done_content_length_and_error() {
        assert_eq!(chat_outcome("[DONE]").unwrap(), ChatOutcome::Done);
        assert_eq!(
            chat_outcome("{\"choices\":[{\"delta\":{\"content\":\"Hel\"}}]}").unwrap(),
            ChatOutcome::Content("Hel".to_string())
        );
        assert_eq!(
            chat_outcome("{\"choices\":[{\"delta\":{\"role\":\"assistant\"}}]}").unwrap(),
            ChatOutcome::Empty
        );
        assert_eq!(
            chat_outcome(
                "{\"choices\":[{\"delta\":{\"content\":\"lo\"},\"finish_reason\":\"length\"}]}"
            )
            .unwrap(),
            ChatOutcome::LengthLimit(Some("lo".to_string()))
        );
        assert_eq!(
            chat_outcome("{\"error\":{\"message\":\"boom\"}}").unwrap_err(),
            CliError::Api(ApiError {
                status: 500,
                message: "boom".to_string()
            })
        );
    }

    #[test]
    fn encodes_task_ids_as_one_path_segment() {
        assert_eq!(encode_segment("task_1-2.3~x"), "task_1-2.3~x");
        assert_eq!(encode_segment("a/b c?d"), "a%2Fb%20c%3Fd");
    }
}
