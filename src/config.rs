//! Settings from environment variables. Same names and defaults as the
//! Python watcher, so docker-compose.yml passes both the same values.
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::time::Duration;

use crate::log::Level;
use crate::watcher::ActiveHours;
use crate::yoto::endpoints::Endpoints;

pub const PLACEHOLDER_CLIENT_ID: &str = "your-client-id-here";
pub const TOKEN_FILE_NAME: &str = ".refresh_token";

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
    /// The other watcher's token file. While it holds a token, this watcher
    /// refuses to refresh (see "one process per refresh token").
    pub other_token_file: Option<PathBuf>,
    pub endpoints: Endpoints,
}

impl Config {
    pub fn token_file(&self) -> PathBuf {
        self.data_dir.join(TOKEN_FILE_NAME)
    }

    pub fn sleep_seconds(&self) -> u64 {
        self.sleep_minutes * 60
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
            let n: u64 = raw
                .parse()
                .map_err(|_| format!("{k} must be a whole number, got {raw:?}"))?;
            if n < min {
                return Err(format!("{k} must be at least {min}, got {n}"));
            }
            Ok(n)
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
                "YOTO_CLIENT_ID is not set. Put your Yoto app's client ID in .env \
                        (see the README)."
                    .into(),
            );
        }
        let log_raw = val("LOG_LEVEL");
        let log_level = Level::parse(&log_raw).ok_or_else(|| {
            format!("LOG_LEVEL {log_raw:?} is not one of DEBUG, INFO, WARNING, ERROR")
        })?;
        let data_dir = match val("DATA_DIR") {
            d if d.is_empty() => PathBuf::from("./data"),
            d => PathBuf::from(d),
        };
        // Unset: no guard (local runs; main warns). Set but blank is almost
        // certainly a broken .env/compose substitution, and silently turning
        // the one-token-owner guard off would fail open, so refuse it.
        let other_token_file = match (get("YOTO_OTHER_TOKEN_FILE"), val("YOTO_OTHER_TOKEN_FILE")) {
            (None, _) => None,
            (Some(_), p) if p.is_empty() => {
                return Err(
                    "YOTO_OTHER_TOKEN_FILE is set but empty. Point it at the Python \
                            watcher's token file, or unset it to run without the guard."
                        .into(),
                )
            }
            (Some(_), p) => Some(PathBuf::from(p)),
        };
        if let Some(other) = &other_token_file {
            if *other == data_dir.join(TOKEN_FILE_NAME) {
                return Err("YOTO_OTHER_TOKEN_FILE is this watcher's own token file. \
                            Give the Rust watcher its own DATA_DIR."
                    .into());
            }
        }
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
            other_token_file,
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
    fn defaults_match_the_python_watcher() {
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
        assert_eq!(c.other_token_file, None);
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
            ("YOTO_OTHER_TOKEN_FILE", "/python-token/.refresh_token"),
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
        assert_eq!(
            c.other_token_file,
            Some(PathBuf::from("/python-token/.refresh_token"))
        );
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

    #[test]
    fn other_token_file_cannot_be_our_own() {
        let err = load(&[
            ("YOTO_CLIENT_ID", "check-dummy"),
            ("DATA_DIR", "/data"),
            ("YOTO_OTHER_TOKEN_FILE", "/data/.refresh_token"),
        ])
        .unwrap_err();
        assert!(err.contains("own token file"), "{err}");
    }

    #[test]
    fn other_token_file_set_but_empty_is_refused() {
        for blank in ["", "  "] {
            let err = load(&[
                ("YOTO_CLIENT_ID", "check-dummy"),
                ("YOTO_OTHER_TOKEN_FILE", blank),
            ])
            .unwrap_err();
            assert!(err.contains("set but empty"), "{err}");
        }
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
