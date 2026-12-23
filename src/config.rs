//! Settings, read from environment variables (and an optional .env file when
//! running outside Docker). The README's settings table documents them.
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::log::Level;
use crate::watcher::ActiveHours;
use crate::yoto::endpoints::Endpoints;

pub const PLACEHOLDER_CLIENT_ID: &str = "your-client-id-here";
pub const TOKEN_FILE_NAME: &str = ".refresh_token";
pub const DEFAULT_REDIRECT_URI: &str = "http://127.0.0.1:8787/callback";
/// Yoto only grants the scopes requested here (ticking them on the app is
/// not enough), and the watcher must list players and send them commands.
pub const DEFAULT_SCOPES: &str =
    "openid profile offline_access family:devices:view family:devices:control";
pub const DEFAULT_LOGIN_BIND: &str = "127.0.0.1";

#[derive(Clone, Debug)]
pub struct Config {
    pub client_id: String,
    pub data_dir: PathBuf,
    pub sleep_minutes: u64,
    /// VOLUME_PERCENT: set the player's volume to this (1-100) with each
    /// timer. None (blank) never touches the volume.
    pub volume_percent: Option<u8>,
    /// Lower-cased player names or device ids; empty means every player.
    pub players: BTreeSet<String>,
    pub active_hours: Option<ActiveHours>,
    pub dry_run: bool,
    pub cooldown: Duration,
    pub connect_timeout: Duration,
    pub retry: Duration,
    pub log_level: Level,
    /// Login only: the callback URL registered on the Yoto app.
    pub redirect_uri: String,
    /// Login only: OAuth scopes to ask for.
    pub scopes: String,
    /// Login only: the address the callback listener binds to.
    pub login_bind: String,
    pub endpoints: Endpoints,
}

impl Config {
    pub fn token_file(&self) -> PathBuf {
        self.data_dir.join(TOKEN_FILE_NAME)
    }

    pub fn sleep_seconds(&self) -> u64 {
        self.sleep_minutes.saturating_mul(60)
    }

    pub fn from_env() -> Result<Config, String> {
        Config::from_lookup(|k| std::env::var(k).ok())
    }

    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Result<Config, String> {
        let val = |k: &str| get(k).map(|v| v.trim().to_string()).unwrap_or_default();
        let int = |k: &str, default: u64, min: u64| -> Result<u64, String> {
            let raw = val(k);
            if raw.is_empty() {
                return Ok(default);
            }
            let n: i64 = raw
                .parse()
                .map_err(|_| format!("{k} must be a whole number, got {raw:?}"))?;
            u64::try_from(n)
                .ok()
                .filter(|n| *n >= min)
                .ok_or_else(|| format!("{k} must be at least {min}, got {n}"))
        };

        let volume_percent = match val("VOLUME_PERCENT") {
            v if v.is_empty() => None,
            _ => {
                let n = int("VOLUME_PERCENT", 0, 1)?;
                if n > 100 {
                    return Err(format!("VOLUME_PERCENT must be at most 100, got {n}"));
                }
                Some(n as u8)
            }
        };

        let client_id = val("YOTO_CLIENT_ID");
        if client_id.is_empty() || client_id == PLACEHOLDER_CLIENT_ID {
            return Err(
                "YOTO_CLIENT_ID is not set. Create an app at https://dashboard.yoto.dev \
                        and put its client ID in .env (see the README)."
                    .into(),
            );
        }
        let log_raw = val("LOG_LEVEL");
        let log_level = Level::parse(&log_raw).ok_or_else(|| {
            format!("LOG_LEVEL {log_raw:?} is not one of DEBUG, INFO, WARNING, ERROR")
        })?;
        let or_default = |k: &str, default: &str| match val(k) {
            v if v.is_empty() => default.to_string(),
            v => v,
        };
        let data_dir = PathBuf::from(or_default("DATA_DIR", "./data"));
        let flag = |k: &str| {
            matches!(
                val(k).to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        };

        Ok(Config {
            client_id,
            data_dir,
            sleep_minutes: int("SLEEP_MINUTES", 90, 1)?,
            volume_percent,
            players: val("PLAYERS")
                .split(',')
                .map(|p| p.trim().to_lowercase())
                .filter(|p| !p.is_empty())
                .collect(),
            active_hours: ActiveHours::parse(&val("ACTIVE_HOURS"))?,
            dry_run: flag("DRY_RUN"),
            cooldown: Duration::from_secs(int("REARM_COOLDOWN_SECONDS", 120, 0)?),
            connect_timeout: Duration::from_secs(int("CONNECT_TIMEOUT_SECONDS", 180, 1)?),
            retry: Duration::from_secs(int("RETRY_SECONDS", 30, 1)?),
            log_level,
            redirect_uri: or_default("YOTO_REDIRECT_URI", DEFAULT_REDIRECT_URI),
            scopes: or_default("YOTO_SCOPES", DEFAULT_SCOPES),
            login_bind: or_default("LOGIN_BIND", DEFAULT_LOGIN_BIND),
            endpoints: Endpoints::from_lookup(&get),
        })
    }

    /// Comma-separated names or ids from PLAYERS, case-insensitive.
    pub fn player_selected(&self, device_id: &str, name: &str) -> bool {
        self.players.is_empty()
            || self.players.contains(&device_id.to_lowercase())
            || self.players.contains(&name.to_lowercase())
    }
}

/// `KEY=value` lines. Whole-line comments are skipped, matching quotes are
/// removed, and ` #` starts a comment in an unquoted value.
fn parse_dotenv(text: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for line in text.lines().map(str::trim) {
        if line.starts_with('#') || line.contains('\0') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let (key, value) = (key.trim(), value.trim());
        if key.is_empty() {
            continue;
        }
        let unquoted = ['\'', '"']
            .iter()
            .find_map(|&q| value.strip_prefix(q)?.strip_suffix(q));
        let value = match unquoted {
            Some(inner) => inner,
            None => value.split(" #").next().unwrap_or_default().trim_end(),
        };
        out.push((key.to_string(), value.to_string()));
    }
    out
}

/// Put the settings from a .env file into the environment, for runs outside
/// Docker (Compose reads .env itself). Real environment variables win, and a
/// missing file is fine. Call it before starting any threads.
pub fn load_dotenv(path: &Path) -> Result<(), String> {
    if !path.is_file() {
        return Ok(());
    }
    let text = std::fs::read_to_string(path)
        .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    for (key, value) in parse_dotenv(&text) {
        if std::env::var_os(&key).is_none() {
            std::env::set_var(key, value);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn load(pairs: &[(&str, &str)]) -> Result<Config, String> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        Config::from_lookup(|k| map.get(k).cloned())
    }

    #[test]
    fn defaults() {
        let c = load(&[("YOTO_CLIENT_ID", "check-dummy")]).unwrap();
        assert_eq!(c.sleep_minutes, 90);
        assert_eq!(c.sleep_seconds(), 5400);
        assert_eq!(c.cooldown, Duration::from_secs(120));
        assert_eq!(c.retry, Duration::from_secs(30));
        assert_eq!(c.connect_timeout, Duration::from_secs(180));
        assert!(c.players.is_empty());
        assert_eq!(c.active_hours, None);
        assert!(!c.dry_run);
        assert_eq!(c.volume_percent, None);
        assert_eq!(c.log_level, Level::Info);
        assert_eq!(c.token_file(), PathBuf::from("./data/.refresh_token"));
        assert_eq!(c.redirect_uri, "http://127.0.0.1:8787/callback");
        assert_eq!(
            c.scopes,
            "openid profile offline_access family:devices:view family:devices:control"
        );
        assert_eq!(c.login_bind, "127.0.0.1");
        assert_eq!(c.endpoints, Endpoints::production());
    }

    #[test]
    fn client_id_is_required() {
        assert!(load(&[]).is_err());
        assert!(load(&[("YOTO_CLIENT_ID", "  ")]).is_err());
        assert!(load(&[("YOTO_CLIENT_ID", PLACEHOLDER_CLIENT_ID)]).is_err());
    }

    #[test]
    fn values_are_parsed() {
        let c = load(&[
            ("YOTO_CLIENT_ID", "check-dummy"),
            ("SLEEP_MINUTES", "45"),
            ("VOLUME_PERCENT", " 25 "),
            ("PLAYERS", " Bedroom , ABC123,, "),
            ("ACTIVE_HOURS", "19:30-07:00"),
            ("DRY_RUN", "yes"),
            ("REARM_COOLDOWN_SECONDS", "0"),
            ("LOG_LEVEL", "debug"),
            ("DATA_DIR", "/data"),
            ("LOGIN_BIND", "0.0.0.0"),
            ("YOTO_REDIRECT_URI", "http://127.0.0.1:9000/cb"),
            ("YOTO_SCOPES", " offline_access "),
        ])
        .unwrap();
        assert_eq!(c.sleep_seconds(), 2700);
        assert_eq!(c.volume_percent, Some(25));
        assert!(c.player_selected("x", "bedroom"));
        assert!(c.player_selected("abc123", "Playroom"));
        assert!(!c.player_selected("x", "Playroom"));
        assert!(c.active_hours.is_some());
        assert!(c.dry_run);
        assert_eq!(c.cooldown, Duration::ZERO);
        assert_eq!(c.log_level, Level::Debug);
        assert_eq!(c.token_file(), PathBuf::from("/data/.refresh_token"));
        assert_eq!(c.login_bind, "0.0.0.0");
        assert_eq!(c.redirect_uri, "http://127.0.0.1:9000/cb");
        assert_eq!(c.scopes, "offline_access");
    }

    #[test]
    fn bad_values_are_rejected() {
        for (k, v) in [
            ("SLEEP_MINUTES", "0"),
            ("SLEEP_MINUTES", "ninety"),
            ("RETRY_SECONDS", "-1"),
            ("ACTIVE_HOURS", "late"),
            ("LOG_LEVEL", "loud"),
            ("VOLUME_PERCENT", "0"),
            ("VOLUME_PERCENT", "101"),
            ("VOLUME_PERCENT", "25%"),
        ] {
            assert!(
                load(&[("YOTO_CLIENT_ID", "check-dummy"), (k, v)]).is_err(),
                "{k}={v}"
            );
        }
    }

    /// `.env.example` copied as is (plus a client ID) must load: every line
    /// it ships with, including the blank ones, is a valid setting.
    #[test]
    fn env_example_is_valid() {
        let example = include_str!("../.env.example");
        let pairs = parse_dotenv(example);
        let get = |k: &str| {
            if k == "YOTO_CLIENT_ID" {
                return Some("check-dummy".to_string());
            }
            pairs.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone())
        };
        let c = Config::from_lookup(get).unwrap();
        assert_eq!(c.sleep_minutes, 90);
        assert_eq!(c.volume_percent, None);
        assert!(c.players.is_empty() && c.active_hours.is_none() && !c.dry_run);
    }

    #[test]
    fn dotenv_utf8_quotes_and_inline_comments() {
        let text = "# comment\nA=B\u{e9}b\u{e9}\r\nB = Europe/London   # zone\n\
                    C='has # hash'\nD=a#b\nE=\"x\"\nF=\nnot a setting\n=no name\n";
        let got = parse_dotenv(text);
        let got: Vec<(&str, &str)> = got.iter().map(|(k, v)| (&**k, &**v)).collect();
        assert_eq!(
            got,
            [
                ("A", "B\u{e9}b\u{e9}"),
                ("B", "Europe/London"),
                ("C", "has # hash"),
                ("D", "a#b"),
                ("E", "x"),
                ("F", ""),
            ]
        );
    }

    #[test]
    fn broker_overrides() {
        let c = load(&[
            ("YOTO_CLIENT_ID", "check-dummy"),
            ("YOTO_MQTT_HOST", "broker.example.test"),
            ("YOTO_MQTT_AUTHORIZER", "OtherAuthorizer"),
        ])
        .unwrap();
        assert_eq!(c.endpoints.mqtt_url, "wss://broker.example.test:443/mqtt");
        assert_eq!(c.endpoints.authorizer, "OtherAuthorizer");
    }
}
