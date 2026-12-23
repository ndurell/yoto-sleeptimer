//! Drive a whole watch session against local fakes: token refresh and
//! persistence, device list, MQTT connect/subscribe, the events heartbeat,
//! merged-state arming, cooldown and volume.
mod fakes;

use std::collections::HashMap;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::Duration;

use fakes::{fixture, wait_for, FakeBroker, FakeHttp};
use rumqttc::QoS;
use tokio::task::JoinHandle;
use yoto_sleeptimer::config::Config;
use yoto_sleeptimer::run::{RunError, Runtime};
use yoto_sleeptimer::yoto::auth::AuthError;
use yoto_sleeptimer::yoto::endpoints::Endpoints;
use yoto_sleeptimer::yoto::mqtt::MqttError;

const P1_EVENTS: &str = "device/player-1/data/events";
const P1_ARM: &str = "device/player-1/command/sleep-timer/set";
const P1_VOLUME: &str = "device/player-1/command/volume/set";
const P1_EVENTS_REQ: &str = "device/player-1/command/events/request";
const WAIT: Duration = Duration::from_secs(5);

struct Rig {
    http: FakeHttp,
    broker: FakeBroker,
    dir: tempfile::TempDir,
}

impl Rig {
    async fn new() -> Rig {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(".refresh_token"), "fake-refresh-1\n").unwrap();
        Rig {
            http: FakeHttp::start().await,
            broker: FakeBroker::start().await,
            dir,
        }
    }

    fn token_file(&self) -> std::path::PathBuf {
        self.dir.path().join(".refresh_token")
    }

    fn runtime(&self, extra: &[(&str, &str)]) -> Runtime {
        let data_dir = self.dir.path().to_str().unwrap().to_string();
        let mut env: HashMap<String, String> = [
            ("YOTO_CLIENT_ID", "check-dummy"),
            ("DATA_DIR", data_dir.as_str()),
            ("PLAYERS", "bedroom"),
            ("CONNECT_TIMEOUT_SECONDS", "5"),
        ]
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        for (k, v) in extra {
            env.insert(k.to_string(), v.to_string());
        }
        let mut cfg = Config::from_lookup(|k| env.get(k).cloned()).unwrap();
        cfg.endpoints = Endpoints {
            token_url: self.http.token_url(),
            api_base: self.http.base.clone(),
            mqtt_url: self.broker.url.clone(),
            authorizer: "PublicJWTAuthorizer".into(),
        };
        let mut rt = Runtime::new(cfg);
        rt.mqtt.heartbeat = Duration::from_millis(300);
        rt.tick = Duration::from_millis(50);
        rt.policy.unknown_timer_grace = Duration::from_secs(60);
        rt
    }

    fn arms(&self) -> Vec<(String, QoS)> {
        self.broker.log().published_to(P1_ARM)
    }

    async fn connected(&self) {
        wait_for("subscriptions", WAIT, || {
            self.broker.log().subscriptions.len() >= 4
        })
        .await;
        wait_for("first events request", WAIT, || {
            !self.broker.log().published_to(P1_EVENTS_REQ).is_empty()
        })
        .await;
    }
}

fn spawn(mut rt: Runtime) -> JoinHandle<(RunError, Runtime)> {
    tokio::spawn(async move {
        let e = rt.run_once().await;
        (e, rt)
    })
}

fn mode(path: &Path) -> u32 {
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
}

/// Long enough for a packet to be processed if it were going to arm.
async fn settle() {
    tokio::time::sleep(Duration::from_millis(250)).await;
}

#[tokio::test]
async fn arms_from_merged_partial_packets_with_cooldown_and_heartbeat() {
    let rig = Rig::new().await;
    let task = spawn(rig.runtime(&[]));
    rig.connected().await;

    // Refresh: form body, rotated token saved 0600.
    let token_req = rig
        .http
        .requests
        .lock()
        .unwrap()
        .iter()
        .find(|r| r.path == "/oauth/token")
        .cloned()
        .unwrap();
    assert_eq!(token_req.method, "POST");
    for part in [
        "grant_type=refresh_token",
        "refresh_token=fake-refresh-1",
        "client_id=check-dummy",
        "audience=https%3A%2F%2Fapi.yotoplay.com",
    ] {
        assert!(
            token_req.body.contains(part),
            "token body is missing {part}: {}",
            token_req.body
        );
    }
    assert_eq!(
        std::fs::read_to_string(rig.token_file()).unwrap(),
        "fake-refresh-2"
    );
    assert_eq!(mode(&rig.token_file()), 0o600);
    assert!(!rig.dir.path().join(".refresh_token.tmp").exists());

    // Device list with the new access token.
    let dev_req = rig
        .http
        .requests
        .lock()
        .unwrap()
        .iter()
        .find(|r| r.path == "/device-v2/devices/mine")
        .cloned()
        .unwrap();
    assert_eq!(
        dev_req.header("authorization"),
        Some("Bearer fake-access-1")
    );

    // MQTT login, QoS 1 subscriptions for the selected player only.
    let log = rig.broker.log();
    assert_eq!(
        log.connects,
        vec![(
            "_?x-amz-customauthorizer-name=PublicJWTAuthorizer".to_string(),
            "fake-access-1".to_string()
        )]
    );
    let mut subs: Vec<(String, QoS)> = log.subscriptions.clone();
    subs.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(
        subs,
        vec![
            ("device/player-1/data/events".to_string(), QoS::AtLeastOnce),
            ("device/player-1/data/status".to_string(), QoS::AtLeastOnce),
            ("device/player-1/presence".to_string(), QoS::AtLeastOnce),
            ("device/player-1/status/full".to_string(), QoS::AtLeastOnce),
        ]
    );
    assert_eq!(
        log.published_to(P1_EVENTS_REQ)[0],
        (String::new(), QoS::AtLeastOnce)
    );

    // Playback only: timer state unknown, so no arm yet.
    rig.broker
        .publish(P1_EVENTS, &fixture("mqtt/events_playback_only.json"));
    settle().await;
    assert!(
        rig.arms().is_empty(),
        "armed before the timer state was known"
    );

    // Timer flag only: the merged state is now playing + no timer.
    rig.broker
        .publish(P1_EVENTS, &fixture("mqtt/events_timer_only.json"));
    wait_for("the arm command", WAIT, || !rig.arms().is_empty()).await;
    assert_eq!(
        rig.arms(),
        vec![(r#"{"seconds":5400}"#.to_string(), QoS::AtLeastOnce)]
    );

    // A burst inside the cooldown does not arm again.
    rig.broker
        .publish(P1_EVENTS, &fixture("mqtt/events_full.json"));
    rig.broker
        .publish(P1_EVENTS, &fixture("mqtt/events_timer_only.json"));
    // The other player is not selected by PLAYERS.
    rig.broker.publish(
        "device/player-2/data/events",
        &fixture("mqtt/events_full.json"),
    );
    settle().await;
    assert_eq!(rig.arms().len(), 1);
    assert!(rig
        .broker
        .log()
        .published_to("device/player-2/command/sleep-timer/set")
        .is_empty());

    // Heartbeat: more events requests keep arriving on the live connection.
    wait_for("heartbeat", WAIT, || {
        rig.broker.log().published_to(P1_EVENTS_REQ).len() >= 3
    })
    .await;

    // A dropped connection ends the session with an MQTT error.
    rig.broker.drop_connection();
    let (err, _) = tokio::time::timeout(WAIT, task).await.unwrap().unwrap();
    assert!(matches!(err, RunError::Mqtt(_)), "{err:?}");
}

#[tokio::test]
async fn timer_set_in_the_app_is_left_alone() {
    let rig = Rig::new().await;
    let task = spawn(rig.runtime(&[("REARM_COOLDOWN_SECONDS", "0")]));
    rig.connected().await;
    // Timer flag arrives first, then a playback-only packet.
    rig.broker
        .publish(P1_EVENTS, &fixture("mqtt/events_timer_active_only.json"));
    rig.broker
        .publish(P1_EVENTS, &fixture("mqtt/events_playback_only.json"));
    rig.broker
        .publish(P1_EVENTS, &fixture("mqtt/events_volume_only.json"));
    settle().await;
    assert!(rig.arms().is_empty());

    // Paused, timer ends, played again: now it is ours to arm.
    rig.broker
        .publish(P1_EVENTS, &fixture("mqtt/events_paused.json"));
    rig.broker
        .publish(P1_EVENTS, &fixture("mqtt/events_timer_only.json"));
    settle().await;
    assert!(rig.arms().is_empty(), "paused players are never armed");
    rig.broker
        .publish(P1_EVENTS, &fixture("mqtt/events_playback_only.json"));
    wait_for("the arm command", WAIT, || !rig.arms().is_empty()).await;
    task.abort();
}

#[tokio::test]
async fn unknown_timer_state_is_assumed_off_after_the_grace_period() {
    let rig = Rig::new().await;
    let mut rt = rig.runtime(&[]);
    rt.policy.unknown_timer_grace = Duration::from_millis(400);
    let task = spawn(rt);
    rig.connected().await;
    rig.broker
        .publish(P1_EVENTS, &fixture("mqtt/events_playback_only.json"));
    settle().await;
    assert!(rig.arms().is_empty());
    wait_for("the arm after the grace period", WAIT, || {
        !rig.arms().is_empty()
    })
    .await;
    task.abort();
}

#[tokio::test]
async fn offline_player_state_is_forgotten() {
    let rig = Rig::new().await;
    let task = spawn(rig.runtime(&[]));
    rig.connected().await;
    rig.broker
        .publish(P1_EVENTS, &fixture("mqtt/events_playback_only.json"));
    rig.broker.publish(
        "device/player-1/presence",
        &fixture("mqtt/presence_offline.json"),
    );
    // Without the playback packet from before the drop, the timer flag alone
    // must not arm.
    rig.broker
        .publish(P1_EVENTS, &fixture("mqtt/events_timer_only.json"));
    settle().await;
    assert!(rig.arms().is_empty());
    task.abort();
}

#[tokio::test]
async fn a_player_back_online_is_asked_for_a_full_report() {
    let rig = Rig::new().await;
    let mut rt = rig.runtime(&[]);
    rt.mqtt.heartbeat = Duration::from_secs(60);
    let task = spawn(rt);
    rig.connected().await;
    assert_eq!(rig.broker.log().published_to(P1_EVENTS_REQ).len(), 1);
    rig.broker.publish(
        "device/player-1/presence",
        &fixture("mqtt/presence_online.json"),
    );
    wait_for("a second events request", WAIT, || {
        rig.broker.log().published_to(P1_EVENTS_REQ).len() == 2
    })
    .await;
    task.abort();
}

#[tokio::test]
async fn any_message_after_the_cooldown_can_arm() {
    let rig = Rig::new().await;
    let task = spawn(rig.runtime(&[("REARM_COOLDOWN_SECONDS", "1")]));
    rig.connected().await;
    rig.broker
        .publish(P1_EVENTS, &fixture("mqtt/events_full.json"));
    wait_for("the first arm", WAIT, || rig.arms().len() == 1).await;
    tokio::time::sleep(Duration::from_millis(1100)).await;
    rig.broker
        .publish(P1_EVENTS, &fixture("mqtt/events_volume_only.json"));
    wait_for("the second arm", WAIT, || rig.arms().len() == 2).await;
    task.abort();
}

#[tokio::test]
async fn volume_is_set_once_with_the_timer() {
    let rig = Rig::new().await;
    let task = spawn(rig.runtime(&[("VOLUME_PERCENT", "30")]));
    rig.connected().await;
    for _ in 0..2 {
        rig.broker
            .publish(P1_EVENTS, &fixture("mqtt/events_full.json"));
    }
    settle().await;
    assert_eq!(rig.arms().len(), 1);
    // 30% is not one of the player's steps; 32% is the nearest.
    assert_eq!(
        rig.broker.log().published_to(P1_VOLUME),
        vec![(r#"{"volume":32}"#.to_string(), QoS::AtLeastOnce)]
    );
    task.abort();
}

#[tokio::test]
async fn volume_stays_within_the_players_own_limit() {
    let rig = Rig::new().await;
    let task = spawn(rig.runtime(&[("VOLUME_PERCENT", "80")]));
    rig.connected().await;
    rig.broker.publish(P1_EVENTS, r#"{"volumeMax":8}"#);
    rig.broker
        .publish(P1_EVENTS, &fixture("mqtt/events_playback_only.json"));
    rig.broker
        .publish(P1_EVENTS, &fixture("mqtt/events_timer_only.json"));
    wait_for("the volume command", WAIT, || {
        !rig.broker.log().published_to(P1_VOLUME).is_empty()
    })
    .await;
    assert_eq!(
        rig.broker.log().published_to(P1_VOLUME)[0].0,
        r#"{"volume":50}"#
    );
    task.abort();
}

#[tokio::test]
async fn dry_run_never_publishes_the_command() {
    let rig = Rig::new().await;
    let task = spawn(rig.runtime(&[("DRY_RUN", "1")]));
    rig.connected().await;
    rig.broker
        .publish(P1_EVENTS, &fixture("mqtt/events_full.json"));
    settle().await;
    assert!(rig.arms().is_empty());
    task.abort();
}

#[tokio::test]
async fn reconnect_reuses_the_access_token_instead_of_rotating_again() {
    let rig = Rig::new().await;
    let task = spawn(rig.runtime(&[]));
    rig.connected().await;
    rig.broker.drop_connection();
    let (_, mut rt) = tokio::time::timeout(WAIT, task).await.unwrap().unwrap();
    // Second session on the same runtime.
    let task = tokio::spawn(async move { rt.run_once().await });
    wait_for("second connect", WAIT, || {
        rig.broker.log().connects.len() == 2
    })
    .await;
    assert_eq!(
        rig.http.count("POST", "/oauth/token"),
        1,
        "one refresh for two connects"
    );
    assert_eq!(rig.http.count("GET", "/device-v2/devices/mine"), 2);
    task.abort();
}

#[tokio::test]
async fn cancelling_mid_refresh_still_saves_the_rotated_token() {
    let rig = Rig::new().await;
    *rig.http.token_delay.lock().unwrap() = Duration::from_millis(500);
    let mut rt = rig.runtime(&[]);
    let gate = rt.refresh_gate();
    // What main does on SIGTERM: drop run_once's future mid-refresh...
    let http = &rig.http;
    tokio::select! {
        _ = rt.run_once() => panic!("run_once returned before the cancel"),
        _ = wait_for("refresh request sent", WAIT, || http.count("POST", "/oauth/token") == 1) => {}
    }
    assert_eq!(
        std::fs::read_to_string(rig.token_file()).unwrap(),
        "fake-refresh-1\n",
        "reply still delayed"
    );
    // ...then wait on the gate before exiting.
    let _held = tokio::time::timeout(WAIT, gate.lock()).await.unwrap();
    assert_eq!(
        std::fs::read_to_string(rig.token_file()).unwrap(),
        "fake-refresh-2",
        "the rotated token was saved although the session was cancelled"
    );
    assert!(
        rig.broker.log().connects.is_empty(),
        "session itself did stop"
    );
}

#[tokio::test]
async fn refused_live_events_end_the_session() {
    let rig = Rig::new().await;
    rig.broker.refuse.lock().unwrap().topic = Some(P1_EVENTS.into());
    let (err, _) = tokio::time::timeout(WAIT, spawn(rig.runtime(&[])))
        .await
        .unwrap()
        .unwrap();
    assert!(
        matches!(&err, RunError::Mqtt(MqttError::Subscribe(t)) if t == P1_EVENTS),
        "{err:?}"
    );
}

#[tokio::test]
async fn other_refused_topics_do_not_stop_the_timers() {
    let rig = Rig::new().await;
    rig.broker.refuse.lock().unwrap().topic = Some("device/player-1/status/full".into());
    let task = spawn(rig.runtime(&[]));
    rig.connected().await;
    settle().await;
    rig.broker
        .publish(P1_EVENTS, &fixture("mqtt/events_full.json"));
    wait_for("the arm command", WAIT, || !rig.arms().is_empty()).await;
    task.abort();
}

#[tokio::test]
async fn only_a_refused_login_drops_the_access_token() {
    let rig = Rig::new().await;
    // Nothing listens here: "connection refused", but not by the broker.
    let mut rt = rig.runtime(&[]);
    let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    rt.cfg.endpoints.mqtt_url = format!("tcp://{}", closed.local_addr().unwrap());
    drop(closed);
    let err = rt.run_once().await;
    assert!(
        matches!(err, RunError::Mqtt(MqttError::Connection(_))),
        "{err:?}"
    );

    rt.cfg.endpoints.mqtt_url = rig.broker.url.clone();
    rig.broker.refuse.lock().unwrap().login = true;
    let err = rt.run_once().await;
    assert!(
        matches!(err, RunError::Mqtt(MqttError::Refused(_))),
        "{err:?}"
    );
    assert_eq!(rig.http.count("POST", "/oauth/token"), 1, "token kept");
    rt.run_once().await;
    assert_eq!(rig.http.count("POST", "/oauth/token"), 2, "token dropped");
}

#[tokio::test]
async fn a_busy_or_broken_token_server_is_not_a_dead_sign_in() {
    for status in [429, 503] {
        let rig = Rig::new().await;
        *rig.http.token_reply.lock().unwrap() =
            (status, r#"{"error":"temporarily_unavailable"}"#.to_string());
        let (err, _) = tokio::time::timeout(WAIT, spawn(rig.runtime(&[])))
            .await
            .unwrap()
            .unwrap();
        assert!(
            matches!(err, RunError::Auth(AuthError::Http(code)) if code == status),
            "{err:?}"
        );
        assert!(!err.is_permanent() && !err.token_rejected());
    }
}

#[tokio::test]
async fn rejected_refresh_token_is_permanent_and_leaves_the_file_alone() {
    let rig = Rig::new().await;
    *rig.http.token_reply.lock().unwrap() = (403, fixture("token_invalid_grant.json"));
    let (err, _) = tokio::time::timeout(WAIT, spawn(rig.runtime(&[])))
        .await
        .unwrap()
        .unwrap();
    assert!(
        matches!(err, RunError::Auth(AuthError::Rejected(_))),
        "{err:?}"
    );
    assert!(err.is_permanent() && err.token_rejected());
    assert!(
        !err.to_string().contains("fake-refresh-1"),
        "error text must not include the token"
    );
    assert_eq!(
        std::fs::read_to_string(rig.token_file()).unwrap(),
        "fake-refresh-1\n"
    );
}

#[tokio::test]
async fn missing_token_file_makes_no_network_call() {
    let rig = Rig::new().await;
    std::fs::remove_file(rig.token_file()).unwrap();
    let (err, _) = tokio::time::timeout(WAIT, spawn(rig.runtime(&[])))
        .await
        .unwrap()
        .unwrap();
    assert!(
        matches!(err, RunError::Auth(AuthError::NoToken(_))),
        "{err:?}"
    );
    assert_eq!(rig.http.requests.lock().unwrap().len(), 0);
}

#[tokio::test]
async fn unauthorized_device_list_drops_the_cached_access_token() {
    let rig = Rig::new().await;
    *rig.http.devices_reply.lock().unwrap() = (401, "{}".into());
    let (err, mut rt) = tokio::time::timeout(WAIT, spawn(rig.runtime(&[])))
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(err, RunError::Api(_)), "{err:?}");
    *rig.http.devices_reply.lock().unwrap() = (200, fixture("devices_mine.json"));
    let task = tokio::spawn(async move { rt.run_once().await });
    rig.connected().await;
    assert_eq!(
        rig.http.count("POST", "/oauth/token"),
        2,
        "refreshed again after the 401"
    );
    task.abort();
}

#[tokio::test]
async fn players_filter_matching_nothing_is_an_error() {
    let rig = Rig::new().await;
    let (err, _) = tokio::time::timeout(WAIT, spawn(rig.runtime(&[("PLAYERS", "kitchen")])))
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(err, RunError::Players(_)), "{err:?}");
    assert!(err.to_string().contains("Bedroom"));
}
