use super::tests::{collect, env, model, request, sse_response, stub_server};
use super::*;
use tracing::{Event, Metadata, Subscriber, field::{Field, Visit}, span::{Attributes, Id, Record}};

#[derive(Clone, Default)]
struct Warnings(Arc<Mutex<Vec<HashMap<String, String>>>>);

impl Subscriber for Warnings {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        *metadata.level() == tracing::Level::WARN && metadata.target() == module_path!()
            .rsplit_once("::").unwrap().0
    }

    fn new_span(&self, _: &Attributes<'_>) -> Id { Id::from_u64(1) }
    fn record(&self, _: &Id, _: &Record<'_>) {}
    fn record_follows_from(&self, _: &Id, _: &Id) {}
    fn enter(&self, _: &Id) {}
    fn exit(&self, _: &Id) {}

    fn event(&self, event: &Event<'_>) {
        if !self.enabled(event.metadata()) {
            return;
        }
        #[derive(Default)]
        struct Fields(HashMap<String, String>);

        impl Visit for Fields {
            fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
                self.0.insert(field.name().into(), format!("{value:?}"));
            }
            fn record_str(&mut self, field: &Field, value: &str) {
                self.0.insert(field.name().into(), value.into());
            }
        }

        let mut fields = Fields::default();
        event.record(&mut fields);
        self.0.lock().unwrap().push(fields.0);
    }
}

impl Warnings {
    fn assert_failure(&self, kind: &str, status: Option<u16>, stage: Option<&str>) {
        let mut warnings = self.0.lock().unwrap();
        assert_eq!(warnings.len(), 1);
        let fields = warnings.pop().unwrap();
        assert_eq!(fields["run_id"], "logged-run");
        assert_eq!(fields["provider"], "openai-compatible");
        assert_eq!(fields["model"], "test-model");
        assert_eq!(fields["error_kind"], kind);
        assert_eq!(fields.get("http_status").map(|value| value.parse::<u16>().unwrap()), status);
        assert_eq!(fields.get("connection_stage").map(String::as_str), stage);
        assert_eq!(fields["message"], "model request failed");
        assert_eq!(fields.len(), 5 + usize::from(status.is_some()) + usize::from(stage.is_some()));
    }
}

#[tokio::test]
async fn request_setup_failure_logs_only_safe_fields() {
    let warnings = Warnings::default();
    let _guard = tracing::subscriber::set_default(warnings.clone());
    let runtime = PiAgentRuntime::with_env(env(&[]));
    let mut model = model("openai-compatible", "test-model");
    model.base_url = Some("https://model.example.invalid/private/v1".into());
    model.headers.insert("x-fixture".into(), "invalid\nheader".into());
    let events = collect(&runtime, request("logged-run", model)).await;
    assert_eq!(events, vec![Err(AgentRuntimeError::Failed(MODEL_CONNECTION_ERROR.into()))]);
    warnings.assert_failure("request", None, None);
}

#[tokio::test]
async fn provider_and_body_failures_log_safe_fields_once() {
    let warnings = Warnings::default();
    let _guard = tracing::subscriber::set_default(warnings.clone());
    let runtime = PiAgentRuntime::with_env(env(&[]));
    let denied = "{\"error\":{\"message\":\"Incorrect API key: fixture-body\"}}";
    let status_reply = format!(
        "HTTP/1.1 401 Unauthorized\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{denied}",
        denied.len(),
    );
    let broken_body = "HTTP/1.1 200 OK\r\ncontent-length: 100\r\nconnection: close\r\n\r\n";
    let stream_error = sse_response("data: {\"error\":{\"message\":\"rate limit: fixture-body\"}}\n\n");
    let broken_denial = "HTTP/1.1 401 Unauthorized\r\ncontent-length: 100\r\nconnection: close\r\n\r\n";
    for (response, kind, status, stage, message) in [
        (broken_denial.into(), "auth", 401, None, PiRunErrorKind::Auth.user_message()),
        (status_reply, "auth", 401, None, PiRunErrorKind::Auth.user_message()),
        (stream_error, "rate", 200, None, PiRunErrorKind::Rate.user_message()),
        (broken_body.into(), "connection", 200, Some("body"), MODEL_CONNECTION_ERROR),
    ] {
        let (port, _) = stub_server(response).await;
        let mut model = model("openai-compatible", "test-model");
        model.base_url = Some(format!("http://127.0.0.1:{port}/private/v1"));
        let events = collect(&runtime, request("logged-run", model)).await;
        assert_eq!(events, vec![Err(AgentRuntimeError::Failed(message.into()))]);
        warnings.assert_failure(kind, Some(status), stage);
    }
}

#[tokio::test]
async fn dns_failure_and_timeout_have_distinct_stages() {
    use reqwest::dns::{Name, Resolve, Resolving};
    use std::time::Duration;

    struct FixtureResolver {
        stalls: bool,
    }

    impl Resolve for FixtureResolver {
        fn resolve(&self, _: Name) -> Resolving {
            if self.stalls {
                Box::pin(std::future::pending())
            } else {
                Box::pin(async { Err(io::Error::other("fixture resolver failure").into()) })
            }
        }
    }

    let warnings = Warnings::default();
    let _guard = tracing::subscriber::set_default(warnings.clone());
    for (stalls, stage) in [(false, "dns"), (true, "timeout")] {
        let mut runtime = PiAgentRuntime::with_env(env(&[]));
        runtime.client = reqwest::Client::builder().no_proxy()
            .dns_resolver(Arc::new(FixtureResolver { stalls }))
            .timeout(Duration::from_secs(1)).build().unwrap();
        let mut model = model("openai-compatible", "test-model");
        model.base_url = Some("https://model.example.invalid/private/v1".into());
        let events = collect(&runtime, request("logged-run", model)).await;
        assert_eq!(events, vec![Err(AgentRuntimeError::Failed(MODEL_CONNECTION_ERROR.into()))]);
        warnings.assert_failure("connection", None, Some(stage));
    }
}

#[tokio::test]
async fn tcp_connect_and_tls_handshake_have_distinct_stages() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpSocket};

    let warnings = Warnings::default();
    let _guard = tracing::subscriber::set_default(warnings.clone());
    let runtime = PiAgentRuntime::with_env(env(&[]));

    let socket = TcpSocket::new_v4().unwrap();
    socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let addr = socket.local_addr().unwrap();
    let mut plain_model = model("openai-compatible", "test-model");
    plain_model.base_url = Some(format!("http://{addr}/private/v1"));
    let events = collect(&runtime, request("logged-run", plain_model)).await;
    assert_eq!(events, vec![Err(AgentRuntimeError::Failed(MODEL_CONNECTION_ERROR.into()))]);
    warnings.assert_failure("connection", None, Some("connect"));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut header = [0; 5];
        stream.read_exact(&mut header).await.unwrap();
        let size = u16::from_be_bytes([header[3], header[4]]);
        stream.read_exact(&mut vec![0; usize::from(size)]).await.unwrap();
        stream.write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n").await.unwrap();
    });
    let mut tls_model = model("openai-compatible", "test-model");
    tls_model.base_url = Some(format!("https://{addr}/private/v1"));
    let events = collect(&runtime, request("logged-run", tls_model)).await;
    assert_eq!(events, vec![Err(AgentRuntimeError::Failed(MODEL_CONNECTION_ERROR.into()))]);
    warnings.assert_failure("connection", None, Some("tls"));
    server.await.unwrap();
}

#[tokio::test]
async fn steering_claim_appends_forms_and_emits_steered() {
    use crate::agent_runtime::{AgentSteeringMessage, SteeringClaim, SteeringOrigin};
    use futures_util::StreamExt as _;
    use std::sync::{Arc, Mutex as StdMutex};

    let seen_by_callback: Arc<StdMutex<Vec<String>>> = Arc::new(StdMutex::new(Vec::new()));
    let recorder = Arc::clone(&seen_by_callback);
    let claim: SteeringClaim = Arc::new(move |seen| {
        let recorder = Arc::clone(&recorder);
        Box::pin(async move {
            *recorder.lock().unwrap() = seen;
            vec![
                AgentSteeringMessage {
                    id: "s1".to_owned(),
                    message_id: "m1".to_owned(),
                    text: "also do X".to_owned(),
                    origin: Some(SteeringOrigin::User),
                    history_text: None,
                    images: None,
                    image_file_fallback: None,
                },
                AgentSteeringMessage {
                    id: "s2".to_owned(),
                    message_id: "m2".to_owned(),
                    text: "ping".to_owned(),
                    origin: Some(SteeringOrigin::Webhook),
                    history_text: None,
                    images: None,
                    image_file_fallback: None,
                },
            ]
        })
    });

    let (sender, mut receiver) = futures_channel::mpsc::unbounded();
    let mut messages = vec![serde_json::json!({"role": "user", "content": "prompt"})];
    let mut seen: Vec<String> = vec!["s0".to_owned()];
    let mut represented: Vec<String> = Vec::new();
    claim_steering_into(
        &claim,
        &mut seen,
        &mut represented,
        &mut messages,
        &sender,
        None,
        true,
    )
    .await;

    assert_eq!(seen, vec!["s0".to_owned(), "s1".to_owned(), "s2".to_owned()]);
    assert_eq!(seen_by_callback.lock().unwrap().as_slice(), ["s0".to_owned()]);
    assert_eq!(messages.len(), 3);
    assert_eq!(
        messages[1]["content"],
        serde_json::json!("The person sent this while you were working:\n\nalso do X\n\nIf it asks something or changes the plan, answer briefly with message_user, then continue the task.")
    );
    assert_eq!(
        messages[2]["content"],
        serde_json::json!("A message arrived from a webhook while you were working:\n\nping")
    );
    let event = receiver.next().await.expect("steered event").expect("event ok");
    assert!(
        matches!(event, AgentRuntimeEvent::Steered { from_run_user: true }),
        "{event:?}"
    );
}
