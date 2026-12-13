//! Trusted browser origins for the product guard, shared with the TypeScript configuration.

use std::{
    collections::HashSet,
    env,
    net::{Ipv4Addr, Ipv6Addr},
    sync::Arc,
};

use axum::http::{
    HeaderMap,
    header::{COOKIE, ORIGIN},
};
use url::{Host, Url};

const DEFAULT_WEB_ORIGIN: &str = "http://127.0.0.1:5173";
const DEFAULT_API_ORIGIN: &str = "http://127.0.0.1:3100";
const NATIVE_ORIGIN_PREFIX: &str = "rakazo://";
const EXPO_WEB_PORTS: [u16; 2] = [8081, 19006];
const LOOPBACK_HOSTS: &[&str] = &["localhost", "127.0.0.1", "[::1]"];
const SHARED_NETWORK_METADATA_IP: Ipv4Addr = Ipv4Addr::new(100, 100, 100, 200);
const AWS_METADATA_IPV6: Ipv6Addr = Ipv6Addr::new(0xfd00, 0x0ec2, 0, 0, 0, 0, 0, 0x0254);

#[derive(Clone, Default)]
pub(super) struct TrustedOrigins(Arc<HashSet<String>>);

impl TrustedOrigins {
    pub(super) fn from_process() -> Self {
        Self::from_vars(|key| match env::var(key) {
            Ok(value) => Ok(Some(value)),
            Err(env::VarError::NotPresent) => Ok(None),
            Err(env::VarError::NotUnicode(_)) => Err(()),
        })
    }

    fn from_vars(get: impl Fn(&'static str) -> Result<Option<String>, ()>) -> Self {
        Self::load(|key| get(key).map_err(|()| key)).unwrap_or_else(|setting| {
            tracing::error!(
                setting,
                "invalid trusted-origin configuration; refusing cookie requests with HTTP origins"
            );
            Self::default()
        })
    }

    fn load(
        get: impl Fn(&'static str) -> Result<Option<String>, &'static str>,
    ) -> Result<Self, &'static str> {
        let (web_setting, web) = match nonblank(get("WEB_ORIGIN")?) {
            Some(web) => ("WEB_ORIGIN", web),
            None => match nonblank(get("RAKAZO_WEB_ORIGIN")?) {
                Some(web) => ("RAKAZO_WEB_ORIGIN", web),
                None => ("WEB_ORIGIN", DEFAULT_WEB_ORIGIN.to_owned()),
            },
        };
        let web = web.trim().trim_end_matches('/');
        let auth = nonblank(get("BETTER_AUTH_URL")?);
        let auth = auth
            .as_deref()
            .map(str::trim)
            .unwrap_or(web)
            .trim_end_matches('/');
        let api = get("API_URL")?.unwrap_or_else(|| DEFAULT_API_ORIGIN.into());
        let mut origins = HashSet::new();
        for (key, value) in [
            (web_setting, web),
            ("API_URL", &api),
            ("BETTER_AUTH_URL", auth),
        ] {
            add_origin_variants(&mut origins, value).ok_or(key)?;
        }

        if get("NODE_ENV")?.as_deref() != Some("production") {
            for port in EXPO_WEB_PORTS {
                for host in LOOPBACK_HOSTS {
                    origins.insert(format!("http://{host}:{port}"));
                }
            }
        }

        if let Some(extra) = get("RAKAZO_EXTRA_AUTH_ORIGINS")? {
            for entry in extra
                .split(|c: char| c == ',' || c.is_whitespace())
                .filter(|s| !s.is_empty())
            {
                if let Some(origin) = extra_origin(entry) {
                    origins.insert(origin);
                } else {
                    tracing::warn!("ignoring invalid RAKAZO_EXTRA_AUTH_ORIGINS entry");
                }
            }
        }
        Ok(Self(Arc::new(origins)))
    }

    pub(super) fn refuses_cookie_request(&self, headers: &HeaderMap) -> bool {
        if !headers.contains_key(COOKIE) {
            return false;
        }
        let mut origins = headers.get_all(ORIGIN).iter();
        let Some(origin) = origins.next() else {
            return false;
        };
        origins.next().is_some() || !origin.to_str().is_ok_and(|value| self.allows(value))
    }

    fn allows(&self, origin: &str) -> bool {
        let origin = origin.trim_matches([' ', '\t']);
        origin.is_empty() || origin.starts_with(NATIVE_ORIGIN_PREFIX) || self.0.contains(origin)
    }
}

fn nonblank(value: Option<String>) -> Option<String> {
    value.filter(|value| !value.trim().is_empty())
}

fn add_origin_variants(origins: &mut HashSet<String>, configured: &str) -> Option<()> {
    let mut url = Url::parse(configured).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    origins.insert(configured.to_owned());
    origins.insert(url.origin().ascii_serialization());
    if url
        .host_str()
        .is_some_and(|host| LOOPBACK_HOSTS.contains(&host))
    {
        for host in LOOPBACK_HOSTS {
            url.set_host(Some(host)).ok()?;
            origins.insert(url.origin().ascii_serialization());
        }
    }
    Some(())
}

fn extra_origin(value: &str) -> Option<String> {
    let url = Url::parse(value).ok()?;
    if url.path() != "/"
        || url.query().is_some()
        || url.fragment().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return None;
    }
    match url.scheme() {
        "https" => Some(url.origin().ascii_serialization()),
        "http" if url.host().is_some_and(is_private_host) => {
            Some(url.origin().ascii_serialization())
        }
        _ => None,
    }
}

fn is_private_host(host: Host<&str>) -> bool {
    match host {
        Host::Domain(host) => {
            host == "localhost" || host.ends_with(".localhost") || host.ends_with(".local")
        }
        Host::Ipv4(ip) => {
            let [first, second, ..] = ip.octets();
            ip.is_loopback()
                || ip.is_private()
                || (first == 100
                    && (64..=127).contains(&second)
                    && ip != SHARED_NETWORK_METADATA_IP)
        }
        Host::Ipv6(ip) => ip.is_loopback() || (ip.is_unique_local() && ip != AWS_METADATA_IPV6),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    #[test]
    fn configured_origins_match_typescript() {
        let trusted = TrustedOrigins::from_vars(|key| {
            Ok(match key {
                "WEB_ORIGIN" => Some(" https://APP.example.test:443/path/// "),
                "RAKAZO_WEB_ORIGIN" => Some("https://alias.example.test"),
                "API_URL" => Some("https://api.example.test"),
                "BETTER_AUTH_URL" => Some("https://auth.example.test/"),
                "NODE_ENV" => Some("production"),
                "RAKAZO_EXTRA_AUTH_ORIGINS" => Some(concat!(
                    "https://extra.example.test/ http://10.0.0.1:9000,http://localhost:9876 ",
                    "http://192.0.2.1 http://169.254.169.254 http://100.100.100.200 ",
                    "http://[fd00:ec2::254] http://prefix.example.local ",
                    "https://credentials:fixture@rejected.example.test https://path.example.test/path"
                )),
                _ => None,
            }.map(str::to_owned))
        });
        for origin in [
            "https://app.example.test",
            "https://api.example.test",
            "https://auth.example.test",
            "https://extra.example.test",
            "http://10.0.0.1:9000",
            "http://localhost:9876",
            "http://prefix.example.local",
            "",
            "rakazo://",
            "rakazo://mobile",
        ] {
            assert!(trusted.allows(origin), "{origin}");
        }
        for origin in [
            "https://alias.example.test",
            "http://127.0.0.1:9876",
            "http://[::1]:9876",
            "http://localhost:8081",
            "http://localhost:19006",
            "exp://localhost:8081",
            "https://app.example.test.evil.test",
            "http://192.0.2.1",
            "http://169.254.169.254",
            "http://100.100.100.200",
            "http://[fd00:ec2::254]",
            "https://rejected.example.test",
            "https://path.example.test",
            "null",
        ] {
            assert!(!trusted.allows(origin), "{origin}");
        }
    }

    #[test]
    fn defaults_include_typescript_loopback_variants_and_development_origins() {
        let trusted = TrustedOrigins::from_vars(|_| Ok(None));
        for port in [5173, 3100, 8081, 19006] {
            for host in LOOPBACK_HOSTS {
                assert!(trusted.allows(&format!("http://{host}:{port}")));
            }
        }
        let alias = TrustedOrigins::from_vars(|key| {
            Ok((key == "RAKAZO_WEB_ORIGIN").then(|| "https://alias.example.test".to_owned()))
        });
        assert!(alias.allows("https://alias.example.test"));
    }

    #[test]
    fn invalid_configuration_fails_closed_for_http_origins() {
        let trusted = TrustedOrigins::from_vars(|key| {
            Ok((key == "BETTER_AUTH_URL").then(|| "not a URL".to_owned()))
        });
        assert!(!trusted.allows(DEFAULT_WEB_ORIGIN));
        assert!(!trusted.allows(DEFAULT_API_ORIGIN));
        assert!(trusted.allows(NATIVE_ORIGIN_PREFIX));
        assert!(trusted.allows(""));
    }

    #[test]
    fn refuses_ambiguous_or_malformed_origin_headers_for_cookie_requests() {
        let trusted = TrustedOrigins::from_vars(|_| Ok(None));
        let mut headers = HeaderMap::new();
        headers.insert(ORIGIN, HeaderValue::from_static(DEFAULT_WEB_ORIGIN));
        headers.append(ORIGIN, HeaderValue::from_static(DEFAULT_API_ORIGIN));
        assert!(!trusted.refuses_cookie_request(&headers));
        headers.insert(COOKIE, HeaderValue::from_static("fixture=1"));
        assert!(trusted.refuses_cookie_request(&headers));
        headers.insert(ORIGIN, HeaderValue::from_bytes(b"\xff").unwrap());
        assert!(trusted.refuses_cookie_request(&headers));
        headers.remove(ORIGIN);
        assert!(!trusted.refuses_cookie_request(&headers));
    }
}
