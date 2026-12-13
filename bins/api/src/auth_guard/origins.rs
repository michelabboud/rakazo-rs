//! Trusted browser origins for the product guard, shared with the TypeScript configuration.

use std::{
    collections::HashSet,
    env, io,
    net::{Ipv4Addr, Ipv6Addr},
    sync::Arc,
};

use axum::http::{
    HeaderMap,
    header::{COOKIE, ORIGIN},
};
use url::{Host, Url};

pub(crate) const DEFAULT_WEB_ORIGIN: &str = "http://127.0.0.1:5173";
const DEFAULT_API_ORIGIN: &str = "http://127.0.0.1:3100";
pub(crate) const NATIVE_ORIGIN_PREFIX: &str = "rakazo://";
const EXPO_WEB_PORTS: [u16; 2] = [8081, 19006];
const LOOPBACK_HOSTS: &[&str] = &["localhost", "127.0.0.1", "[::1]"];
const SHARED_NETWORK_METADATA_IP: Ipv4Addr = Ipv4Addr::new(100, 100, 100, 200);
const AWS_METADATA_IPV6: Ipv6Addr = Ipv6Addr::new(0xfd00, 0x0ec2, 0, 0, 0, 0, 0, 0x0254);

// Static text, so a warning can never carry a configured value.
const INVALID_API_URL: &str = "ignoring invalid API_URL";
const INVALID_EXTRA_ORIGIN: &str = "ignoring invalid RAKAZO_EXTRA_AUTH_ORIGINS entry";
const DEVELOPMENT_WEB_ORIGIN: &str = "WEB_ORIGIN and RAKAZO_WEB_ORIGIN are unset or blank. Using the development web origin. \
     Browsers on any other origin will be refused when using session cookies unless that origin is separately trusted";

#[derive(Clone)]
pub(crate) struct TrustedOrigins(Arc<HashSet<String>>);

impl TrustedOrigins {
    pub(crate) fn from_process() -> io::Result<Self> {
        let (origins, warnings) = Self::load(|key| match env::var(key) {
            Ok(value) => Ok(Some(value)),
            Err(env::VarError::NotPresent) => Ok(None),
            Err(env::VarError::NotUnicode(_)) => Err(()),
        })
        .map_err(|setting| {
            let expected = match setting {
                "WEB_ORIGIN" | "RAKAZO_WEB_ORIGIN" | "BETTER_AUTH_URL" => "an absolute HTTP(S) URL",
                _ => "valid Unicode",
            };
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{setting} must be {expected}"),
            )
        })?;
        for warning in warnings {
            tracing::warn!("{warning}");
        }
        Ok(origins)
    }

    pub(crate) fn from_vars(
        get: impl Fn(&'static str) -> Result<Option<String>, ()>,
    ) -> Result<Self, &'static str> {
        Self::load(get).map(|(origins, _)| origins)
    }

    /// Returns the origins with the warnings to log, or the name of the setting that is invalid.
    fn load(
        get: impl Fn(&'static str) -> Result<Option<String>, ()>,
    ) -> Result<(Self, Vec<&'static str>), &'static str> {
        let mut warnings = Vec::new();
        let read = |key| get(key).map_err(|()| key);
        let (web_setting, web) = match nonblank(read("WEB_ORIGIN")?) {
            Some(web) => ("WEB_ORIGIN", Some(web)),
            None => match nonblank(read("RAKAZO_WEB_ORIGIN")?) {
                Some(web) => ("RAKAZO_WEB_ORIGIN", Some(web)),
                None => ("WEB_ORIGIN", None),
            },
        };
        let web_url = web
            .as_deref()
            .unwrap_or(DEFAULT_WEB_ORIGIN)
            .trim()
            .trim_end_matches('/');
        let mut origins = HashSet::new();
        add_origin_variants(&mut origins, web_url).ok_or(web_setting)?;
        if let Some(auth) = nonblank(read("BETTER_AUTH_URL")?) {
            add_origin_variants(&mut origins, auth.trim().trim_end_matches('/'))
                .ok_or("BETTER_AUTH_URL")?;
        }
        let api_valid = match get("API_URL") {
            Ok(api) => {
                let api = api.as_deref().unwrap_or(DEFAULT_API_ORIGIN).trim();
                api.is_empty() || add_origin_variants(&mut origins, api).is_some()
            }
            Err(()) => false,
        };
        if !api_valid {
            warnings.push(INVALID_API_URL);
        }

        if read("NODE_ENV")?.as_deref() != Some("production") {
            for port in EXPO_WEB_PORTS {
                for host in LOOPBACK_HOSTS {
                    origins.insert(format!("http://{host}:{port}"));
                }
            }
        }

        if let Some(extra) = read("RAKAZO_EXTRA_AUTH_ORIGINS")? {
            for entry in extra
                .split(|c: char| c == ',' || c.is_whitespace())
                .filter(|s| !s.is_empty())
            {
                if let Some(origin) = extra_origin(entry) {
                    origins.insert(origin);
                } else {
                    warnings.push(INVALID_EXTRA_ORIGIN);
                }
            }
        }
        if web.is_none() {
            warnings.push(DEVELOPMENT_WEB_ORIGIN);
        }
        Ok((Self(Arc::new(origins)), warnings))
    }

    pub(crate) fn contains_http_origin(&self, url: &Url) -> bool {
        matches!(url.scheme(), "http" | "https")
            && self.0.contains(&url.origin().ascii_serialization())
    }

    pub(super) fn refuses_cookie_request(&self, headers: &HeaderMap) -> bool {
        headers.contains_key(COOKIE) && self.refuses_origin(headers)
    }

    pub(crate) fn refuses_origin(&self, headers: &HeaderMap) -> bool {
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
        })
        .unwrap();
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
        let trusted = TrustedOrigins::from_vars(|_| Ok(None)).unwrap();
        for port in [5173, 3100, 8081, 19006] {
            for host in LOOPBACK_HOSTS {
                assert!(trusted.allows(&format!("http://{host}:{port}")));
            }
        }
        let alias = TrustedOrigins::from_vars(|key| {
            Ok((key == "RAKAZO_WEB_ORIGIN").then(|| "https://alias.example.test".to_owned()))
        })
        .unwrap();
        assert!(alias.allows("https://alias.example.test"));
    }

    #[test]
    fn blank_or_malformed_api_url_leaves_other_origins_available() {
        for api in [" \t", "https://fixture@invalid.example.test:invalid"] {
            let trusted = TrustedOrigins::from_vars(|key| {
                Ok(match key {
                    "WEB_ORIGIN" => Some("https://app.example.test"),
                    "BETTER_AUTH_URL" => Some("https://auth.example.test"),
                    "API_URL" => Some(api),
                    _ => None,
                }
                .map(str::to_owned))
            })
            .unwrap();
            assert!(trusted.allows("https://app.example.test"));
            assert!(trusted.allows("https://auth.example.test"));
            assert!(!trusted.allows(DEFAULT_API_ORIGIN));
        }
    }

    #[test]
    fn blank_web_uses_alias_and_blank_auth_uses_web() {
        let trusted = TrustedOrigins::from_vars(|key| {
            Ok(match key {
                "WEB_ORIGIN" | "BETTER_AUTH_URL" => Some(" \t"),
                "RAKAZO_WEB_ORIGIN" => Some("https://alias.example.test"),
                _ => None,
            }
            .map(str::to_owned))
        })
        .unwrap();
        assert!(trusted.allows("https://alias.example.test"));
        assert!(!trusted.allows(DEFAULT_WEB_ORIGIN));
    }

    #[test]
    fn warnings_name_the_ignored_or_missing_setting() {
        let warnings = |vars: &[(&str, &str)]| {
            TrustedOrigins::load(|key| {
                Ok(vars.iter().find(|(name, _)| *name == key).map(|(_, value)| (*value).to_owned()))
            })
            .unwrap()
            .1
        };
        let web = ("WEB_ORIGIN", "https://app.example.test");
        assert!(warnings(&[web]).is_empty());
        assert!(warnings(&[web, ("API_URL", " \t")]).is_empty());
        assert_eq!(warnings(&[web, ("API_URL", "not a URL")]), [INVALID_API_URL]);
        assert_eq!(
            warnings(&[web, ("RAKAZO_EXTRA_AUTH_ORIGINS", "https://ok.example.test, nonsense")]),
            [INVALID_EXTRA_ORIGIN]
        );
        assert_eq!(warnings(&[]), [DEVELOPMENT_WEB_ORIGIN]);
        assert_eq!(warnings(&[("WEB_ORIGIN", " ")]), [DEVELOPMENT_WEB_ORIGIN]);
    }

    #[test]
    fn malformed_required_origin_names_the_setting() {
        for setting in ["WEB_ORIGIN", "RAKAZO_WEB_ORIGIN", "BETTER_AUTH_URL"] {
            let result = TrustedOrigins::from_vars(|key| {
                Ok((key == setting).then(|| "not a URL".to_owned()))
            });
            assert_eq!(result.err(), Some(setting));
        }
    }

    #[test]
    fn refuses_ambiguous_or_malformed_origin_headers_for_cookie_requests() {
        let trusted = TrustedOrigins::from_vars(|_| Ok(None)).unwrap();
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
