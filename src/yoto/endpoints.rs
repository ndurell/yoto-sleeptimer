//! URLs, broker host, authorizer name and topic builders, taken from the
//! community yoto_api library (https://github.com/cdnninja/yoto_api, version
//! 4.5.1). The broker host and the authorizer name are hardcoded there too;
//! YOTO_MQTT_HOST and
//! YOTO_MQTT_AUTHORIZER override them without a rebuild.

pub const AUTHORIZE_URL: &str = "https://login.yotoplay.com/authorize";
pub const TOKEN_URL: &str = "https://login.yotoplay.com/oauth/token";
pub const API_BASE: &str = "https://api.yotoplay.com";
/// OAuth audience; also the API base.
pub const AUDIENCE: &str = "https://api.yotoplay.com";
/// yoto_api's docstrings say `/devices/mine`; the path it calls is this one.
pub const DEVICES_PATH: &str = "/device-v2/devices/mine";
pub const MQTT_HOST: &str = "aqrphjqbp3u2z-ats.iot.eu-west-2.amazonaws.com";
pub const MQTT_AUTHORIZER: &str = "PublicJWTAuthorizer";

/// Where to talk to. Production values by default; tests point these at
/// local fakes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Endpoints {
    pub token_url: String,
    pub api_base: String,
    /// `wss://host:443/mqtt` in production. `tcp://host:port` (plain MQTT,
    /// no TLS) is accepted for local tests only.
    pub mqtt_url: String,
    pub authorizer: String,
}

impl Endpoints {
    pub fn production() -> Endpoints {
        Endpoints {
            token_url: TOKEN_URL.into(),
            api_base: API_BASE.into(),
            mqtt_url: mqtt_wss_url(MQTT_HOST),
            authorizer: MQTT_AUTHORIZER.into(),
        }
    }

    pub fn from_lookup(get: &impl Fn(&str) -> Option<String>) -> Endpoints {
        let mut ep = Endpoints::production();
        if let Some(host) = get("YOTO_MQTT_HOST")
            .map(|h| h.trim().to_string())
            .filter(|h| !h.is_empty())
        {
            ep.mqtt_url = mqtt_wss_url(&host);
        }
        if let Some(name) = get("YOTO_MQTT_AUTHORIZER")
            .map(|a| a.trim().to_string())
            .filter(|a| !a.is_empty())
        {
            ep.authorizer = name;
        }
        ep
    }

    pub fn devices_url(&self) -> String {
        format!("{}{}", self.api_base.trim_end_matches('/'), DEVICES_PATH)
    }
}

/// AWS IoT over WebSockets on 443, path /mqtt (what paho/aiomqtt use).
pub fn mqtt_wss_url(host: &str) -> String {
    format!("wss://{host}:443/mqtt")
}

/// AWS IoT custom-authorizer login: the authorizer name goes in the MQTT
/// username, the access token is the password.
pub fn mqtt_username(authorizer: &str) -> String {
    format!("_?x-amz-customauthorizer-name={authorizer}")
}

/// What a player publishes that we listen to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TopicKind {
    /// Playback deltas (partial patches). Stops ~5 min after the last
    /// events request; see `events_request`.
    Events,
    /// Basic status (partial patches).
    Status,
    /// Extended status.
    StatusFull,
    /// Online/offline; "offline" is the broker's Last Will.
    Presence,
}

const SUBSCRIBED: [(&str, TopicKind); 4] = [
    ("data/events", TopicKind::Events),
    ("data/status", TopicKind::Status),
    ("status/full", TopicKind::StatusFull),
    ("presence", TopicKind::Presence),
];

pub fn subscriptions(device_id: &str) -> Vec<String> {
    SUBSCRIBED
        .iter()
        .map(|(suffix, _)| format!("device/{device_id}/{suffix}"))
        .collect()
}

/// Ask the player to (keep) sending `data/events`. Required on every
/// connect and then every 240 s.
pub fn events_request(device_id: &str) -> String {
    format!("device/{device_id}/command/events/request")
}

/// Payload: `{"seconds": N}`.
pub fn sleep_timer_set(device_id: &str) -> String {
    format!("device/{device_id}/command/sleep-timer/set")
}

/// Payload: `{"volume": P}`, P a percentage on the player's 16-step scale
/// (see `mqtt::volume_step_percent`).
pub fn volume_set(device_id: &str) -> String {
    format!("device/{device_id}/command/volume/set")
}

/// `device/{id}/{suffix}` -> (id, kind). `Err(suffix)` for a device topic
/// we do not know; `None` for something that is not a device topic at all.
pub fn parse_topic(topic: &str) -> Option<(&str, Result<TopicKind, &str>)> {
    let rest = topic.strip_prefix("device/")?;
    let (device_id, suffix) = rest.split_once('/')?;
    if device_id.is_empty() {
        return None;
    }
    let kind = SUBSCRIBED
        .iter()
        .find(|(s, _)| *s == suffix)
        .map(|(_, k)| *k)
        .ok_or(suffix);
    Some((device_id, kind))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn topics() {
        assert_eq!(
            subscriptions("p1"),
            vec![
                "device/p1/data/events",
                "device/p1/data/status",
                "device/p1/status/full",
                "device/p1/presence"
            ]
        );
        assert_eq!(events_request("p1"), "device/p1/command/events/request");
        assert_eq!(sleep_timer_set("p1"), "device/p1/command/sleep-timer/set");
        assert_eq!(volume_set("p1"), "device/p1/command/volume/set");
    }

    #[test]
    fn parses_topics() {
        assert_eq!(
            parse_topic("device/p1/data/events"),
            Some(("p1", Ok(TopicKind::Events)))
        );
        assert_eq!(
            parse_topic("device/p1/presence"),
            Some(("p1", Ok(TopicKind::Presence)))
        );
        assert_eq!(
            parse_topic("device/p1/response"),
            Some(("p1", Err("response")))
        );
        assert_eq!(parse_topic("device//data/events"), None);
        assert_eq!(parse_topic("other/p1/data/events"), None);
        assert_eq!(parse_topic("device/p1"), None);
    }

    #[test]
    fn production_values() {
        let ep = Endpoints::production();
        assert_eq!(
            ep.mqtt_url,
            "wss://aqrphjqbp3u2z-ats.iot.eu-west-2.amazonaws.com:443/mqtt"
        );
        assert_eq!(
            ep.devices_url(),
            "https://api.yotoplay.com/device-v2/devices/mine"
        );
        assert_eq!(
            mqtt_username(&ep.authorizer),
            "_?x-amz-customauthorizer-name=PublicJWTAuthorizer"
        );
    }
}
