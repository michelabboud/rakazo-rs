//! Bounded HTTPS requests to user-selected public destinations.
//! TS source: ~/projects/rakazo/packages/adapters/src/web/web-ssrf.ts
//! TS source: ~/projects/rakazo/packages/adapters/src/network/network-address.ts

use std::future::{Future, ready};
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

use futures_util::{Stream, StreamExt};
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::header::HeaderMap;
use reqwest::{Client, Method, StatusCode, Url};

pub const DEFAULT_HTTPS_PORT: u16 = 443;
const DEFAULT_USER_AGENT: &str = "Rakazo/0.1 (+https://github.com/elie222/rakazo)";

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum SafeHttpError {
    #[error("destination must be an HTTPS URL without credentials on an allowed port")]
    InvalidDestination,
    #[error("destination is not a public address")]
    RefusedAddress,
    #[error("destination lookup failed")]
    LookupFailed,
    #[error("outbound request deadline elapsed")]
    DeadlineElapsed,
    #[error("outbound HTTP client could not be built")]
    ClientBuildFailed,
    #[error("outbound HTTP request failed")]
    RequestFailed,
    #[error("outbound HTTP response could not be read")]
    ResponseFailed,
}

impl SafeHttpError {
    pub fn is_refused(self) -> bool {
        matches!(self, Self::InvalidDestination | Self::RefusedAddress)
    }
}

pub trait ResolveHostname: Send + Sync {
    fn resolve(&self, hostname: &str) -> impl Future<Output = io::Result<Vec<IpAddr>>> + Send;
}

#[derive(Clone, Copy, Debug, Default)]
pub struct SystemResolver;

impl ResolveHostname for SystemResolver {
    async fn resolve(&self, hostname: &str) -> io::Result<Vec<IpAddr>> {
        Ok(tokio::net::lookup_host((hostname, 0))
            .await?
            .map(|addr| addr.ip())
            .collect())
    }
}

pub struct SafeHttpOptions<'a> {
    pub allowed_ports: &'a [u16],
    pub timeout: Duration,
    pub max_response_bytes: usize,
}

pub struct SafeHttpRequest {
    pub method: Method,
    pub headers: HeaderMap,
    pub body: Option<Vec<u8>>,
}

impl SafeHttpRequest {
    /// Build from plain parts: unusable header or
    /// method pairs are dropped (callers validate
    /// their inputs first).
    pub fn from_parts(method: &str, headers: &[(String, String)], body: Option<Vec<u8>>) -> Self {
        let mut map = HeaderMap::new();
        for (name, value) in headers {
            if let (Ok(name), Ok(value)) = (
                reqwest::header::HeaderName::from_bytes(name.as_bytes()),
                reqwest::header::HeaderValue::from_str(value),
            ) {
                map.insert(name, value);
            }
        }
        Self {
            method: Method::from_bytes(method.as_bytes()).unwrap_or(Method::GET),
            headers: map,
            body,
        }
    }
}

pub struct SafeHttpResponse {
    pub status: StatusCode,
    pub content_type: Option<String>,
    /// Every response header as `(lowercase name, value)`, in wire order.
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    pub truncated: bool,
}

/// Check current eligibility before admission. Delivery resolves again when it sends.
pub async fn assert_safe_web_url(
    raw_url: &str,
    allowed_ports: &[u16],
    timeout: Duration,
    resolver: &impl ResolveHostname,
) -> Result<(), SafeHttpError> {
    tokio::time::timeout(
        timeout,
        resolve_destination(raw_url, allowed_ports, resolver),
    )
    .await
    .map_err(|_| SafeHttpError::DeadlineElapsed)??;
    Ok(())
}

/// Resolve once, pin every approved address, and use one deadline through the response body.
pub async fn fetch_safe_http_request(
    raw_url: &str,
    request: SafeHttpRequest,
    options: SafeHttpOptions<'_>,
    resolver: &impl ResolveHostname,
) -> Result<SafeHttpResponse, SafeHttpError> {
    fetch(
        raw_url,
        request,
        options,
        resolver,
        #[cfg(test)]
        None,
    )
    .await
}

async fn fetch(
    raw_url: &str,
    request: SafeHttpRequest,
    options: SafeHttpOptions<'_>,
    resolver: &impl ResolveHostname,
    #[cfg(test)] test_connection: Option<SocketAddr>,
) -> Result<SafeHttpResponse, SafeHttpError> {
    tokio::time::timeout(options.timeout, async {
        let destination = resolve_destination(raw_url, options.allowed_ports, resolver).await?;
        #[cfg(test)]
        let destination = match test_connection {
            Some(addr) => destination.with_test_connection(addr),
            None => destination,
        };
        send(destination, request, options.max_response_bytes).await
    })
    .await
    .map_err(|_| SafeHttpError::DeadlineElapsed)?
}

struct Destination {
    url: Url,
    pin: PinnedDns,
}

struct PinnedDns {
    hostname: String,
    addresses: Vec<SocketAddr>,
}

impl Resolve for PinnedDns {
    fn resolve(&self, name: Name) -> Resolving {
        // Even an unexpected lookup must never fall back to system DNS.
        let result = if name.as_str().eq_ignore_ascii_case(&self.hostname) {
            Ok(Box::new(self.addresses.clone().into_iter()) as Addrs)
        } else {
            Err(io::Error::new(io::ErrorKind::PermissionDenied, "unvalidated DNS name").into())
        };
        Box::pin(ready(result))
    }
}

async fn resolve_destination(
    raw_url: &str,
    allowed_ports: &[u16],
    resolver: &impl ResolveHostname,
) -> Result<Destination, SafeHttpError> {
    let url = Url::parse(raw_url).map_err(|_| SafeHttpError::InvalidDestination)?;
    let port = url.port().unwrap_or(DEFAULT_HTTPS_PORT);
    if url.scheme() != "https"
        || !url.username().is_empty()
        || url.password().is_some()
        || port == 0
        || !allowed_ports.contains(&port)
    {
        return Err(SafeHttpError::InvalidDestination);
    }

    let host = url.host_str().ok_or(SafeHttpError::InvalidDestination)?;
    let ips = if let Ok(ip) = host.trim_matches(['[', ']']).parse() {
        vec![ip]
    } else {
        if is_blocked_hostname(host) {
            return Err(SafeHttpError::RefusedAddress);
        }
        resolver
            .resolve(host)
            .await
            .map_err(|_| SafeHttpError::LookupFailed)?
    };
    if ips.is_empty() {
        return Err(SafeHttpError::LookupFailed);
    }
    if ips.iter().any(|&ip| !is_public(ip)) {
        return Err(SafeHttpError::RefusedAddress);
    }

    let pin = PinnedDns {
        hostname: host.to_string(),
        addresses: ips
            .into_iter()
            .map(|ip| SocketAddr::new(ip, port))
            .collect(),
    };
    Ok(Destination { url, pin })
}

async fn send(
    destination: Destination,
    mut request: SafeHttpRequest,
    limit: usize,
) -> Result<SafeHttpResponse, SafeHttpError> {
    // Keep the URL hostname for certificate verification and SNI.
    let mut client = Client::builder();
    #[cfg(not(test))]
    {
        client = client.https_only(true);
    }
    #[cfg(test)]
    {
        client = client.https_only(destination.url.scheme() == "https");
    }
    let client = client
        .dns_resolver(destination.pin)
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .referer(false)
        .connection_verbose(false)
        // HTTP/2 diagnostics can include request pseudo-headers.
        .http1_only()
        .pool_max_idle_per_host(0)
        .no_gzip()
        .no_brotli()
        .no_zstd()
        .no_deflate()
        .user_agent(DEFAULT_USER_AGENT)
        .build()
        .map_err(|_| SafeHttpError::ClientBuildFailed)?;

    for value in request.headers.values_mut() {
        value.set_sensitive(true);
    }
    let mut outgoing = client
        .request(request.method, destination.url)
        .headers(request.headers);
    if let Some(body) = request.body {
        outgoing = outgoing.body(body);
    }
    let response = outgoing
        .send()
        .await
        .map_err(|_| SafeHttpError::RequestFailed)?;
    let status = response.status();
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let headers: Vec<(String, String)> = response
        .headers()
        .iter()
        .map(|(name, value)| {
            (
                name.as_str().to_ascii_lowercase(),
                value.to_str().unwrap_or_default().to_string(),
            )
        })
        .collect();
    let (body, truncated) = read_prefix(response.bytes_stream(), limit).await?;
    Ok(SafeHttpResponse {
        status,
        content_type,
        headers,
        body,
        truncated,
    })
}

async fn read_prefix<B: AsRef<[u8]>, E>(
    chunks: impl Stream<Item = Result<B, E>>,
    limit: usize,
) -> Result<(Vec<u8>, bool), SafeHttpError> {
    futures_util::pin_mut!(chunks);
    let mut body = Vec::new();
    while let Some(chunk) = chunks.next().await {
        let chunk = chunk.map_err(|_| SafeHttpError::ResponseFailed)?;
        let chunk = chunk.as_ref();
        let take = chunk.len().min(limit - body.len());
        body.extend_from_slice(&chunk[..take]);
        if take < chunk.len() {
            return Ok((body, true));
        }
    }
    Ok((body, false))
}

fn is_blocked_hostname(host: &str) -> bool {
    let normalized = host.trim_end_matches('.');
    matches!(normalized, "localhost" | "metadata" | "metadata.goog")
        || [".localhost", ".local", ".internal"]
            .iter()
            .any(|suffix| normalized.ends_with(suffix))
}

// Special-purpose IPv4 ranges without general public unicast reachability.
const NON_PUBLIC_IPV4: &[(Ipv4Addr, u32)] = &[
    (Ipv4Addr::new(0, 0, 0, 0), 8),
    (Ipv4Addr::new(10, 0, 0, 0), 8),
    (Ipv4Addr::new(100, 64, 0, 0), 10),
    (Ipv4Addr::new(127, 0, 0, 0), 8),
    (Ipv4Addr::new(168, 63, 129, 16), 32), // Azure WireServer
    (Ipv4Addr::new(169, 254, 0, 0), 16),
    (Ipv4Addr::new(172, 16, 0, 0), 12),
    (Ipv4Addr::new(192, 0, 0, 0), 24),
    (Ipv4Addr::new(192, 0, 2, 0), 24),
    (Ipv4Addr::new(192, 88, 99, 0), 24),
    (Ipv4Addr::new(192, 168, 0, 0), 16),
    (Ipv4Addr::new(198, 18, 0, 0), 15),
    (Ipv4Addr::new(198, 51, 100, 0), 24),
    (Ipv4Addr::new(203, 0, 113, 0), 24),
    (Ipv4Addr::new(224, 0, 0, 0), 4),
    (Ipv4Addr::new(240, 0, 0, 0), 4),
];

const GLOBAL_UNICAST_V6: (Ipv6Addr, u32) = (Ipv6Addr::new(0x2000, 0, 0, 0, 0, 0, 0, 0), 3);
const NON_PUBLIC_IPV6: &[(Ipv6Addr, u32)] = &[
    (Ipv6Addr::new(0x2001, 0, 0, 0, 0, 0, 0, 0), 23), // IETF protocol assignments
    (Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 0), 32), // Documentation
    (Ipv6Addr::new(0x2002, 0, 0, 0, 0, 0, 0, 0), 16), // 6to4
    (Ipv6Addr::new(0x3fff, 0, 0, 0, 0, 0, 0, 0), 20), // Documentation
];

fn is_public_v4(ip: Ipv4Addr) -> bool {
    !NON_PUBLIC_IPV4.iter().any(|&(network, prefix)| {
        let shift = u32::BITS - prefix;
        u32::from(ip) >> shift == u32::from(network) >> shift
    })
}

fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => is_public_v4(ip),
        IpAddr::V6(ip) => {
            if let Some(ip) = ip.to_ipv4_mapped() {
                return is_public_v4(ip);
            }
            // The well-known NAT64 prefix routes to the IPv4 address it embeds.
            if let [0x64, 0xff9b, 0, 0, 0, 0, hi, lo] = ip.segments() {
                return is_public_v4(Ipv4Addr::from((u32::from(hi) << 16) | u32::from(lo)));
            }
            let matches_prefix = |(network, prefix)| {
                let shift = u128::BITS - prefix;
                u128::from(ip) >> shift == u128::from(network) >> shift
            };
            matches_prefix(GLOBAL_UNICAST_V6)
                && !NON_PUBLIC_IPV6.iter().copied().any(matches_prefix)
        }
    }
}

#[cfg(test)]
impl Destination {
    fn with_test_connection(mut self, addr: SocketAddr) -> Self {
        self.url
            .set_scheme("http")
            .expect("use cleartext for the loopback fixture");
        self.url
            .set_port(Some(addr.port()))
            .expect("set loopback port");
        self.pin.addresses = vec![addr];
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const HTTPS_PORTS: &[u16] = &[443];
    const TEST_TIMEOUT: Duration = Duration::from_secs(5);
    const PUBLIC_IP: IpAddr = IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34));

    struct FakeResolver {
        calls: AtomicUsize,
        ips: Vec<IpAddr>,
    }

    impl FakeResolver {
        fn new(ips: &[IpAddr]) -> Self {
            Self {
                calls: AtomicUsize::new(0),
                ips: ips.to_vec(),
            }
        }
    }

    impl ResolveHostname for FakeResolver {
        async fn resolve(&self, _: &str) -> io::Result<Vec<IpAddr>> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            Ok(self.ips.clone())
        }
    }

    #[test]
    fn public_address_policy() {
        for address in [
            "0.1.2.3",
            "10.0.0.1",
            "100.127.255.255",
            "127.0.1.1",
            "168.63.129.16",
            "169.254.169.254",
            "172.31.255.255",
            "192.0.0.1",
            "192.0.2.1",
            "192.88.99.1",
            "192.168.0.1",
            "198.19.255.255",
            "198.51.100.1",
            "203.0.113.1",
            "224.0.0.1",
            "255.255.255.255",
            "::",
            "::1",
            "::127.0.0.1",
            "::ffff:127.0.0.1",
            "::ffff:169.254.169.254",
            "64:ff9b::169.254.169.254",
            "64:ff9b:1::1",
            "100::1",
            "2001::1",
            "2001:2::1",
            "2001:db8::1",
            "2002:a00:1::1",
            "3fff::1",
            "fc00::1",
            "fd00:ec2::254",
            "fe80::1",
            "fec0::1",
            "ff02::1",
        ] {
            assert!(!is_public(address.parse().unwrap()), "accepted {address}");
        }
        for address in [
            "93.184.216.34",
            "100.128.0.1",
            "172.32.0.1",
            "2606:4700::1111",
            "::ffff:93.184.216.34",
        ] {
            assert!(is_public(address.parse().unwrap()), "refused {address}");
        }
    }

    #[tokio::test]
    async fn policy_refusals_skip_resolution_and_redact_the_url() {
        let resolver = FakeResolver::new(&[PUBLIC_IP]);
        for url in [
            "http://example.com/hook",
            "https://example.com:444/hook",
            "https://example.com:0/hook",
            "https://user:fixture-password@example.com/hook?query=fixture-token",
            "https://metadata.goog./hook",
            "https://metadata/hook",
            "https://printer.local/hook",
            "https://localhost./hook",
            "https://127.1/hook",
            "https://0x7f000001/hook",
            "https://[::ffff:127.0.0.1]/hook",
        ] {
            let error = assert_safe_web_url(url, HTTPS_PORTS, TEST_TIMEOUT, &resolver)
                .await
                .expect_err("destination must be refused");
            assert!(error.is_refused());
            let display = format!("{error} {error:?}");
            assert!(!display.contains(url));
            assert!(!display.contains("fixture-token"));
            assert!(!display.contains("fixture-password"));
        }
        assert_eq!(resolver.calls.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn resolver_failure_is_separate_from_a_refused_answer() {
        struct FailingResolver;
        impl ResolveHostname for FailingResolver {
            async fn resolve(&self, _: &str) -> io::Result<Vec<IpAddr>> {
                Err(io::Error::other("fixture-secret"))
            }
        }

        const URL: &str = "https://example.com/hook";
        let failure = assert_safe_web_url(URL, HTTPS_PORTS, TEST_TIMEOUT, &FailingResolver)
            .await
            .expect_err("DNS error");
        assert_eq!(failure, SafeHttpError::LookupFailed);
        assert!(!format!("{failure} {failure:?}").contains("fixture-secret"));

        let empty = FakeResolver::new(&[]);
        assert_eq!(
            assert_safe_web_url(URL, HTTPS_PORTS, TEST_TIMEOUT, &empty).await,
            Err(SafeHttpError::LookupFailed),
        );
        let mixed = FakeResolver::new(&[PUBLIC_IP, IpAddr::V4(Ipv4Addr::LOCALHOST)]);
        assert_eq!(
            assert_safe_web_url(URL, HTTPS_PORTS, TEST_TIMEOUT, &mixed).await,
            Err(SafeHttpError::RefusedAddress),
        );
        assert_eq!(mixed.calls.load(Ordering::Relaxed), 1);

        let public = FakeResolver::new(&[PUBLIC_IP]);
        assert_safe_web_url(URL, HTTPS_PORTS, TEST_TIMEOUT, &public)
            .await
            .unwrap();
        assert_eq!(public.calls.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn request_deadline_bounds_a_stalled_lookup() {
        struct StalledResolver;
        impl ResolveHostname for StalledResolver {
            async fn resolve(&self, _: &str) -> io::Result<Vec<IpAddr>> {
                std::future::pending().await
            }
        }

        let result = fetch_safe_http_request(
            "https://example.com/hook",
            request(),
            SafeHttpOptions {
                allowed_ports: HTTPS_PORTS,
                timeout: Duration::from_millis(10),
                max_response_bytes: 6,
            },
            &StalledResolver,
        )
        .await;
        assert!(matches!(result, Err(SafeHttpError::DeadlineElapsed)));
    }

    #[tokio::test]
    async fn pinned_resolution_returns_only_the_checked_addresses() {
        let hostname = "callback.example.";
        let resolver = FakeResolver::new(&[
            PUBLIC_IP,
            IpAddr::V6(Ipv6Addr::new(0x2606, 0x4700, 0, 0, 0, 0, 0, 0x1111)),
        ]);
        let destination =
            resolve_destination("https://callback.example.:8443/hook", &[8443], &resolver)
                .await
                .unwrap();

        let addresses: Vec<_> = destination
            .pin
            .resolve(hostname.parse().unwrap())
            .await
            .unwrap()
            .collect();
        assert_eq!(
            addresses,
            [
                SocketAddr::new(resolver.ips[0], 8443),
                SocketAddr::new(resolver.ips[1], 8443),
            ]
        );
        assert!(
            destination
                .pin
                .resolve("unvalidated.example".parse().unwrap())
                .await
                .is_err()
        );
        assert_eq!(resolver.calls.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn response_prefix_handles_exact_truncated_and_failed_bodies() {
        fn chunks<'a>(
            parts: &'a [&'static [u8]],
        ) -> impl Stream<Item = Result<&'static [u8], ()>> + 'a {
            futures_util::stream::iter(parts.iter().copied().map(Ok))
        }

        assert_eq!(
            read_prefix(chunks(&[b"ab", b"cd"]), 4).await.unwrap(),
            (b"abcd".to_vec(), false)
        );
        assert_eq!(
            read_prefix(chunks(&[b"ab", b"cde"]), 4).await.unwrap(),
            (b"abcd".to_vec(), true)
        );
        assert_eq!(
            read_prefix(chunks(&[b"ab", b"cd", b"e"]), 4).await.unwrap(),
            (b"abcd".to_vec(), true)
        );
        assert_eq!(
            read_prefix(chunks(&[b"ab"]), 0).await.unwrap(),
            (Vec::new(), true)
        );

        let broken = futures_util::stream::iter([Ok(&b"ab"[..]), Err("fixture-secret")]);
        let error = read_prefix(broken, 4)
            .await
            .expect_err("body read must fail");
        assert_eq!(error, SafeHttpError::ResponseFailed);
        assert!(!format!("{error} {error:?}").contains("fixture-secret"));
    }

    fn request() -> SafeHttpRequest {
        SafeHttpRequest {
            method: Method::POST,
            headers: HeaderMap::new(),
            body: Some(b"fixture".to_vec()),
        }
    }

    #[tokio::test]
    async fn loopback_fixture_checks_pin_redirect_and_body_cap() {
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("bind loopback HTTP fixture");
        let addr = listener.local_addr().unwrap();
        let resolver = FakeResolver::new(&[PUBLIC_IP]);
        let (served, response) = tokio::join!(
            tokio::time::timeout(TEST_TIMEOUT, async {
                let (stream, _) = listener.accept().await.unwrap();
                let mut stream = BufReader::new(stream);
                let mut line = String::new();
                stream.read_line(&mut line).await.unwrap();
                assert!(
                    line == "POST /hook HTTP/1.1\r\n",
                    "unexpected request target"
                );
                let mut headers = Vec::new();
                stream.read_until(b'\n', &mut headers).await.unwrap();
                while !headers.ends_with(b"\r\n\r\n") {
                    let read = stream.read_until(b'\n', &mut headers).await.unwrap();
                    assert!(read > 0, "request ended before headers");
                }
                assert!(
                    headers
                        .windows(b"callback.example".len())
                        .any(|part| part == b"callback.example")
                );
                let mut body = [0; b"fixture".len()];
                stream.read_exact(&mut body).await.unwrap();
                assert!(body == *b"fixture", "unexpected request body");
                stream
                    .get_mut()
                    .write_all(b"HTTP/1.1 307 Temporary Redirect\r\nLocation: https://localhost/private\r\nContent-Length: 8\r\nConnection: close\r\n\r\nabcd1234")
                    .await
                    .unwrap();
            }),
            fetch(
                "https://callback.example/hook",
                request(),
                SafeHttpOptions {
                    allowed_ports: HTTPS_PORTS,
                    timeout: TEST_TIMEOUT,
                    max_response_bytes: 4,
                },
                &resolver,
                Some(addr),
            ),
        );
        served.expect("fixture response sent");
        let response = response.expect("callback response received");
        assert_eq!(response.status, StatusCode::TEMPORARY_REDIRECT);
        assert!(response.body == b"abcd", "unexpected response prefix");
        assert!(response.truncated);
        assert_eq!(resolver.calls.load(Ordering::Relaxed), 1);
    }
}
