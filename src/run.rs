//! One watch session: refresh (if needed), list players, connect, merge
//! state, arm. Returns when the connection ends; `main` retries.
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::config::Config;
use crate::state::Players;
use crate::watcher::{should_arm, ArmLog, Decision, Policy};
use crate::yoto::api::{self, ApiError};
use crate::yoto::auth::{self, AccessToken, AuthError, TokenStore};
use crate::yoto::models::{Device, Message};
use crate::yoto::mqtt::{Connection, Event, MqttError, MqttSettings};

/// Same as the Python watcher's UNKNOWN_TIMER_GRACE_SECONDS.
pub const UNKNOWN_TIMER_GRACE: Duration = Duration::from_secs(20);
/// Refresh rather than reuse an access token that expires sooner than this.
const ACCESS_TOKEN_MARGIN: Duration = Duration::from_secs(600);

#[derive(Debug)]
pub enum RunError {
    /// The other watcher holds a token. We do not refresh ours.
    OtherWatcherOwnsToken(PathBuf),
    /// The other watcher's token file could not be checked (permissions,
    /// I/O error, ...). Treated like "it holds a token": fail closed.
    GuardUnchecked(PathBuf, String),
    Auth(AuthError),
    Api(ApiError),
    Mqtt(MqttError),
    ConnectTimeout(Duration),
    Players(String),
}

impl RunError {
    /// Worth an ERROR line rather than a WARNING.
    pub fn is_permanent(&self) -> bool {
        match self {
            RunError::OtherWatcherOwnsToken(_)
            | RunError::GuardUnchecked(..)
            | RunError::Players(_) => true,
            RunError::Auth(e) => e.is_permanent(),
            _ => false,
        }
    }

    /// Yoto said the token is dead: no point asking again every 30 s.
    pub fn token_rejected(&self) -> bool {
        matches!(
            self,
            RunError::Auth(AuthError::Rejected(_) | AuthError::Persist(_))
        )
    }
}

impl fmt::Display for RunError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RunError::OtherWatcherOwnsToken(p) => write!(
                f,
                "the Python watcher's token file {} is not empty, so it still owns the refresh token. \
                 Not refreshing. Finish the handoff (see the README) or stop this service.",
                p.display()
            ),
            RunError::GuardUnchecked(p, why) => write!(
                f,
                "cannot check the Python watcher's token file {} ({why}), so it may still own \
                 the refresh token. Not refreshing. Fix the mount or permissions.",
                p.display()
            ),
            RunError::Auth(e) => write!(f, "{e}"),
            RunError::Api(e) => write!(f, "{e}"),
            RunError::Mqtt(e) => write!(f, "{e}"),
            RunError::ConnectTimeout(d) => write!(f, "live connection timed out after {}s", d.as_secs()),
            RunError::Players(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for RunError {}

impl From<AuthError> for RunError {
    fn from(e: AuthError) -> Self {
        RunError::Auth(e)
    }
}
impl From<ApiError> for RunError {
    fn from(e: ApiError) -> Self {
        RunError::Api(e)
    }
}
impl From<MqttError> for RunError {
    fn from(e: MqttError) -> Self {
        RunError::Mqtt(e)
    }
}

/// The one-token-owner guard. Passes only when the other watcher's token
/// file is absent (NotFound) or exactly empty; anything else, including an
/// error while checking, refuses (fail closed). Only the file's size is
/// looked at, never its contents. With no other token file configured
/// there is nothing to check.
pub fn token_guard(cfg: &Config) -> Result<(), RunError> {
    let Some(path) = cfg.other_token_file.as_ref() else {
        return Ok(());
    };
    match std::fs::metadata(path) {
        Ok(m) if m.is_file() && m.len() == 0 => Ok(()),
        Ok(m) if m.is_file() => Err(RunError::OtherWatcherOwnsToken(path.clone())),
        Ok(_) => Err(RunError::GuardUnchecked(
            path.clone(),
            "not a regular file".into(),
        )),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(RunError::GuardUnchecked(path.clone(), e.to_string())),
    }
}

pub struct Runtime {
    pub cfg: Config,
    pub mqtt: MqttSettings,
    pub policy: Policy,
    /// How often to re-check players whose timer state is still unknown,
    /// and the other watcher's token file.
    pub tick: Duration,
    http: reqwest::Client,
    store: TokenStore,
    access: Option<AccessToken>,
    refresh_gate: Arc<tokio::sync::Mutex<()>>,
}

impl Runtime {
    pub fn new(cfg: Config) -> Runtime {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .user_agent(concat!("yoto-sleeptimer-rs/", env!("CARGO_PKG_VERSION")))
            .build()
            .expect("HTTP client");
        let policy = Policy {
            cooldown: cfg.cooldown,
            active_hours: cfg.active_hours,
            unknown_timer_grace: UNKNOWN_TIMER_GRACE,
        };
        let mqtt = MqttSettings {
            connect_timeout: cfg.connect_timeout.min(Duration::from_secs(60)),
            ..MqttSettings::default()
        };
        Runtime {
            store: TokenStore::new(cfg.token_file()),
            cfg,
            mqtt,
            policy,
            tick: Duration::from_secs(5),
            http,
            access: None,
            refresh_gate: Arc::new(tokio::sync::Mutex::new(())),
        }
    }

    fn guard(&self) -> Result<(), RunError> {
        token_guard(&self.cfg)
    }

    /// Held for the whole of every refresh, including saving the rotated
    /// token. `main` takes it before exiting, so a SIGTERM never ends the
    /// process between Yoto rotating the token and the new one being saved.
    pub fn refresh_gate(&self) -> Arc<tokio::sync::Mutex<()>> {
        self.refresh_gate.clone()
    }

    /// A usable access token, refreshing (and rotating the refresh token)
    /// only when the cached one is missing or about to expire.
    async fn access_token(&mut self) -> Result<AccessToken, RunError> {
        if let Some(t) = &self.access {
            if t.valid_for(ACCESS_TOKEN_MARGIN, Instant::now()) {
                return Ok(t.clone());
            }
        }
        self.access = None;
        // Checked right before every refresh: refreshing is the one thing
        // that must never happen while the Python watcher has the token.
        self.guard()?;
        // Run the refresh and the save in their own task so that dropping
        // this future (a SIGTERM in main's select!) cannot cancel them half
        // way: once the request is sent, Yoto may already have rotated the
        // token, and the new one must reach disk.
        let gate = self.refresh_gate.clone().lock_owned().await;
        let (http, ep, client_id, store) = (
            self.http.clone(),
            self.cfg.endpoints.clone(),
            self.cfg.client_id.clone(),
            self.store.clone(),
        );
        let t = tokio::spawn(async move {
            let _gate = gate;
            auth::refresh(&http, &ep, &client_id, &store).await
        })
        .await
        .map_err(|e| AuthError::Network(format!("refresh task failed: {e}")))??;
        self.access = Some(t.clone());
        Ok(t)
    }

    async fn players(&mut self, token: &AccessToken) -> Result<Vec<Device>, RunError> {
        let devices = match api::list_devices(&self.http, &self.cfg.endpoints, token).await {
            Err(e @ ApiError::Unauthorized(_)) => {
                self.access = None;
                return Err(e.into());
            }
            other => other?,
        };
        if devices.is_empty() {
            return Err(RunError::Players(
                "no Yoto players found on this account".into(),
            ));
        }
        let selected: Vec<Device> = devices
            .iter()
            .filter(|d| self.cfg.player_selected(&d.device_id, d.display_name()))
            .cloned()
            .collect();
        if selected.is_empty() {
            let names: Vec<&str> = devices.iter().map(|d| d.display_name()).collect();
            return Err(RunError::Players(format!(
                "PLAYERS matched none of this account's players: {names:?}"
            )));
        }
        Ok(selected)
    }

    /// Runs until the connection ends. Always returns an error saying why.
    pub async fn run_once(&mut self) -> RunError {
        match self.watch().await {
            Ok(never) => match never {},
            Err(e) => e,
        }
    }

    async fn watch(&mut self) -> Result<std::convert::Infallible, RunError> {
        self.guard()?;
        let token = self.access_token().await?;
        let devices = self.players(&token).await?;
        info!(
            "Watching {} player(s): {}",
            devices.len(),
            devices
                .iter()
                .map(|d| format!("{} ({})", d.display_name(), d.device_id))
                .collect::<Vec<_>>()
                .join(", ")
        );
        let names: HashMap<String, String> = devices
            .iter()
            .map(|d| (d.device_id.clone(), d.display_name().to_string()))
            .collect();

        let mut conn = Connection::open(
            &self.cfg.endpoints,
            &self.mqtt,
            &token.value,
            names.keys().cloned().collect(),
        )?;
        match tokio::time::timeout(self.cfg.connect_timeout, conn.next()).await {
            Err(_) => return Err(RunError::ConnectTimeout(self.cfg.connect_timeout)),
            Ok(Err(e)) => {
                if matches!(e, MqttError::Refused(_)) {
                    self.access = None; // maybe expired early; refresh next time
                }
                return Err(e.into());
            }
            Ok(Ok(Event::Connected)) => {}
            Ok(Ok(Event::Message(_))) => {} // cannot happen before CONNACK
        }
        info!("Connected; waiting for playback.");

        let mut players = Players::default();
        let mut arms = ArmLog::default();
        let mut unknown_logged: HashSet<String> = HashSet::new();
        let mut tick = tokio::time::interval(self.tick);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                ev = conn.next() => match ev? {
                    Event::Connected => players.clear(),
                    Event::Message(Message::Patch { device_id, patch }) => {
                        let Some(name) = names.get(&device_id) else { continue };
                        if patch.is_empty() {
                            continue;
                        }
                        let state = players.merge(&device_id, patch, Instant::now());
                        debug!("{name}: {patch:?} -> {state:?}");
                        self.evaluate(&conn, &players, &mut arms, &device_id, name);
                    }
                    Event::Message(Message::Presence { device_id, online }) => {
                        if let Some(name) = names.get(&device_id) {
                            info!("{name} is {}.", if online { "online" } else { "offline" });
                            if !online {
                                players.reset(&device_id);
                            }
                        }
                    }
                    Event::Message(Message::Malformed { device_id, topic_kind, reason }) => {
                        warn!("Could not parse a {topic_kind:?} message from {device_id}: {reason}");
                    }
                    Event::Message(Message::Unknown { suffix, keys }) => {
                        if unknown_logged.insert(suffix.clone()) {
                            warn!("Unknown MQTT message type {suffix:?} (keys: {keys:?}); ignoring it.");
                        }
                    }
                },
                _ = tick.tick() => {
                    self.guard()?;
                    let waiting: Vec<String> = players
                        .iter()
                        .filter(|(_, s)| s.is_playing() && s.timer_active.is_none())
                        .map(|(id, _)| id.clone())
                        .collect();
                    for id in waiting {
                        if let Some(name) = names.get(&id) {
                            self.evaluate(&conn, &players, &mut arms, &id, name);
                        }
                    }
                }
            }
        }
    }

    fn evaluate(
        &self,
        conn: &Connection,
        players: &Players,
        arms: &mut ArmLog,
        device_id: &str,
        name: &str,
    ) {
        let Some(state) = players.get(device_id) else {
            return;
        };
        let now = Instant::now();
        let local = chrono::Local::now().time();
        match should_arm(state, arms.last(device_id), now, local, &self.policy) {
            Decision::Arm { assumed_no_timer } => {
                if assumed_no_timer {
                    info!("{name} never reported its sleep timer state; assuming none is set.");
                }
                arms.record(device_id, now);
                if self.cfg.dry_run {
                    info!(
                        "[dry run] would arm a {}-min sleep timer on {name}",
                        self.cfg.sleep_minutes
                    );
                    if let Some(v) = self.cfg.volume_percent {
                        info!("[dry run] would set {name} to {v}% volume");
                    }
                    return;
                }
                match conn.set_sleep_timer(device_id, self.cfg.sleep_seconds()) {
                    Ok(()) => info!("Armed {}-min sleep timer on {name}", self.cfg.sleep_minutes),
                    Err(e) => {
                        arms.forget(device_id); // let the next packet try again
                        error!("Failed to arm sleep timer on {name}: {e}");
                        return;
                    }
                }
                // Set once, alongside the timer, and never enforced: anyone
                // can change it afterwards. A failure doesn't undo the timer.
                if let Some(v) = self.cfg.volume_percent {
                    match conn.set_volume(device_id, v) {
                        Ok(()) => info!("Set {name} to {v}% volume"),
                        Err(e) => error!("Failed to set volume on {name}: {e}"),
                    }
                }
            }
            Decision::TimerAlreadyRunning => {
                debug!("{name}: a sleep timer is already running; leaving it alone.")
            }
            other => debug!("{name}: not arming ({other:?})."),
        }
    }
}
