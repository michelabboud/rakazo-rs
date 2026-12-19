//! MSG-11 F15: where inbound files live, fetched with
//! the platform's own credentials. Telegram: `getFile`
//! then its file address. Slack: the private address
//! with the bot token, only on Slack's host. WhatsApp:
//! media lookup (30 s), then its address with the token
//! only for the platform's media hosts. Lark downloads
//! its images at decode time with a tenant token the
//! intake cannot reach (its decoder is MSG-9's), so its
//! files fail here until then. Redirects never carry
//! the token to a host the platform does not own.

use std::sync::OnceLock;
use std::time::Duration;

use reqwest::redirect::Policy;
use reqwest::{Client, Url};

use crate::object_storage::BoxFuture;

/// Why a fetch failed, as the store reports it: over the
/// size limit is judged by the limit, everything else is
/// a failed download.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FileFetchError {
    TooLarge,
    Failed(String),
}

/// Downloads one inbound file by its platform reference
/// (TS `attachment.fetch()`).
pub trait InboundFileFetcher: Send + Sync {
    fn fetch<'a>(
        &'a self,
        provider: &'a str,
        reference: &'a str,
        token: Option<&'a str>,
        max_bytes: usize,
        timeout: Duration,
    ) -> BoxFuture<'a, Result<Vec<u8>, FileFetchError>>;
}

/// The production fetcher over plain HTTPS.
pub struct RestInboundFileFetcher;

const TELEGRAM_API: &str = "https://api.telegram.org";
const WHATSAPP_GRAPH_API: &str = "https://graph.facebook.com/v21.0";
const WHATSAPP_MEDIA_LOOKUP_TIMEOUT: Duration = Duration::from_secs(30);
const WHATSAPP_MEDIA_HOSTS: [&str; 2] = ["fbcdn.net", "fbsbx.com"];
const MAX_REDIRECTS: usize = 5;

fn client() -> &'static Client {
    static CLIENT: OnceLock<Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        Client::builder()
            .redirect(Policy::none())
            .build()
            .expect("reqwest client")
    })
}

fn failed(message: impl Into<String>) -> FileFetchError {
    FileFetchError::Failed(message.into())
}

/// Percent-encodes one query value (Telegram file ids and
/// WhatsApp media ids ride in the query and the path).
fn query_encode(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                encoded.push(byte as char)
            }
            _ => encoded.push_str(&format!("%{byte:02X}")),
        }
    }
    encoded
}

async fn get_capped(
    url: &Url,
    token: Option<&str>,
    max_bytes: usize,
    timeout: Duration,
    token_host: &(dyn Fn(&Url) -> bool + Sync),
) -> Result<Vec<u8>, FileFetchError> {
    let mut current = url.clone();
    for _ in 0..=MAX_REDIRECTS {
        let mut request = client().get(current.clone()).timeout(timeout);
        if let Some(token) = token
            && token_host(&current)
        {
            request = request.bearer_auth(token);
        }
        let mut response = request
            .send()
            .await
            .map_err(|error| failed(error.to_string()))?;
        let status = response.status();
        if status.is_redirection() {
            let location = response
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|value| value.to_str().ok())
                .ok_or_else(|| failed("redirect without a location"))?;
            current = current
                .join(location)
                .map_err(|error| failed(error.to_string()))?;
            continue;
        }
        if !status.is_success() {
            return Err(failed(format!("file download answered {status}")));
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|error| failed(error.to_string()))?
        {
            if bytes.len() + chunk.len() > max_bytes {
                return Err(FileFetchError::TooLarge);
            }
            bytes.extend_from_slice(&chunk);
        }
        return Ok(bytes);
    }
    Err(failed("too many redirects"))
}

/// Slack private files live on one host (chat-sdk fetch).
fn slack_host(url: &Url) -> bool {
    url.host_str() == Some("files.slack.com")
}

/// The adapter's rule (TS `isMediaUrl`): the Graph API's
/// own origin, or a WhatsApp media host over HTTPS with
/// no explicit port.
fn whatsapp_media_url(value: &str, graph_api_url: &str) -> bool {
    let Ok(url) = Url::parse(value) else {
        return false;
    };
    let Ok(graph) = Url::parse(graph_api_url) else {
        return false;
    };
    if url.scheme() == graph.scheme()
        && url.host_str() == graph.host_str()
        && url.port_or_known_default() == graph.port_or_known_default()
    {
        return true;
    }
    url.scheme() == "https"
        && url.port().is_none()
        && url.host_str().is_some_and(|host| {
            WHATSAPP_MEDIA_HOSTS
                .iter()
                .any(|media| host == *media || host.ends_with(&format!(".{media}")))
        })
}

async fn fetch_telegram(
    base: &str,
    token: &str,
    file_id: &str,
    max_bytes: usize,
    timeout: Duration,
) -> Result<Vec<u8>, FileFetchError> {
    let encoded = query_encode(file_id);
    let lookup = format!("{base}/bot{token}/getFile?file_id={encoded}");
    let lookup_url = Url::parse(&lookup).map_err(|error| failed(error.to_string()))?;
    let response = client()
        .get(lookup_url)
        .timeout(timeout)
        .send()
        .await
        .map_err(|error| failed(error.to_string()))?;
    if !response.status().is_success() {
        return Err(failed(format!(
            "telegram getFile answered {}",
            response.status()
        )));
    }
    let value: serde_json::Value = response
        .json()
        .await
        .map_err(|error| failed(error.to_string()))?;
    let file_path = value
        .pointer("/result/file_path")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| failed("telegram getFile named no file"))?;
    let file_url = Url::parse(&format!("{base}/file/bot{token}/{file_path}"))
        .map_err(|error| failed(error.to_string()))?;
    // The token rides in the path, never in a header.
    get_capped(&file_url, None, max_bytes, timeout, &|_| false).await
}

async fn fetch_whatsapp(
    graph_api_url: &str,
    token: &str,
    media_id: &str,
    max_bytes: usize,
    timeout: Duration,
) -> Result<Vec<u8>, FileFetchError> {
    let encoded = query_encode(media_id);
    let lookup = format!("{graph_api_url}/{encoded}");
    let lookup_url = Url::parse(&lookup).map_err(|error| failed(error.to_string()))?;
    let response = client()
        .get(lookup_url)
        .timeout(WHATSAPP_MEDIA_LOOKUP_TIMEOUT)
        .bearer_auth(token)
        .send()
        .await
        .map_err(|error| failed(error.to_string()))?;
    if !response.status().is_success() {
        return Err(failed(format!(
            "whatsapp media lookup answered {}",
            response.status()
        )));
    }
    let value: serde_json::Value = response
        .json()
        .await
        .map_err(|error| failed(error.to_string()))?;
    let media_url = value
        .get("url")
        .and_then(serde_json::Value::as_str)
        .filter(|url| whatsapp_media_url(url, graph_api_url))
        .ok_or_else(|| failed("refusing an untrusted media URL"))?;
    let url = Url::parse(media_url).map_err(|error| failed(error.to_string()))?;
    get_capped(&url, Some(token), max_bytes, timeout, &|target| {
        whatsapp_media_url(target.as_str(), graph_api_url)
    })
    .await
}

impl InboundFileFetcher for RestInboundFileFetcher {
    fn fetch<'a>(
        &'a self,
        provider: &'a str,
        reference: &'a str,
        token: Option<&'a str>,
        max_bytes: usize,
        timeout: Duration,
    ) -> BoxFuture<'a, Result<Vec<u8>, FileFetchError>> {
        Box::pin(async move {
            if provider == "telegram" || provider.starts_with("telegram-") {
                let token = token.ok_or_else(|| failed("telegram bot token unavailable"))?;
                fetch_telegram(TELEGRAM_API, token, reference, max_bytes, timeout).await
            } else if provider == "slack" {
                let token = token.ok_or_else(|| failed("slack bot token unavailable"))?;
                let url = Url::parse(reference).map_err(|error| failed(error.to_string()))?;
                if !slack_host(&url) {
                    return Err(failed("refusing the bot token off Slack's host"));
                }
                get_capped(&url, Some(token), max_bytes, timeout, &|target| {
                    slack_host(target)
                })
                .await
            } else if provider.starts_with("whatsapp") {
                let token = token.ok_or_else(|| failed("whatsapp access token unavailable"))?;
                fetch_whatsapp(WHATSAPP_GRAPH_API, token, reference, max_bytes, timeout).await
            } else {
                Err(failed(format!(
                    "inbound file download is not wired for {provider}"
                )))
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slack_token_stays_on_slack_host() {
        assert!(slack_host(
            &Url::parse("https://files.slack.com/x").unwrap()
        ));
        assert!(!slack_host(&Url::parse("https://evil.example/x").unwrap()));
        assert!(!slack_host(
            &Url::parse("https://files.slack.com.evil.example/x").unwrap()
        ));
    }

    #[test]
    fn whatsapp_media_hosts_only() {
        let graph = "https://graph.facebook.com/v21.0";
        assert!(whatsapp_media_url(
            "https://graph.facebook.com/v21.0/media/1",
            graph
        ));
        assert!(whatsapp_media_url(
            "https://lookaside.fbsbx.com/media",
            graph
        ));
        assert!(whatsapp_media_url(
            "https://scontent.xx.fbcdn.net/v/m",
            graph
        ));
        assert!(!whatsapp_media_url("https://evil.example/x", graph));
        assert!(!whatsapp_media_url(
            "http://scontent.xx.fbcdn.net/v/m",
            graph
        ));
        assert!(!whatsapp_media_url(
            "https://scontent.xx.fbcdn.net:8443/v/m",
            graph
        ));
        assert!(!whatsapp_media_url("not a url", graph));
    }

    type Script = Vec<(u16, Vec<(String, String)>, Vec<u8>)>;

    /// One tiny HTTP server: answers each request with the
    /// scripted status, headers and body, and records the
    /// request lines plus whether Authorization arrived.
    async fn serve_once(script: Script) -> (String, tokio::task::JoinHandle<Vec<(String, bool)>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            let mut seen = Vec::new();
            for (status, headers, body) in script {
                let (mut socket, _) = listener.accept().await.unwrap();
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                let mut buffer = vec![0u8; 8192];
                let read = socket.read(&mut buffer).await.unwrap();
                let request = String::from_utf8_lossy(&buffer[..read]).into_owned();
                seen.push((
                    request.lines().next().unwrap_or_default().to_owned(),
                    request.to_ascii_lowercase().contains("authorization:"),
                ));
                let mut response =
                    format!("HTTP/1.1 {status} X\r\ncontent-length: {}\r\n", body.len());
                for (name, value) in headers {
                    response.push_str(&format!("{name}: {value}\r\n"));
                }
                response.push_str("\r\n");
                socket.write_all(response.as_bytes()).await.unwrap();
                socket.write_all(&body).await.unwrap();
            }
            seen
        });
        (base, task)
    }

    #[tokio::test]
    async fn telegram_getfile_then_file_bytes() {
        let (base, task) = serve_once(vec![
            (
                200,
                vec![("content-type".into(), "application/json".into())],
                br#"{"ok":true,"result":{"file_path":"photos/x.jpg"}}"#.to_vec(),
            ),
            (200, vec![], b"jpegbytes".to_vec()),
        ])
        .await;
        let bytes = fetch_telegram(&base, "tok123", "file-9", 100, Duration::from_secs(5))
            .await
            .unwrap();
        assert_eq!(bytes, b"jpegbytes");
        let seen = task.await.unwrap();
        assert!(seen[0].0.contains("/bot"));
        assert!(seen[0].0.contains("getFile"));
        assert!(seen[1].0.contains("/file/bot"));
        assert!(!seen[1].1, "no token header on the file fetch");
    }

    #[tokio::test]
    async fn slack_token_dropped_on_off_host_redirect() {
        let (base, task) = serve_once(vec![
            (
                302,
                vec![("location".into(), "/elsewhere".into())],
                Vec::new(),
            ),
            (200, vec![], b"data".to_vec()),
        ])
        .await;
        let url = Url::parse(&format!("{base}/files/x")).unwrap();
        let bytes = get_capped(
            &url,
            Some("secret-token"),
            100,
            Duration::from_secs(5),
            &|target| slack_host(target),
        )
        .await
        .unwrap();
        assert_eq!(bytes, b"data");
        let seen = task.await.unwrap();
        assert!(!seen[0].1, "local test host is not Slack's: no token sent");
        assert!(!seen[1].1);
    }

    #[tokio::test]
    async fn whatsapp_lookup_refuses_untrusted_media_url() {
        let (base, task) = serve_once(vec![(
            200,
            vec![("content-type".into(), "application/json".into())],
            br#"{"url":"https://evil.example/media"}"#.to_vec(),
        )])
        .await;
        let error = fetch_whatsapp(&base, "tok", "media-1", 100, Duration::from_secs(5))
            .await
            .unwrap_err();
        assert_eq!(
            error,
            FileFetchError::Failed("refusing an untrusted media URL".into())
        );
        let seen = task.await.unwrap();
        assert!(seen[0].1, "the lookup itself carries the token");
    }

    #[tokio::test]
    async fn capped_body_reports_too_large() {
        let (base, task) = serve_once(vec![(200, vec![], b"0123456789".to_vec())]).await;
        let url = Url::parse(&format!("{base}/big")).unwrap();
        let error = get_capped(&url, None, 4, Duration::from_secs(5), &|_| false)
            .await
            .unwrap_err();
        assert_eq!(error, FileFetchError::TooLarge);
        task.await.unwrap();
    }
}
