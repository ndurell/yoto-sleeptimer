//! Wire types and parsing. Forgiving on purpose: unknown fields are
//! ignored, everything non-essential is optional, numbers and booleans are
//! accepted in the loose forms Yoto sends (true / 1 / "1" / "true").
use serde::Deserialize;
use serde_json::Value;

use super::endpoints::{parse_topic, TopicKind};
use crate::state::{Patch, Playback};

/// `POST /oauth/token` reply. On an error Auth0 sends `error` and
/// `error_description` instead (never a token).
/// No `Debug` derive: it holds both tokens. The manual impl redacts them.
#[derive(Deserialize)]
pub struct TokenResponse {
    pub access_token: Option<String>,
    /// Present when the refresh token rotated (it does on every refresh).
    pub refresh_token: Option<String>,
    pub expires_in: Option<u64>,
    pub error: Option<String>,
    pub error_description: Option<String>,
}

impl std::fmt::Debug for TokenResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let redact = |t: &Option<String>| t.as_ref().map(|_| "<redacted>");
        f.debug_struct("TokenResponse")
            .field("access_token", &redact(&self.access_token))
            .field("refresh_token", &redact(&self.refresh_token))
            .field("expires_in", &self.expires_in)
            .field("error", &self.error)
            .field("error_description", &self.error_description)
            .finish()
    }
}

/// `GET /device-v2/devices/mine` reply.
#[derive(Debug, Deserialize)]
pub struct DevicesResponse {
    pub devices: Vec<Device>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct Device {
    #[serde(rename = "deviceId")]
    pub device_id: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default, deserialize_with = "loose_bool_opt")]
    pub online: Option<bool>,
}

impl Device {
    pub fn display_name(&self) -> &str {
        self.name
            .as_deref()
            .filter(|n| !n.is_empty())
            .unwrap_or(&self.device_id)
    }
}

fn loose_bool_opt<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<bool>, D::Error> {
    Ok(as_bool(&Value::deserialize(d)?))
}

/// One MQTT message, reduced to what the watcher cares about.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Message {
    /// A partial playback / timer update. May be empty (a packet about
    /// volume, battery, ...).
    Patch {
        device_id: String,
        patch: Patch,
        /// The player's volume limit (0-16 hardware steps), if mentioned.
        volume_max: Option<u8>,
    },
    Presence {
        device_id: String,
        online: bool,
    },
    /// Valid JSON on a topic we subscribe to, but not shaped as expected.
    Malformed {
        device_id: String,
        topic_kind: TopicKind,
        reason: String,
    },
    /// A device topic we do not know. `keys` are the payload's top-level
    /// keys (never values), safe to log.
    Unknown {
        suffix: String,
        keys: Vec<String>,
    },
}

pub fn parse_message(topic: &str, payload: &[u8]) -> Message {
    let Some((device_id, kind)) = parse_topic(topic) else {
        return Message::Unknown {
            suffix: "(not a device topic)".into(),
            keys: vec![],
        };
    };
    let device_id = device_id.to_string();
    let body: Option<Value> = serde_json::from_slice(payload).ok();
    let kind = match kind {
        Ok(kind) => kind,
        Err(suffix) => {
            return Message::Unknown {
                suffix: suffix.to_string(),
                keys: top_level_keys(body.as_ref()),
            };
        }
    };
    let Some(Value::Object(obj)) = body else {
        return Message::Malformed {
            device_id,
            topic_kind: kind,
            reason: "payload is not a JSON object".into(),
        };
    };
    match kind {
        TopicKind::Events => Message::Patch {
            device_id,
            patch: patch_from(&obj),
            volume_max: obj.get("volumeMax").and_then(volume_step),
        },
        // Status payloads may wrap the fields in {"status": {...}}. They do
        // not normally carry playback or the timer flag (yoto_api maps
        // neither from them), but if they ever do, merge them the same way.
        TopicKind::Status | TopicKind::StatusFull => {
            let inner = match obj.get("status") {
                Some(Value::Object(inner)) => inner,
                _ => &obj,
            };
            Message::Patch {
                device_id,
                patch: patch_from(inner),
                volume_max: None,
            }
        }
        TopicKind::Presence => Message::Presence {
            device_id,
            online: obj.get("state").and_then(Value::as_str) == Some("online"),
        },
    }
}

fn patch_from(obj: &serde_json::Map<String, Value>) -> Patch {
    Patch {
        playback: obj.get("playbackStatus").and_then(playback),
        timer_active: obj.get("sleepTimerActive").and_then(as_bool),
    }
}

/// yoto_api knows "playing", "paused" and "stopped". Anything else is
/// treated as unknown (the field is ignored), as upstream does.
fn playback(v: &Value) -> Option<Playback> {
    match v.as_str()? {
        "playing" => Some(Playback::Playing),
        "paused" | "stopped" => Some(Playback::NotPlaying),
        other => {
            crate::debug!("Unknown playbackStatus value {other:?}; ignoring it.");
            None
        }
    }
}

/// A 0-16 hardware volume step, as a number or a string.
fn volume_step(v: &Value) -> Option<u8> {
    let n = match v {
        Value::String(s) => s.trim().parse().ok()?,
        _ => v.as_u64()?,
    };
    u8::try_from(n).ok().filter(|n| *n <= 16)
}

/// true/false, 0/1, "true"/"1"/"yes". `None` for anything else.
pub fn as_bool(v: &Value) -> Option<bool> {
    match v {
        Value::Bool(b) => Some(*b),
        Value::Number(n) => n.as_f64().map(|f| f != 0.0),
        Value::String(s) => Some(matches!(
            s.to_ascii_lowercase().as_str(),
            "true" | "1" | "yes"
        )),
        _ => None,
    }
}

fn top_level_keys(body: Option<&Value>) -> Vec<String> {
    match body {
        Some(Value::Object(obj)) => obj.keys().cloned().collect(),
        _ => vec![],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn patch(topic: &str, json: &str) -> Patch {
        match parse_message(topic, json.as_bytes()) {
            Message::Patch { patch, .. } => patch,
            other => panic!("expected a patch, got {other:?}"),
        }
    }

    #[test]
    fn token_response_debug_redacts_tokens() {
        let t: TokenResponse = serde_json::from_str(
            r#"{"access_token":"secret-access","refresh_token":"secret-refresh","expires_in":60}"#,
        )
        .unwrap();
        let shown = format!("{t:?}");
        assert!(!shown.contains("secret-access"), "{shown}");
        assert!(!shown.contains("secret-refresh"), "{shown}");
        assert!(shown.contains("<redacted>"), "{shown}");
    }

    #[test]
    fn events_patch_carries_only_what_was_sent() {
        assert_eq!(
            patch("device/p1/data/events", r#"{"playbackStatus":"playing"}"#),
            Patch {
                playback: Some(Playback::Playing),
                timer_active: None
            }
        );
        assert_eq!(
            patch("device/p1/data/events", r#"{"sleepTimerActive":false}"#),
            Patch {
                playback: None,
                timer_active: Some(false)
            }
        );
        assert_eq!(
            patch("device/p1/data/events", r#"{"volume":5}"#),
            Patch::default()
        );
    }

    #[test]
    fn volume_limit() {
        for (raw, want) in [
            ("16", Some(16)),
            (r#""8""#, Some(8)),
            ("0", Some(0)),
            ("17", None),
            ("null", None),
        ] {
            let json = format!(r#"{{"volumeMax":{raw}}}"#);
            match parse_message("device/p1/data/events", json.as_bytes()) {
                Message::Patch { volume_max, .. } => assert_eq!(volume_max, want, "{raw}"),
                other => panic!("expected a patch, got {other:?}"),
            }
        }
    }

    #[test]
    fn loose_booleans() {
        for (raw, want) in [
            ("true", true),
            ("1", true),
            ("0", false),
            (r#""1""#, true),
            (r#""false""#, false),
        ] {
            let p = patch(
                "device/p1/data/events",
                &format!(r#"{{"sleepTimerActive":{raw}}}"#),
            );
            assert_eq!(p.timer_active, Some(want), "{raw}");
        }
        assert_eq!(
            patch("device/p1/data/events", r#"{"sleepTimerActive":null}"#).timer_active,
            None
        );
    }

    #[test]
    fn playback_values() {
        for (raw, want) in [
            ("playing", Some(Playback::Playing)),
            ("paused", Some(Playback::NotPlaying)),
            ("stopped", Some(Playback::NotPlaying)),
            ("buffering", None),
        ] {
            let p = patch(
                "device/p1/data/events",
                &format!(r#"{{"playbackStatus":"{raw}"}}"#),
            );
            assert_eq!(p.playback, want, "{raw}");
        }
        assert_eq!(
            patch("device/p1/data/events", r#"{"playbackStatus":3}"#).playback,
            None
        );
    }

    #[test]
    fn status_envelope_is_unwrapped() {
        assert_eq!(
            patch(
                "device/p1/data/status",
                r#"{"status":{"sleepTimerActive":1,"batteryLevel":80}}"#
            )
            .timer_active,
            Some(true)
        );
        assert_eq!(
            patch("device/p1/status/full", r#"{"batteryLevel":80}"#),
            Patch::default()
        );
    }

    #[test]
    fn presence() {
        assert_eq!(
            parse_message("device/p1/presence", br#"{"state":"online","ts":1}"#),
            Message::Presence {
                device_id: "p1".into(),
                online: true
            }
        );
        assert_eq!(
            parse_message("device/p1/presence", br#"{"state":"offline"}"#),
            Message::Presence {
                device_id: "p1".into(),
                online: false
            }
        );
    }

    #[test]
    fn unknown_and_malformed() {
        assert_eq!(
            parse_message("device/p1/response", br#"{"status":{"req":"ok"}}"#),
            Message::Unknown {
                suffix: "response".into(),
                keys: vec!["status".into()]
            }
        );
        assert!(matches!(
            parse_message("device/p1/data/events", b"not json"),
            Message::Malformed { .. }
        ));
        assert!(matches!(
            parse_message("device/p1/data/events", b"[1,2]"),
            Message::Malformed { .. }
        ));
        assert!(matches!(
            parse_message("elsewhere", b"{}"),
            Message::Unknown { .. }
        ));
    }

    #[test]
    fn devices_response_ignores_unknown_fields() {
        let body = r#"{"devices":[
            {"deviceId":"p1","name":"Bedroom","online":true,"deviceType":"v3","extra":{"x":1}},
            {"deviceId":"p2","online":"0"},
            {"deviceId":"p3","name":""}
        ]}"#;
        let d: DevicesResponse = serde_json::from_str(body).unwrap();
        assert_eq!(d.devices.len(), 3);
        assert_eq!(d.devices[0].display_name(), "Bedroom");
        assert_eq!(d.devices[0].online, Some(true));
        assert_eq!(d.devices[1].online, Some(false));
        assert_eq!(d.devices[2].display_name(), "p3");
    }
}
