//! Contract tests: replay the sanitized fixtures through the parser and the
//! state merge. A failure here names the upstream assumption that broke.
mod fakes;

use std::time::Instant;

use fakes::fixture;
use yoto_sleeptimer::state::{Patch, Playback, Players};
use yoto_sleeptimer::yoto::models::{parse_message, DevicesResponse, Message, TokenResponse};

fn msg(topic: &str, file: &str) -> Message {
    parse_message(topic, fixture(&format!("mqtt/{file}")).as_bytes())
}

fn patch(topic: &str, file: &str) -> Patch {
    match msg(topic, file) {
        Message::Patch {
            device_id, patch, ..
        } => {
            assert_eq!(device_id, "player-1");
            patch
        }
        other => panic!("{file}: expected a patch, got {other:?}"),
    }
}

const EVENTS: &str = "device/player-1/data/events";

#[test]
fn full_events_report() {
    assert_eq!(
        patch(EVENTS, "events_full.json"),
        Patch {
            playback: Some(Playback::Playing),
            timer_active: Some(false)
        }
    );
}

#[test]
fn partial_events_carry_one_field_each() {
    assert_eq!(
        patch(EVENTS, "events_playback_only.json"),
        Patch {
            playback: Some(Playback::Playing),
            timer_active: None
        }
    );
    assert_eq!(
        patch(EVENTS, "events_timer_only.json"),
        Patch {
            playback: None,
            timer_active: Some(false)
        }
    );
    assert_eq!(
        patch(EVENTS, "events_timer_active_only.json"),
        Patch {
            playback: None,
            timer_active: Some(true)
        }
    );
    assert_eq!(
        patch(EVENTS, "events_paused.json"),
        Patch {
            playback: Some(Playback::NotPlaying),
            timer_active: None
        }
    );
    assert!(patch(EVENTS, "events_volume_only.json").is_empty());
}

#[test]
fn status_topics_do_not_carry_playback() {
    assert!(patch("device/player-1/data/status", "status_basic.json").is_empty());
    assert!(patch("device/player-1/status/full", "status_full.json").is_empty());
}

#[test]
fn presence_and_unknown_topics() {
    assert_eq!(
        msg("device/player-1/presence", "presence_online.json"),
        Message::Presence {
            device_id: "player-1".into(),
            online: true
        }
    );
    assert_eq!(
        msg("device/player-1/presence", "presence_offline.json"),
        Message::Presence {
            device_id: "player-1".into(),
            online: false
        }
    );
    // Command acks arrive on `response`; we do not subscribe to it, but if
    // one shows up it is reported as unknown with keys only.
    assert_eq!(
        msg("device/player-1/response", "response_ack.json"),
        Message::Unknown {
            suffix: "response".into(),
            keys: vec!["status".into()]
        }
    );
}

#[test]
fn replayed_sequence_merges_into_one_state() {
    let mut players = Players::default();
    let now = Instant::now();
    for file in [
        "events_playback_only.json",
        "events_volume_only.json",
        "events_timer_only.json",
    ] {
        if let Message::Patch {
            device_id, patch, ..
        } = msg(EVENTS, file)
        {
            players.merge(&device_id, patch, now);
        }
    }
    let s = players.get("player-1").unwrap();
    assert!(s.is_playing());
    assert_eq!(s.timer_active, Some(false));
    // A user sets a timer in the app, then playback continues.
    for file in ["events_timer_active_only.json", "events_playback_only.json"] {
        if let Message::Patch {
            device_id, patch, ..
        } = msg(EVENTS, file)
        {
            players.merge(&device_id, patch, now);
        }
    }
    assert_eq!(players.get("player-1").unwrap().timer_active, Some(true));
}

#[test]
fn rest_fixtures_parse() {
    let d: DevicesResponse = serde_json::from_str(&fixture("devices_mine.json")).unwrap();
    let ids: Vec<&str> = d.devices.iter().map(|d| d.device_id.as_str()).collect();
    assert_eq!(ids, ["player-1", "player-2"]);
    let t: TokenResponse = serde_json::from_str(&fixture("token_refresh.json")).unwrap();
    assert_eq!(t.refresh_token.as_deref(), Some("fake-refresh-2"));
    assert_eq!(t.expires_in, Some(86400));
    let e: TokenResponse = serde_json::from_str(&fixture("token_invalid_grant.json")).unwrap();
    assert_eq!(e.error.as_deref(), Some("invalid_grant"));
}
