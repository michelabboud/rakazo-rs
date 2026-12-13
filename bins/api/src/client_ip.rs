//! Resolve forwarding headers only at the configured proxy boundary.

use std::{
    env::{self, VarError},
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    path::Path,
    sync::Arc,
    time::Duration,
};

use axum::{
    extract::{ConnectInfo, Request, State},
    http::{HeaderMap, HeaderName},
    middleware::Next,
    response::Response,
};
use futures_util::future::join_all;
use tokio::sync::{oneshot, watch};

#[path = "client_ip_interfaces.rs"]
mod interfaces;

const DEFAULT_HEADER: &str = "x-forwarded-for";
const LOCAL_NETWORKS: &str = "local-networks";
const HOST_TTL: Duration = Duration::from_secs(30);
const HOST_LOOKUP_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClientIp(pub Option<IpAddr>);

#[derive(Clone, Copy)]
struct Network {
    address: IpAddr,
    prefix: u8,
}

impl Network {
    fn new(address: IpAddr, prefix: u8) -> Option<Self> {
        match address {
            IpAddr::V4(_) if prefix <= Ipv4Addr::BITS as u8 => Some(Self { address, prefix }),
            IpAddr::V6(ip) if prefix <= Ipv6Addr::BITS as u8 => match ip.to_ipv4_mapped() {
                Some(ip) if prefix >= 96 => Self::new(ip.into(), prefix - 96),
                _ => Some(Self { address, prefix }),
            },
            _ => None,
        }
    }

    fn contains(self, address: IpAddr) -> bool {
        match (self.address, address) {
            (IpAddr::V4(network), IpAddr::V4(ip)) => {
                (u32::from(network) ^ u32::from(ip)).leading_zeros() >= u32::from(self.prefix)
            }
            (IpAddr::V6(network), ip) => {
                let ip = match ip {
                    IpAddr::V4(ip) => ip.to_ipv6_mapped(),
                    IpAddr::V6(ip) => ip,
                };
                (u128::from(network) ^ u128::from(ip)).leading_zeros() >= u32::from(self.prefix)
            }
            _ => false,
        }
    }
}

pub(crate) struct HostRefresh {
    names: Vec<String>,
    updates: watch::Sender<Arc<[IpAddr]>>,
}

impl HostRefresh {
    pub(crate) fn start(self) -> io::Result<Option<oneshot::Receiver<()>>> {
        if self.names.is_empty() {
            return Ok(None);
        }
        let runtime = tokio::runtime::Handle::try_current()
            .map_err(|_| io::Error::other("trusted proxy refresh requires an asynchronous runtime"))?;
        let (ready, started) = oneshot::channel();
        runtime.spawn(async move {
            let mut ticks = tokio::time::interval_at(
                tokio::time::Instant::now() + HOST_TTL, HOST_TTL,
            );
            ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            self.run(async move || { ticks.tick().await; }, lookup_hostname, ready).await;
        });
        Ok(Some(started))
    }

    async fn run<L, F>(self, mut tick: impl AsyncFnMut(), lookup: L, ready: oneshot::Sender<()>)
    where
        L: Fn(String) -> F,
        F: Future<Output = io::Result<Vec<IpAddr>>>,
    {
        let refresh = async {
            let mut answers = vec![Vec::new(); self.names.len()];
            self.refresh(&mut answers, &lookup).await;
            let _ = ready.send(());
            loop {
                tick().await;
                self.refresh(&mut answers, &lookup).await;
            }
        };
        tokio::select! {
            () = self.updates.closed() => {}
            () = refresh => {}
        }
    }

    async fn refresh<L, F>(&self, answers: &mut [Vec<IpAddr>], lookup: &L)
    where
        L: Fn(String) -> F,
        F: Future<Output = io::Result<Vec<IpAddr>>>,
    {
        let lookups = self.names.iter().map(|name| {
            tokio::time::timeout(HOST_LOOKUP_TIMEOUT, lookup(name.clone()))
        });
        for ((name, previous), answer) in self.names.iter().zip(answers.iter_mut()).zip(join_all(lookups).await) {
            match answer {
                Ok(Ok(ips)) if !ips.is_empty() => *previous = ips.into_iter().map(normalize).collect(),
                _ => tracing::warn!(hostname = %name, "trusted proxy hostname lookup failed"),
            }
        }
        self.updates.send_replace(answers.iter().flatten().copied().collect());
    }
}

async fn lookup_hostname(name: String) -> io::Result<Vec<IpAddr>> {
    let addresses = tokio::net::lookup_host((name.as_str(), 0)).await?;
    Ok(addresses.map(|address| address.ip()).collect())
}

#[derive(Clone)]
pub(crate) struct ClientIpResolver {
    header: HeaderName,
    networks: Arc<[Network]>,
    hosts: watch::Receiver<Arc<[IpAddr]>>,
}

impl ClientIpResolver {
    pub(crate) fn from_process() -> io::Result<(Self, HostRefresh)> {
        let in_container = Path::new("/.dockerenv").exists() || Path::new("/run/.containerenv").exists();
        Self::from_vars(|name| env::var(name), in_container, interfaces::local_networks)
    }

    fn from_vars(
        get: impl Fn(&str) -> Result<String, VarError>,
        in_container: bool,
        local_networks: impl FnOnce() -> io::Result<Vec<Network>>,
    ) -> io::Result<(Self, HostRefresh)> {
        let proxies = read_setting("TRUSTED_PROXIES", &get)?;
        let header = read_setting("CLIENT_IP_HEADER", &get)?;
        let header = header.as_deref().map(str::trim).filter(|value| !value.is_empty());
        let header = HeaderName::from_bytes(header.unwrap_or(DEFAULT_HEADER).as_bytes())
            .map_err(|_| invalid("CLIENT_IP_HEADER must be a valid HTTP header name"))?;
        let entries: Vec<_> = proxies.as_deref().unwrap_or_default().split(|c: char| c == ',' || c.is_whitespace())
            .filter(|entry| !entry.is_empty()).collect();
        let entries = if entries.is_empty() {
            if in_container { vec![LOCAL_NETWORKS] } else { vec!["127.0.0.1", "::1"] }
        } else {
            entries
        };
        if entries.len() > 1 && entries.contains(&"none") {
            return Err(invalid("TRUSTED_PROXIES must list none on its own"));
        }
        let mut networks = Vec::new();
        let mut names = Vec::new();
        if entries.contains(&LOCAL_NETWORKS) {
            networks.extend(local_networks()?);
        }
        for entry in entries {
            match entry {
                "none" | LOCAL_NETWORKS => {}
                _ => {
                    if let Some(network) = parse_network(entry) {
                        networks.push(network);
                    } else if valid_hostname(entry) {
                        let name = entry.to_ascii_lowercase();
                        if !names.contains(&name) {
                            names.push(name);
                        }
                    } else {
                        return Err(invalid("TRUSTED_PROXIES entries must be IPs, CIDR ranges, hostnames, none or local-networks"));
                    }
                }
            }
        }
        let (updates, hosts) = watch::channel(Arc::from([]));
        let resolver = Self { header, networks: networks.into(), hosts };
        Ok((resolver, HostRefresh { names, updates }))
    }

    fn resolve(&self, peer: Option<IpAddr>, headers: &HeaderMap) -> ClientIp {
        let Some(peer) = peer.map(normalize) else {
            return ClientIp(None);
        };
        if !headers.contains_key(&self.header) {
            return ClientIp(Some(peer));
        }
        let hosts = self.hosts.borrow().clone();
        let trusted = |ip| self.networks.iter().any(|range| range.contains(ip)) || hosts.contains(&ip);
        if !trusted(peer) {
            return ClientIp(Some(peer));
        }
        let mut leftmost = peer;
        for header in headers.get_all(&self.header).iter().rev() {
            let Ok(chain) = header.to_str() else {
                return ClientIp(Some(peer));
            };
            for hop in chain.rsplit(',') {
                let Some(ip) = parse_ip(hop) else {
                    return ClientIp(Some(peer));
                };
                if !trusted(ip) {
                    return ClientIp(Some(ip));
                }
                leftmost = ip;
            }
        }
        ClientIp(Some(leftmost))
    }
}

fn read_setting(
    name: &'static str,
    get: &impl Fn(&str) -> Result<String, VarError>,
) -> io::Result<Option<String>> {
    match get(name) {
        Ok(value) => Ok(Some(value)),
        Err(VarError::NotPresent) => Ok(None),
        Err(VarError::NotUnicode(_)) => Err(invalid(format!("{name} must be UTF-8"))),
    }
}

fn invalid(message: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

fn valid_hostname(value: &str) -> bool {
    value.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric)
        && value.as_bytes().last().is_some_and(u8::is_ascii_alphanumeric)
        && value.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'-'))
}

fn parse_network(value: &str) -> Option<Network> {
    if let Some((address, prefix)) = value.split_once('/') {
        if prefix.is_empty() || !prefix.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        return Network::new(literal(address)?, prefix.parse().ok()?);
    }
    let address = literal(value)?;
    let prefix = if address.is_ipv4() { Ipv4Addr::BITS } else { Ipv6Addr::BITS };
    Network::new(address, prefix as u8)
}

fn normalize(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(ip) => ip.to_ipv4_mapped().map_or_else(|| ip.into(), Into::into),
        ip => ip,
    }
}

fn parse_ip(value: &str) -> Option<IpAddr> {
    let value = value.trim();
    if let Some(bracketed) = value.strip_prefix('[') {
        let (host, port) = bracketed.split_once(']')?;
        if !port.is_empty() && !port.strip_prefix(':').is_some_and(decimal) {
            return None;
        }
        return literal(host).map(normalize);
    }
    literal(value).map(normalize).or_else(|| {
        let (ip, port) = value.rsplit_once(':')?;
        if !decimal(port) {
            return None;
        }
        ip.parse::<Ipv4Addr>().ok().map(Into::into)
    })
}

fn literal(value: &str) -> Option<IpAddr> {
    if let Some((ip, zone)) = value.split_once('%') {
        if zone.is_empty() || !zone.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~')
        }) {
            return None;
        }
        return ip.parse::<Ipv6Addr>().ok().map(Into::into);
    }
    value.parse().ok()
}

fn decimal(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit())
}

pub(crate) async fn resolve_client_ip(
    State(resolver): State<ClientIpResolver>,
    mut request: Request,
    next: Next,
) -> Response {
    let peer = request.extensions().get::<ConnectInfo<SocketAddr>>().map(|info| info.0.ip());
    let ip = resolver.resolve(peer, request.headers());
    request.extensions_mut().insert(ip);
    next.run(request).await
}

#[cfg(test)]
#[path = "client_ip_tests.rs"]
mod tests;
