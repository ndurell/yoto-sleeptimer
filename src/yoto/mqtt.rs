//! MQTT to Yoto's AWS IoT broker: connect, subscribe (QoS 1), the events
//! heartbeat, and the sleep-timer and volume commands.
//!
//! One `Connection` is one broker session with one access token. It does
//! not reconnect by itself: AWS IoT checks the token's TTL at connect, so a
//! reconnect needs a fresh token, and the caller (main's retry loop) gets
//! one. When the connection drops, `next` returns an error and the caller
//! builds a new `Connection`.
use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use rumqttc::{
    AsyncClient, ConnectReturnCode, ConnectionError, Event as RawEvent, MqttOptions, Outgoing,
    Packet, QoS, SubAck, SubscribeReasonCode, TlsConfiguration, Transport,
};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::{sleep_until, Instant};

use super::endpoints::{self, Endpoints, TopicKind};
use super::models::{parse_message, Message};

/// Yoto stops sending `data/events` about 5 minutes after the last events
/// request, even on a live socket. 240 s leaves a minute of margin
/// (yoto_api uses the same value).
pub const EVENTS_HEARTBEAT: Duration = Duration::from_secs(240);
pub const KEEPALIVE: Duration = Duration::from_secs(60);
/// Every subscribe and publish. QoS 0 publishes can be dropped silently.
const QOS: QoS = QoS::AtLeastOnce;
/// Status payloads are a few KB; rumqttc's 10 KB default is too tight.
const MAX_PACKET: usize = 256 * 1024;

#[derive(Clone, Debug)]
pub struct MqttSettings {
    pub keepalive: Duration,
    pub heartbeat: Duration,
    /// TCP + TLS + WebSocket + CONNACK must finish within this.
    pub connect_timeout: Duration,
}

impl Default for MqttSettings {
    fn default() -> Self {
        MqttSettings {
            keepalive: KEEPALIVE,
            heartbeat: EVENTS_HEARTBEAT,
            connect_timeout: Duration::from_secs(30),
        }
    }
}

#[derive(Debug)]
pub enum MqttError {
    Config(String),
    /// The connection failed or dropped. Reconnect with a fresh token.
    Connection(String),
    /// Refused at CONNACK (bad or expired token, wrong authorizer).
    Refused(String),
    /// The broker will not send us this topic, and we cannot work without it.
    Subscribe(String),
    /// Could not queue a subscribe or publish.
    Queue(String),
}

impl fmt::Display for MqttError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            MqttError::Config(e) => write!(f, "MQTT settings: {e}"),
            MqttError::Connection(e) => write!(f, "MQTT connection: {e}"),
            MqttError::Refused(e) => write!(f, "MQTT broker refused the connection: {e}"),
            MqttError::Subscribe(t) => write!(f, "MQTT broker refused the subscription to {t}"),
            MqttError::Queue(e) => write!(f, "MQTT request could not be queued: {e}"),
        }
    }
}

impl std::error::Error for MqttError {}

#[derive(Debug)]
pub enum Event {
    /// CONNACK received; subscribed and the first events request is queued.
    Connected,
    Message(Message),
}

pub struct Connection {
    client: AsyncClient,
    events: mpsc::Receiver<Result<RawEvent, ConnectionError>>,
    driver: JoinHandle<()>,
    players: Vec<String>,
    heartbeat: Duration,
    next_heartbeat: Option<Instant>,
    /// Topics asked for but not sent yet, in order.
    unsent_topics: VecDeque<String>,
    /// Topics sent, by packet id, until the broker answers.
    unanswered_topics: HashMap<u16, String>,
}

impl Drop for Connection {
    fn drop(&mut self) {
        let _ = self.client.try_disconnect();
        self.driver.abort();
    }
}

fn tls_config() -> Result<rustls::ClientConfig, MqttError> {
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    // ring rather than aws-lc-rs: it cross-compiles with plain gcc (no
    // cmake/clang in the builder). Deprecated only for lacking
    // post-quantum key exchange, which AWS IoT does not need.
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    Ok(rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| MqttError::Config(e.to_string()))?
        .with_root_certificates(roots)
        .with_no_client_auth())
}

fn options(
    ep: &Endpoints,
    settings: &MqttSettings,
    access_token: &str,
) -> Result<MqttOptions, MqttError> {
    // Same client-id shape as yoto_api; must be unique per connection.
    let client_id = format!("YOTOAPI{}", uuid::Uuid::new_v4().simple());
    let mut opts = if ep.mqtt_url.starts_with("wss://") {
        // For WebSockets rumqttc takes host and port from the URL itself.
        let mut o = MqttOptions::new(client_id, ep.mqtt_url.clone(), 443);
        o.set_transport(Transport::wss_with_config(TlsConfiguration::Rustls(
            Arc::new(tls_config()?),
        )));
        o
    } else if let Some(addr) = ep.mqtt_url.strip_prefix("tcp://") {
        // Plain MQTT: local test brokers only. Never production.
        let (host, port) = addr
            .rsplit_once(':')
            .and_then(|(h, p)| {
                p.trim_end_matches('/')
                    .parse::<u16>()
                    .ok()
                    .map(|p| (h.to_string(), p))
            })
            .ok_or_else(|| MqttError::Config(format!("bad test broker address {addr:?}")))?;
        MqttOptions::new(client_id, host, port)
    } else {
        return Err(MqttError::Config(format!(
            "broker URL must start with wss:// (got {:?})",
            ep.mqtt_url
        )));
    };
    opts.set_keep_alive(settings.keepalive);
    opts.set_clean_session(true);
    opts.set_max_packet_size(MAX_PACKET, MAX_PACKET);
    opts.set_credentials(endpoints::mqtt_username(&ep.authorizer), access_token);
    Ok(opts)
}

impl Connection {
    /// Start connecting. Nothing is sent until `next` is polled; the first
    /// event is `Connected` or an error.
    pub fn open(
        ep: &Endpoints,
        settings: &MqttSettings,
        access_token: &str,
        players: Vec<String>,
    ) -> Result<Connection, MqttError> {
        let opts = options(ep, settings, access_token)?;
        // Room for 4 subscribes + 1 request per player, plus commands.
        let (client, mut eventloop) = AsyncClient::new(opts, 16 + players.len() * 8);
        let mut net = eventloop.network_options();
        net.set_connection_timeout(settings.connect_timeout.as_secs().max(1));
        eventloop.set_network_options(net);

        // rumqttc's poll() must not be cancelled mid-write, so it runs in
        // its own task and hands events over a channel. It stops at the
        // first error: no silent reconnect with a stale token.
        let (tx, rx) = mpsc::channel(64);
        let driver = tokio::spawn(async move {
            loop {
                match eventloop.poll().await {
                    Ok(ev) => {
                        if tx.send(Ok(ev)).await.is_err() {
                            return;
                        }
                    }
                    Err(e) => {
                        let _ = tx.send(Err(e)).await;
                        return;
                    }
                }
            }
        });
        Ok(Connection {
            client,
            events: rx,
            driver,
            players,
            heartbeat: settings.heartbeat,
            next_heartbeat: None,
            unsent_topics: VecDeque::new(),
            unanswered_topics: HashMap::new(),
        })
    }

    /// The next thing worth telling the caller. Sends the events heartbeat
    /// in between. Cancel-safe (the caller may select on it).
    pub async fn next(&mut self) -> Result<Event, MqttError> {
        loop {
            let heartbeat_due = self.next_heartbeat;
            tokio::select! {
                raw = self.events.recv() => match raw {
                    None => return Err(MqttError::Connection("event loop stopped".into())),
                    Some(Err(e)) => return Err(classify(e)),
                    Some(Ok(RawEvent::Incoming(Packet::ConnAck(ack)))) => {
                        if ack.code != ConnectReturnCode::Success {
                            return Err(MqttError::Refused(format!("{:?}", ack.code)));
                        }
                        self.on_connected()?;
                        return Ok(Event::Connected);
                    }
                    Some(Ok(RawEvent::Incoming(Packet::Publish(p)))) => {
                        return Ok(Event::Message(parse_message(&p.topic, &p.payload)));
                    }
                    Some(Ok(RawEvent::Outgoing(Outgoing::Subscribe(id)))) => {
                        if let Some(topic) = self.unsent_topics.pop_front() {
                            self.unanswered_topics.insert(id, topic);
                        }
                    }
                    Some(Ok(RawEvent::Incoming(Packet::SubAck(ack)))) => self.on_suback(&ack)?,
                    Some(Ok(_)) => continue,
                },
                _ = sleep_until(heartbeat_due.unwrap_or_else(Instant::now)), if heartbeat_due.is_some() => {
                    crate::debug!("Events heartbeat for {} player(s).", self.players.len());
                    self.request_all_events()?;
                    self.next_heartbeat = Some(Instant::now() + self.heartbeat);
                }
            }
        }
    }

    fn on_connected(&mut self) -> Result<(), MqttError> {
        for player in &self.players {
            for topic in endpoints::subscriptions(player) {
                self.client
                    .try_subscribe(topic.clone(), QOS)
                    .map_err(|e| MqttError::Queue(e.to_string()))?;
                self.unsent_topics.push_back(topic);
            }
        }
        // Ask for events now (the reply is a full report, which seeds the
        // merged state) and then every `heartbeat`.
        self.request_all_events()?;
        self.next_heartbeat = Some(Instant::now() + self.heartbeat);
        Ok(())
    }

    /// Without a player's live events we would sit there connected and never
    /// set a timer, so that is an error. The other topics only add detail.
    fn on_suback(&mut self, ack: &SubAck) -> Result<(), MqttError> {
        let topic = self.unanswered_topics.remove(&ack.pkid);
        if !ack.return_codes.contains(&SubscribeReasonCode::Failure) {
            return Ok(());
        }
        let topic = topic.unwrap_or_else(|| "an unknown topic".into());
        match endpoints::parse_topic(&topic) {
            Some((_, Ok(kind))) if kind != TopicKind::Events => {
                crate::warn!(
                    "The MQTT broker refused the subscription to {topic}; going on without it."
                );
                Ok(())
            }
            _ => Err(MqttError::Subscribe(topic)),
        }
    }

    fn request_all_events(&self) -> Result<(), MqttError> {
        self.players.iter().try_for_each(|p| self.request_events(p))
    }

    /// Ask one player for a full events report.
    pub fn request_events(&self, device_id: &str) -> Result<(), MqttError> {
        self.client
            .try_publish(
                endpoints::events_request(device_id),
                QOS,
                false,
                Vec::<u8>::new(),
            )
            .map_err(|e| MqttError::Queue(e.to_string()))
    }

    /// Queue `{"seconds": N}` on the player's sleep-timer topic.
    pub fn set_sleep_timer(&self, device_id: &str, seconds: u64) -> Result<(), MqttError> {
        let payload = serde_json::json!({ "seconds": seconds }).to_string();
        self.client
            .try_publish(endpoints::sleep_timer_set(device_id), QOS, false, payload)
            .map_err(|e| MqttError::Queue(e.to_string()))
    }

    /// `percent` is 0-100; it is snapped to the nearest of the player's 16
    /// steps before sending, and kept within the player's own limit
    /// (`max_step`, 0-16) if it reported one, as yoto_api does.
    pub fn set_volume(
        &self,
        device_id: &str,
        percent: u8,
        max_step: Option<u8>,
    ) -> Result<(), MqttError> {
        let limit = max_step.map_or(100, step_to_percent);
        let percent = percent.min(limit);
        let payload = serde_json::json!({ "volume": volume_step_percent(percent) }).to_string();
        self.client
            .try_publish(endpoints::volume_set(device_id), QOS, false, payload)
            .map_err(|e| MqttError::Queue(e.to_string()))
    }
}

/// The percentages the player's 16 hardware volume steps map to (0..=16),
/// the same table as yoto_api's `VOLUME_MAPPING_INVERTED`.
const VOLUME_STEPS: [u8; 17] = [
    0, 7, 13, 19, 25, 32, 38, 44, 50, 57, 63, 69, 75, 82, 88, 94, 100,
];

/// The step closest to `percent`; a tie goes to the quieter step.
pub fn volume_step_percent(percent: u8) -> u8 {
    let p = percent.min(100);
    *VOLUME_STEPS
        .iter()
        .min_by_key(|&&s| (s.abs_diff(p), s))
        .expect("table is not empty")
}

/// The percentage of a 0-16 hardware step.
fn step_to_percent(step: u8) -> u8 {
    VOLUME_STEPS[usize::from(step).min(VOLUME_STEPS.len() - 1)]
}

/// Only the broker's own answer counts as refused, not a TCP "connection
/// refused": that says nothing about the token.
fn classify(e: ConnectionError) -> MqttError {
    match e {
        ConnectionError::ConnectionRefused(code) => MqttError::Refused(format!("{code:?}")),
        other => MqttError::Connection(other.to_string()),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn volume_snaps_to_player_steps() {
        use super::volume_step_percent as v;
        assert_eq!(v(0), 0);
        assert_eq!(v(25), 25);
        assert_eq!(v(30), 32);
        assert_eq!(v(10), 7); // 7 and 13 tie at 3: the quieter one
        assert_eq!(v(1), 0);
        assert_eq!(v(4), 7);
        assert_eq!(v(99), 100);
        assert_eq!(v(255), 100);
    }
}
