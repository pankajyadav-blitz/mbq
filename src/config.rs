//! `~/.metabase/config.toml` and the `~/.metabase/env` credentials file.

use crate::error;
use crate::paths::{self, Paths};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const DEFAULT_BASE_URL: &str = "https://metabase.kaip.in";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Config {
    /// Metabase base URL. Links to any other host are refused.
    pub base_url: String,
    /// Database used when `--db` is not given (6 = nushop).
    pub default_db: i64,
    /// Your BigQuery daily scan limit, in GB. Resets at 00:00 in `timezone`.
    pub daily_limit_gb: f64,
    /// A single query above this many GB needs `--yes` and shows cheaper-query hints.
    pub warn_gb: f64,
    /// How long a result stays in the local cache (0 turns the cache off).
    pub cache_minutes: u64,
    /// Timeout for one query or export, in seconds.
    pub timeout_seconds: u64,
    /// Timeout for one metadata call during `catalog sync` (the big databases are slow).
    pub sync_timeout_seconds: u64,
    /// The day for the usage budget starts at midnight here.
    pub timezone: String,
    /// Retries for idempotent calls (metadata, estimate, login) and for dropped connections.
    pub max_retries: u32,
    /// Default date range, in days, the hint engine adds to unfiltered partitioned tables.
    pub hint_days: u32,
    /// The project the estimate endpoint dry-runs in. It has no project
    /// parameter, so 2-part names in other projects' databases are flagged.
    pub estimate_project: String,
    /// Live Mongo lookups for `diff-mongo` (read-only, indexed fields only).
    pub dbq_path: String,
    pub mongo_db_id: i64,
    /// `--to-slack` sends through this `inbox` binary.
    pub inbox_path: String,
    /// `--to-sheet` asks this command for a Google OAuth access token.
    pub sheets_token_command: String,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            base_url: DEFAULT_BASE_URL.to_string(),
            default_db: 6,
            daily_limit_gb: 100.0,
            warn_gb: 10.0,
            cache_minutes: 30,
            timeout_seconds: 300,
            sync_timeout_seconds: 900,
            timezone: "Asia/Kolkata".to_string(),
            max_retries: 3,
            hint_days: 30,
            estimate_project: "blitzscale-prod-project".to_string(),
            dbq_path: "~/.devtools/dbq".to_string(),
            mongo_db_id: 3,
            inbox_path: "inbox".to_string(),
            sheets_token_command: "gcloud auth print-access-token".to_string(),
        }
    }
}

impl Config {
    pub fn load(paths: &Paths) -> Result<Self> {
        let path = paths.config_file();
        let mut config = match std::fs::read_to_string(&path) {
            Ok(text) => toml::from_str::<Config>(&text)
                .map_err(|e| error::usage(format!("{} is not valid: {e}", path.display())))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Config::default(),
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        if let Ok(url) = std::env::var("MBQ_BASE_URL")
            && !url.trim().is_empty()
        {
            config.base_url = url;
        }
        config.base_url = config.base_url.trim_end_matches('/').to_string();
        config.validate()?;
        Ok(config)
    }

    pub fn validate(&self) -> Result<()> {
        if self.daily_limit_gb <= 0.0 {
            return Err(error::usage("daily_limit_gb must be above 0"));
        }
        if self.warn_gb <= 0.0 {
            return Err(error::usage("warn_gb must be above 0"));
        }
        if self.timezone.parse::<chrono_tz::Tz>().is_err() {
            return Err(error::usage(format!(
                "timezone {:?} is not an IANA zone (e.g. Asia/Kolkata)",
                self.timezone
            )));
        }
        url::Url::parse(&self.base_url)
            .map_err(|e| error::usage(format!("base_url {:?}: {e}", self.base_url)))?;
        Ok(())
    }

    pub fn tz(&self) -> chrono_tz::Tz {
        self.timezone.parse().unwrap_or(chrono_tz::Asia::Kolkata)
    }

    pub fn host(&self) -> String {
        url::Url::parse(&self.base_url)
            .ok()
            .and_then(|u| u.host_str().map(str::to_string))
            .unwrap_or_default()
    }

    pub fn render(&self) -> String {
        let body = toml::to_string_pretty(self).unwrap_or_default();
        format!(
            "# mbq config. Edit by hand or with `mbq config set <key> <value>`.\n\
             # daily_limit_gb: your BigQuery scan limit; the day resets at 00:00 in `timezone`.\n\
             # warn_gb: above this a query needs --yes. cache_minutes: 0 disables the result cache.\n\n{body}"
        )
    }

    pub fn save(&self, paths: &Paths) -> Result<()> {
        paths.ensure_root()?;
        paths::write_private(&paths.config_file(), self.render().as_bytes())
            .with_context(|| format!("writing {}", paths.config_file().display()))
    }

    pub fn keys() -> Vec<String> {
        let value = toml::Value::try_from(Config::default()).expect("config serializes");
        value
            .as_table()
            .map(|t| t.keys().cloned().collect())
            .unwrap_or_default()
    }

    /// Sets one key from its text form, keeping the value's type.
    pub fn set(&mut self, key: &str, raw: &str) -> Result<()> {
        let mut table = toml::Value::try_from(&*self)?
            .as_table()
            .cloned()
            .unwrap_or_default();
        let current = table.get(key).ok_or_else(|| {
            error::usage(format!(
                "unknown config key {key:?}; keys: {}",
                Config::keys().join(", ")
            ))
        })?;
        let value = match current {
            toml::Value::Integer(_) => toml::Value::Integer(
                raw.parse()
                    .map_err(|_| error::usage(format!("{key} needs a whole number")))?,
            ),
            toml::Value::Float(_) => toml::Value::Float(
                raw.parse()
                    .map_err(|_| error::usage(format!("{key} needs a number")))?,
            ),
            toml::Value::Boolean(_) => toml::Value::Boolean(
                raw.parse()
                    .map_err(|_| error::usage(format!("{key} needs true or false")))?,
            ),
            _ => toml::Value::String(raw.to_string()),
        };
        table.insert(key.to_string(), value);
        let updated: Config = toml::Value::Table(table).try_into()?;
        updated.validate()?;
        *self = updated;
        Ok(())
    }
}

/// `MB_USER` / `MB_PASS` from `~/.metabase/env`. Env vars of the same names win,
/// which is how CI and the tests pass credentials without a file.
#[derive(Clone)]
pub struct Credentials {
    pub user: String,
    pub pass: String,
}

impl std::fmt::Debug for Credentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Credentials")
            .field("user", &self.user)
            .field("pass", &"***")
            .finish()
    }
}

pub fn parse_env_file(text: &str) -> BTreeMap<String, String> {
    let mut values = BTreeMap::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").unwrap_or(line);
        if let Some((key, value)) = line.split_once('=') {
            let value = value.trim();
            let value = if let Some(inner) =
                value.strip_prefix('\'').and_then(|v| v.strip_suffix('\''))
            {
                // Shell single-quote escaping: 'it'\''s' is it's.
                inner.replace(r"'\''", "'")
            } else if let Some(inner) = value.strip_prefix('"').and_then(|v| v.strip_suffix('"')) {
                inner.to_string()
            } else {
                value.to_string()
            };
            values.insert(key.trim().to_string(), value);
        }
    }
    values
}

impl Credentials {
    pub fn load(paths: &Paths) -> Result<Self> {
        let from_env = (std::env::var("MB_USER").ok(), std::env::var("MB_PASS").ok());
        let (user, pass) = match from_env {
            (Some(user), Some(pass)) if !user.is_empty() && !pass.is_empty() => (user, pass),
            _ => {
                let path = paths.env_file();
                let text = std::fs::read_to_string(&path).map_err(|_| {
                    error::auth(format!(
                        "no credentials: {} is missing. Run `mbq init`.",
                        path.display()
                    ))
                })?;
                let values = parse_env_file(&text);
                let user = values.get("MB_USER").cloned().unwrap_or_default();
                let pass = values.get("MB_PASS").cloned().unwrap_or_default();
                if user.is_empty() || pass.is_empty() {
                    return Err(error::auth(format!(
                        "{} must set MB_USER and MB_PASS. Run `mbq init`.",
                        path.display()
                    )));
                }
                (user, pass)
            }
        };
        crate::redact::register(&pass);
        Ok(Self { user, pass })
    }

    /// Writes the env file (0600), quoting values so the shell-style file stays
    /// readable by `mb.py` and `source`.
    pub fn save(&self, paths: &Paths) -> Result<()> {
        paths.ensure_root()?;
        let quote = |value: &str| format!("'{}'", value.replace('\'', r"'\''"));
        let text = format!(
            "MB_USER={}\nMB_PASS={}\n",
            quote(&self.user),
            quote(&self.pass)
        );
        paths::write_private(&paths.env_file(), text.as_bytes())
            .with_context(|| format!("writing {}", paths.env_file().display()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_match_the_spec() {
        let c = Config::default();
        assert_eq!(c.default_db, 6);
        assert_eq!(c.daily_limit_gb, 100.0);
        assert_eq!(c.warn_gb, 10.0);
        assert_eq!(c.cache_minutes, 30);
        assert_eq!(c.timeout_seconds, 300);
        assert_eq!(c.timezone, "Asia/Kolkata");
    }

    #[test]
    fn set_keeps_types_and_validates() {
        let mut c = Config::default();
        c.set("warn_gb", "5").unwrap();
        assert_eq!(c.warn_gb, 5.0);
        c.set("default_db", "23").unwrap();
        assert_eq!(c.default_db, 23);
        assert!(c.set("default_db", "x").is_err());
        assert!(c.set("timezone", "Mars/Base").is_err());
        assert!(c.set("nope", "1").is_err());
    }

    #[test]
    fn config_round_trips_and_fills_missing_keys() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::at(dir.path());
        std::fs::write(paths.config_file(), "warn_gb = 3.5\n").unwrap();
        let c = Config::load(&paths).unwrap();
        assert_eq!(c.warn_gb, 3.5);
        assert_eq!(c.daily_limit_gb, 100.0);
        c.save(&paths).unwrap();
        assert_eq!(Config::load(&paths).unwrap(), c);
    }

    #[test]
    fn env_file_parsing_handles_quotes_and_export() {
        let v = parse_env_file("# c\nMB_USER='a@b.co'\nexport MB_PASS=\"p=w'd\"\nX=plain\n");
        assert_eq!(v["MB_USER"], "a@b.co");
        assert_eq!(v["MB_PASS"], "p=w'd");
        assert_eq!(v["X"], "plain");
    }

    #[test]
    fn credentials_save_is_private_and_reloads() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::at(dir.path());
        let creds = Credentials {
            user: "me@x.co".into(),
            pass: "it's-secret".into(),
        };
        creds.save(&paths).unwrap();
        assert!(!crate::paths::is_too_open(&paths.env_file()));
        let values = parse_env_file(&std::fs::read_to_string(paths.env_file()).unwrap());
        assert_eq!(values["MB_USER"], "me@x.co");
        assert_eq!(values["MB_PASS"], "it's-secret");
        assert!(format!("{creds:?}").contains("***"));
        assert!(!format!("{creds:?}").contains("secret"));
    }
}
