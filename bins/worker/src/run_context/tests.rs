use super::*;

#[tokio::test]
async fn no_canonical_thread_preserves_a_memory_run_prompt() {
    let store = RunStore::new();
    let run = RunRecord::new("run", "bot", "legacy-thread", "hello").with_model("local", "test");
    let prepared = prepare(&store, &run, None, None, None).await.unwrap();
    assert!(!prepared.saved_thread);
    let request = prepared.request;
    assert_eq!(request.prompt, "hello");
    assert_eq!(request.model.id, "test");
    assert!(request.history.is_empty());
    assert!(request.instructions.is_empty());
}

#[tokio::test]
async fn no_key_ring_refuses_a_sealed_memory_run_prompt() {
    let store = RunStore::new();
    let run = RunRecord::new("run", "bot", "legacy-thread", "rkz1:key:unreadable");
    assert!(matches!(
        prepare(&store, &run, None, None, None).await,
        Err(ContextError::Content(ContentReadError::MissingKeyRing))
    ));
}

use futures_util::StreamExt;
use rakazo_adapters::{AgentRuntime, HistoryRole, PiAgentRuntime};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

use super::reply::Reply;

pub(super) async fn model_server(replies: &[&str]) -> (PiAgentRuntime, JoinHandle<Vec<Value>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let responses = replies
        .iter()
        .map(|reply| {
            let delta = json!({"choices":[{"delta":{"content":reply},"finish_reason":"stop"}]});
            let body = format!("data: {delta}\n\ndata: [DONE]\n\n");
            format!("HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len())
        })
        .collect::<Vec<_>>();
    let capture = tokio::spawn(async move {
        let mut posted = Vec::new();
        let timeout = std::time::Duration::from_secs(10);
        for response in responses {
            let (mut socket, _) = tokio::time::timeout(timeout, listener.accept())
                .await
                .unwrap()
                .unwrap();
            posted.push(
                tokio::time::timeout(timeout, read_json_request(&mut socket))
                    .await
                    .unwrap(),
            );
            socket.write_all(response.as_bytes()).await.unwrap();
        }
        posted
    });
    let runtime = PiAgentRuntime::with_env(std::collections::HashMap::from([(
        "RAKAZO_LOCAL_MODELS_URL".into(),
        format!("http://{address}"),
    )]));
    (runtime, capture)
}

async fn read_json_request(socket: &mut TcpStream) -> Value {
    let mut buf = Vec::new();
    let mut chunk = [0; 4_096];
    loop {
        let read = socket.read(&mut chunk).await.unwrap();
        assert!(read > 0, "request closed before its body arrived");
        buf.extend_from_slice(&chunk[..read]);
        if let Some(header_end) = buf.windows(4).position(|part| part == b"\r\n\r\n") {
            let length: usize = std::str::from_utf8(&buf[..header_end])
                .unwrap()
                .lines()
                .filter_map(|line| line.split_once(':'))
                .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                .and_then(|(_, value)| value.trim().parse().ok())
                .expect("completion request content length");
            let start = header_end + 4;
            let end = start + length;
            if buf.len() >= end {
                return serde_json::from_slice(&buf[start..end]).expect("completion request JSON");
            }
        }
    }
}

fn sample_request() -> AgentRunRequest {
    let now = DateTime::UNIX_EPOCH + chrono::TimeDelta::hours(4);
    let row = |seq, role, author: Option<&str>, text: &str| Message {
        id: format!("m{seq}"),
        seq,
        role,
        bot_id: (role == HistoryRole::Assistant).then(|| "bot".into()),
        bot_name: None,
        author_name: author.map(str::to_owned),
        at: DateTime::UNIX_EPOCH,
        blocks: vec![json!({"kind":"text","text":text})],
        reply: Reply::default(),
        waiting: false,
        partial: false,
        earlier_result: false,
    };
    let mut turn = Turn::prompt_only("Summarize it.".into());
    turn.bot_id = "bot".into();
    turn.model = Some(("local".into(), "test".into()));
    turn.trigger = "user".into();
    turn.named_speakers = true;
    turn.members = vec!["Riley".into(), "Alex".into()];
    turn.requester = Some("Riley".into());
    turn.from_owner = true;
    turn.reach = HistoryReach::All;
    turn.profile = Some(Profile {
        name: "Ada".into(),
        description: "Writes reports.".into(),
        instructions: "Use short sentences.".into(),
        reply_mode: "messages".into(),
    });
    turn.messages = vec![
        row(1, HistoryRole::User, Some("Alex"), "The draft is ready."),
        row(2, HistoryRole::Assistant, None, "I have it."),
        row(3, HistoryRole::System, None, "Thread reopened."),
    ];
    let mut request = AgentRunRequest {
        run_id: "request".into(),
        ..Default::default()
    };
    turn.steering.push("Keep it brief.".into());
    turn.populate(&mut request, now);
    request
}

#[test]
fn memory_assembly_keeps_the_current_prompt_and_attached_input_in_order() {
    let request = sample_request();
    assert_eq!(request.prompt_speaker.as_deref(), Some("Riley"));
    assert_eq!(request.history.len(), 3);
    assert_eq!(request.history[0].content, "The draft is ready.");
    assert_eq!(request.history[1].content, "I have it.");
    assert_eq!(request.prompt.matches("Summarize it.").count(), 1);
    assert!(request.prompt.starts_with("Summarize it."));
    assert!(
        request
            .prompt
            .contains("Additional user context:\n[Riley]: The person sent this")
    );
    assert!(request.prompt.contains("Keep it brief."));
    assert!(request.instructions.contains("Use short sentences."));
}

#[tokio::test]
async fn assembled_conversation_reaches_the_model_server() {
    let (runtime, captured) = model_server(&["Here is the summary."]).await;
    let request = sample_request();
    let events: Vec<_> = runtime.run(request, None).collect().await;
    assert!(events.last().is_some_and(Result::is_ok));
    let posted = captured.await.unwrap();
    let messages = posted[0]["messages"].as_array().unwrap();
    assert!(
        messages[0]["content"]
            .as_str()
            .unwrap()
            .contains("Use short sentences.")
    );
    assert!(
        messages[0]["content"]
            .as_str()
            .unwrap()
            .contains("Reply like a text message")
    );
    assert_eq!(
        messages[1],
        json!({"role":"user","content":"[Alex]: The draft is ready."})
    );
    assert_eq!(
        messages[2],
        json!({"role":"assistant","content":"I have it."})
    );
    assert_eq!(
        messages[3],
        json!({"role":"user","content":"System note: Thread reopened."})
    );
    let prompt = messages[4]["content"].as_str().unwrap();
    assert!(prompt.starts_with("[Riley]: Summarize it.\n\n<current_time>"));
    assert_eq!(prompt.matches("Summarize it.").count(), 1);
}
