//! TS source: ~/projects/rakazo/apps/api/src/env.ts (`loadEnv`)
//! Wave 5 subset: only the bind address and database URL this binary reads
//! today. The remaining `AppEnv` fields (auth, sandbox, billing, messaging…)
//! are deferred with their route domains; env names stay unchanged.

use std::net::SocketAddr;

/// Bind defaults from TS `loadEnv`: `API_HOST` defaults to `127.0.0.1` and
/// `API_PORT` to `3100` (`source.API_PORT ?? 3100`).
pub const DEFAULT_API_HOST: &str = "127.0.0.1";
pub const DEFAULT_API_PORT: u16 = 3100;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppEnv {
    pub api_host: String,
    pub api_port: u16,
    /// `DATABASE_URL`. TS requires it at boot; this port treats it as optional
    /// so `/ready` can report the degraded shape before a database is wired.
    /// TODO(wave-5+): require it once the DB-backed procedures land.
    pub database_url: Option<String>,
}

impl AppEnv {
    pub fn from_process() -> Self {
        Self::from_vars(|key| std::env::var(key).ok())
    }

    pub fn from_vars<F: Fn(&str) -> Option<String>>(get: F) -> Self {
        let api_host = get("API_HOST")
            .filter(|v| !v.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_API_HOST.to_string());
        let api_port = get("API_PORT")
            .and_then(|v| v.trim().parse::<u16>().ok())
            .unwrap_or(DEFAULT_API_PORT);
        let database_url = get("DATABASE_URL").filter(|v| !v.trim().is_empty());
        Self {
            api_host,
            api_port,
            database_url,
        }
    }

    pub fn socket_addr(&self) -> SocketAddr {
        format!("{}:{}", self.api_host, self.api_port)
            .parse()
            .expect("API_HOST/API_PORT must form a valid socket address")
    }
}

impl Default for AppEnv {
    fn default() -> Self {
        Self {
            api_host: DEFAULT_API_HOST.to_string(),
            api_port: DEFAULT_API_PORT,
            database_url: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_match_ts_load_env() {
        let env = AppEnv::from_vars(|_| None);
        assert_eq!(env.api_host, "127.0.0.1");
        assert_eq!(env.api_port, 3100);
        assert_eq!(env.socket_addr().to_string(), "127.0.0.1:3100");
        assert_eq!(env.database_url, None);
    }

    #[test]
    fn reads_api_host_port_and_database_url() {
        let env = AppEnv::from_vars(|key| match key {
            "API_HOST" => Some("0.0.0.0".into()),
            "API_PORT" => Some("3101".into()),
            "DATABASE_URL" => Some("postgres://u:p@h/db".into()),
            _ => None,
        });
        assert_eq!(env.socket_addr().to_string(), "0.0.0.0:3101");
        assert_eq!(env.database_url.as_deref(), Some("postgres://u:p@h/db"));
    }
}
