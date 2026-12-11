//! TS source: ~/projects/rakazo/apps/cli/src/config.ts
//!
//! The server and key to use: environment (`RAKAZO_URL` /
//! `RAKAZO_API_KEY`) first, then what `rakazo login` saved at
//! `$XDG_CONFIG_HOME/rakazo/config.json` (default `~/.config/...`).
//! A saved key goes only to the server it was saved for, and the saved
//! file is written readable by this user only (dir 0700, file 0600,
//! replaced atomically) since the key acts as its owner.

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::client::CliError;

/// The saved login: server URL (no trailing slashes) and API key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct CliConfig {
    pub(crate) url: String,
    pub(crate) key: String,
}

/// What `load_config` reads: the environment it consults and the home it
/// falls back to. Constructed from the process environment in production
/// and from literals in tests (the TS functions take an env object too).
#[derive(Debug, Clone)]
pub(crate) struct ConfigEnv {
    pub(crate) xdg_config_home: Option<String>,
    pub(crate) home: PathBuf,
    pub(crate) rakazo_url: Option<String>,
    pub(crate) rakazo_api_key: Option<String>,
}

impl ConfigEnv {
    pub(crate) fn from_process_env() -> Self {
        Self {
            xdg_config_home: std::env::var("XDG_CONFIG_HOME").ok(),
            home: std::env::var_os("HOME").map_or_else(PathBuf::new, PathBuf::from),
            rakazo_url: std::env::var("RAKAZO_URL").ok(),
            rakazo_api_key: std::env::var("RAKAZO_API_KEY").ok(),
        }
    }
}

/// Partial saved file: a hand-edited or older config may lack a field.
#[derive(Debug, Default, Deserialize)]
struct PartialConfig {
    url: Option<String>,
    key: Option<String>,
}

/// TS truthiness for strings: `""` counts as absent.
fn nonempty(value: Option<&str>) -> Option<&str> {
    value.filter(|value| !value.is_empty())
}

/// TS `url.replace(/\/+$/, "")`.
pub(crate) fn strip_trailing_slashes(url: &str) -> String {
    url.trim_end_matches('/').to_string()
}

pub(crate) fn config_path(env: &ConfigEnv) -> PathBuf {
    let base = match nonempty(env.xdg_config_home.as_deref()) {
        Some(xdg) => PathBuf::from(xdg),
        None => env.home.join(".config"),
    };
    base.join("rakazo").join("config.json")
}

/// The server and key to use: environment first, then what `rakazo login`
/// saved. The environment alone is enough; a broken saved file must not
/// stand in its way. A saved key is used only when the environment names
/// no server or names the same one it was saved for.
pub(crate) fn load_config(env: &ConfigEnv) -> Result<Option<CliConfig>, CliError> {
    let env_url = nonempty(env.rakazo_url.as_deref());
    let env_key = nonempty(env.rakazo_api_key.as_deref());
    if let (Some(url), Some(key)) = (env_url, env_key) {
        return Ok(Some(CliConfig {
            url: strip_trailing_slashes(url),
            key: key.to_string(),
        }));
    }
    let mut saved = PartialConfig::default();
    match fs::read_to_string(config_path(env)) {
        Ok(text) => {
            // TS propagates a JSON syntax error (only ENOENT is tolerated).
            saved = serde_json::from_str(&text)?;
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(CliError::from(error)),
    }
    let url = env_url.or_else(|| nonempty(saved.url.as_deref()));
    // A saved key goes only to the server it was saved for.
    let same_server = match env_url {
        None => true,
        Some(url) => strip_trailing_slashes(url) == saved.url.as_deref().unwrap_or_default(),
    };
    let key = env_key.or_else(|| {
        if same_server {
            nonempty(saved.key.as_deref())
        } else {
            None
        }
    });
    Ok(match (url, key) {
        (Some(url), Some(key)) => Some(CliConfig {
            url: strip_trailing_slashes(url),
            key: key.to_string(),
        }),
        _ => None,
    })
}

/// Save the login, readable by this user only. The directory is forced to
/// 0700 (a mode given on creation leaves an existing folder as open as it
/// was) and a fresh 0600 file replaces the old one, so the key never sits
/// in a file others can read. Returns the file written.
pub(crate) fn save_config(config: &CliConfig, env: &ConfigEnv) -> Result<PathBuf, CliError> {
    let file = config_path(env);
    let dir: &Path = file.parent().expect("config path has a parent directory");
    fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }
    let fresh = file.with_file_name(format!("config.json.{}.tmp", std::process::id()));
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    {
        use std::io::Write;
        let mut tmp = options.open(&fresh)?;
        tmp.write_all(format!("{}\n", serde_json::to_string_pretty(config)?).as_bytes())?;
    }
    fs::rename(&fresh, &file)?;
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    static COUNTER: AtomicU32 = AtomicU32::new(0);

    fn temp_env(extra: &[(&str, &str)]) -> (PathBuf, ConfigEnv) {
        let unique = format!(
            "rakazo-cli-test-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        );
        let base = std::env::temp_dir().join(unique);
        let mut env = ConfigEnv {
            xdg_config_home: Some(base.to_string_lossy().into_owned()),
            home: base.clone(),
            rakazo_url: None,
            rakazo_api_key: None,
        };
        for (name, value) in extra {
            match *name {
                "RAKAZO_URL" => env.rakazo_url = Some((*value).to_string()),
                "RAKAZO_API_KEY" => env.rakazo_api_key = Some((*value).to_string()),
                _ => panic!("unexpected env override {name}"),
            }
        }
        (base, env)
    }

    fn cleanup(base: &Path) {
        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn config_path_uses_xdg_then_home_config() {
        let mut env = ConfigEnv {
            xdg_config_home: Some("/xdg".to_string()),
            home: PathBuf::from("/home/tester"),
            rakazo_url: None,
            rakazo_api_key: None,
        };
        assert_eq!(config_path(&env), PathBuf::from("/xdg/rakazo/config.json"));
        env.xdg_config_home = None;
        assert_eq!(
            config_path(&env),
            PathBuf::from("/home/tester/.config/rakazo/config.json")
        );
        env.xdg_config_home = Some(String::new());
        assert_eq!(
            config_path(&env),
            PathBuf::from("/home/tester/.config/rakazo/config.json")
        );
    }

    // TS config.test.ts: saves the key readable by this user only, even
    // over an open file.
    #[cfg(unix)]
    #[test]
    fn saves_key_readable_by_this_user_only_even_over_an_open_file() {
        use std::os::unix::fs::PermissionsExt;
        let (base, env) = temp_env(&[]);
        let file = config_path(&env);
        let dir = file.parent().unwrap();
        fs::create_dir_all(dir).unwrap();
        fs::set_permissions(dir, fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(&file, "{}").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();

        let saved = save_config(
            &CliConfig {
                url: "https://rakazo.example.test".to_string(),
                key: "rkz_key".to_string(),
            },
            &env,
        )
        .unwrap();

        assert_eq!(saved, file);
        assert_eq!(
            fs::metadata(&file).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            fs::metadata(dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            load_config(&env).unwrap(),
            Some(CliConfig {
                url: "https://rakazo.example.test".to_string(),
                key: "rkz_key".to_string(),
            })
        );
        cleanup(&base);
    }

    // TS config.test.ts: uses the environment alone, whatever the saved
    // file holds (here: not JSON at all).
    #[test]
    fn uses_environment_alone_whatever_the_saved_file_holds() {
        let (base, save_env) = temp_env(&[]);
        fs::create_dir_all(config_path(&save_env).parent().unwrap()).unwrap();
        fs::write(config_path(&save_env), "not json").unwrap();
        let env = ConfigEnv {
            rakazo_url: Some("https://rakazo.example.test/".to_string()),
            rakazo_api_key: Some("rkz_env".to_string()),
            ..save_env
        };
        assert_eq!(
            load_config(&env).unwrap(),
            Some(CliConfig {
                url: "https://rakazo.example.test".to_string(),
                key: "rkz_env".to_string(),
            })
        );
        cleanup(&base);
    }

    // TS config.test.ts: never sends a saved key to a server only the
    // environment names; the same server (modulo trailing slashes) is fine.
    #[test]
    fn never_sends_saved_key_to_a_server_only_the_environment_names() {
        let (base, save_env) = temp_env(&[]);
        save_config(
            &CliConfig {
                url: "https://rakazo.example.test".to_string(),
                key: "rkz_saved".to_string(),
            },
            &save_env,
        )
        .unwrap();

        let other = ConfigEnv {
            rakazo_url: Some("https://other.example.test".to_string()),
            ..save_env.clone()
        };
        assert_eq!(load_config(&other).unwrap(), None);

        let same = ConfigEnv {
            rakazo_url: Some("https://rakazo.example.test/".to_string()),
            ..save_env
        };
        assert_eq!(
            load_config(&same).unwrap(),
            Some(CliConfig {
                url: "https://rakazo.example.test".to_string(),
                key: "rkz_saved".to_string(),
            })
        );
        cleanup(&base);
    }

    #[test]
    fn missing_file_and_no_env_is_none() {
        let (base, env) = temp_env(&[]);
        assert_eq!(load_config(&env).unwrap(), None);
        cleanup(&base);
    }

    #[test]
    fn env_key_alone_pairs_with_saved_url_for_same_server() {
        let (base, save_env) = temp_env(&[]);
        save_config(
            &CliConfig {
                url: "https://rakazo.example.test".to_string(),
                key: "rkz_saved".to_string(),
            },
            &save_env,
        )
        .unwrap();
        let env = ConfigEnv {
            rakazo_api_key: Some("rkz_env".to_string()),
            ..save_env
        };
        assert_eq!(
            load_config(&env).unwrap(),
            Some(CliConfig {
                url: "https://rakazo.example.test".to_string(),
                key: "rkz_env".to_string(),
            })
        );
        cleanup(&base);
    }
}
