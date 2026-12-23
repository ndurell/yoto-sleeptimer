//! Local stand-ins for Yoto: an HTTP server for the token and device-list
//! endpoints, and a tiny MQTT 3.1.1 broker over plain TCP. No network.
#![allow(dead_code)]
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::BytesMut;
use rumqttc::{
    ConnAck, ConnectReturnCode, Packet, PubAck, Publish, QoS, SubAck, SubscribeReasonCode,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;

pub fn fixture(name: &str) -> String {
    let path = format!("{}/tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"));
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"))
}

pub async fn wait_for(what: &str, timeout: Duration, mut cond: impl FnMut() -> bool) {
    let deadline = tokio::time::Instant::now() + timeout;
    while !cond() {
        if tokio::time::Instant::now() > deadline {
            panic!("timed out waiting for {what}");
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

// ---------------------------------------------------------------- HTTP

#[derive(Clone, Debug)]
pub struct HttpRequest {
    pub method: String,
    pub path: String,
    /// Lower-case names.
    pub headers: Vec<(String, String)>,
    pub body: String,
}

impl HttpRequest {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.as_str())
    }
}

pub struct FakeHttp {
    pub base: String,
    pub requests: Arc<Mutex<Vec<HttpRequest>>>,
    /// (status, body) for POST /oauth/token.
    pub token_reply: Arc<Mutex<(u16, String)>>,
    /// (status, body) for GET /device-v2/devices/mine.
    pub devices_reply: Arc<Mutex<(u16, String)>>,
    /// How long POST /oauth/token waits (after logging the request) before
    /// it replies, to hold a refresh in flight.
    pub token_delay: Arc<Mutex<Duration>>,
}

impl FakeHttp {
    pub async fn start() -> FakeHttp {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let token_reply = Arc::new(Mutex::new((200, fixture("token_refresh.json"))));
        let devices_reply = Arc::new(Mutex::new((200, fixture("devices_mine.json"))));
        let token_delay = Arc::new(Mutex::new(Duration::ZERO));
        let (r, t, d, w) = (
            requests.clone(),
            token_reply.clone(),
            devices_reply.clone(),
            token_delay.clone(),
        );
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    return;
                };
                let (r, t, d, w) = (r.clone(), t.clone(), d.clone(), w.clone());
                tokio::spawn(async move {
                    let _ = serve_http(stream, r, t, d, w).await;
                });
            }
        });
        FakeHttp {
            base,
            requests,
            token_reply,
            devices_reply,
            token_delay,
        }
    }

    pub fn token_url(&self) -> String {
        format!("{}/oauth/token", self.base)
    }

    pub fn count(&self, method: &str, path: &str) -> usize {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.method == method && r.path == path)
            .count()
    }
}

async fn serve_http(
    mut stream: TcpStream,
    requests: Arc<Mutex<Vec<HttpRequest>>>,
    token_reply: Arc<Mutex<(u16, String)>>,
    devices_reply: Arc<Mutex<(u16, String)>>,
    token_delay: Arc<Mutex<Duration>>,
) -> std::io::Result<()> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let head_end = loop {
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            return Ok(());
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i + 4;
        }
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
    let mut lines = head.split("\r\n");
    let mut first = lines.next().unwrap_or_default().split(' ');
    let method = first.next().unwrap_or_default().to_string();
    let path = first.next().unwrap_or_default().to_string();
    let headers: Vec<(String, String)> = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string()))
        .collect();
    let len: usize = headers
        .iter()
        .find(|(k, _)| k == "content-length")
        .and_then(|(_, v)| v.parse().ok())
        .unwrap_or(0);
    while buf.len() < head_end + len {
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    let body = String::from_utf8_lossy(&buf[head_end..]).to_string();
    let (status, reply) = match (method.as_str(), path.as_str()) {
        ("POST", "/oauth/token") => token_reply.lock().unwrap().clone(),
        ("GET", "/device-v2/devices/mine") => devices_reply.lock().unwrap().clone(),
        _ => (404, "{}".to_string()),
    };
    let delay = if method == "POST" && path == "/oauth/token" {
        *token_delay.lock().unwrap()
    } else {
        Duration::ZERO
    };
    requests.lock().unwrap().push(HttpRequest {
        method,
        path,
        headers,
        body,
    });
    if !delay.is_zero() {
        tokio::time::sleep(delay).await;
    }
    let resp = format!(
        "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
        reply.len()
    );
    stream.write_all(resp.as_bytes()).await?;
    stream.shutdown().await
}

// ---------------------------------------------------------------- MQTT

#[derive(Clone, Debug, Default)]
pub struct BrokerLog {
    /// (username, password) per CONNECT.
    pub connects: Vec<(String, String)>,
    pub subscriptions: Vec<(String, QoS)>,
    /// What the client published: (topic, payload, qos).
    pub publishes: Vec<(String, String, QoS)>,
}

impl BrokerLog {
    pub fn published_to(&self, topic: &str) -> Vec<(String, QoS)> {
        self.publishes
            .iter()
            .filter(|(t, _, _)| t == topic)
            .map(|(_, p, q)| (p.clone(), *q))
            .collect()
    }
}

enum Cmd {
    Publish(String, String),
    DropConnection,
}

/// What the broker says no to.
#[derive(Default)]
pub struct Refuse {
    pub login: bool,
    pub topic: Option<String>,
}

pub struct FakeBroker {
    pub url: String,
    pub log: Arc<Mutex<BrokerLog>>,
    pub refuse: Arc<Mutex<Refuse>>,
    cmds: mpsc::UnboundedSender<Cmd>,
}

impl FakeBroker {
    pub async fn start() -> FakeBroker {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("tcp://{}", listener.local_addr().unwrap());
        let log = Arc::new(Mutex::new(BrokerLog::default()));
        let (tx, mut rx) = mpsc::unbounded_channel();
        let l = log.clone();
        let refuse = Arc::new(Mutex::new(Refuse::default()));
        let no = refuse.clone();
        tokio::spawn(async move {
            // One client at a time, like the watcher.
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    return;
                };
                if serve_mqtt(stream, &l, &no, &mut rx).await.is_none() {
                    return;
                }
            }
        });
        FakeBroker {
            url,
            log,
            refuse,
            cmds: tx,
        }
    }

    /// Send a message to the connected client, as a player would.
    pub fn publish(&self, topic: &str, payload: &str) {
        let _ = self.cmds.send(Cmd::Publish(topic.into(), payload.into()));
    }

    pub fn drop_connection(&self) {
        let _ = self.cmds.send(Cmd::DropConnection);
    }

    pub fn log(&self) -> BrokerLog {
        self.log.lock().unwrap().clone()
    }
}

/// `None` when the command channel closed (test over).
async fn serve_mqtt(
    mut stream: TcpStream,
    log: &Arc<Mutex<BrokerLog>>,
    refuse: &Arc<Mutex<Refuse>>,
    cmds: &mut mpsc::UnboundedReceiver<Cmd>,
) -> Option<()> {
    let mut inbuf = BytesMut::new();
    let mut chunk = [0u8; 4096];
    loop {
        // Decode everything already buffered.
        while let Ok(packet) = Packet::read(&mut inbuf, 1 << 20) {
            {
                let mut out = BytesMut::new();
                match packet {
                    Packet::Connect(c) => {
                        let login = c
                            .login
                            .map(|l| (l.username, l.password))
                            .unwrap_or_default();
                        log.lock().unwrap().connects.push(login);
                        let code = if refuse.lock().unwrap().login {
                            ConnectReturnCode::NotAuthorized
                        } else {
                            ConnectReturnCode::Success
                        };
                        Packet::ConnAck(ConnAck::new(code, false))
                            .write(&mut out, 1 << 20)
                            .ok()?;
                    }
                    Packet::Subscribe(s) => {
                        let codes = s
                            .filters
                            .iter()
                            .map(|f| match &refuse.lock().unwrap().topic {
                                Some(t) if *t == f.path => SubscribeReasonCode::Failure,
                                _ => SubscribeReasonCode::Success(f.qos),
                            })
                            .collect();
                        log.lock()
                            .unwrap()
                            .subscriptions
                            .extend(s.filters.into_iter().map(|f| (f.path, f.qos)));
                        Packet::SubAck(SubAck::new(s.pkid, codes))
                            .write(&mut out, 1 << 20)
                            .ok()?;
                    }
                    Packet::Publish(p) => {
                        log.lock().unwrap().publishes.push((
                            p.topic.clone(),
                            String::from_utf8_lossy(&p.payload).to_string(),
                            p.qos,
                        ));
                        if p.qos == QoS::AtLeastOnce {
                            Packet::PubAck(PubAck::new(p.pkid))
                                .write(&mut out, 1 << 20)
                                .ok()?;
                        }
                    }
                    Packet::PingReq => {
                        Packet::PingResp.write(&mut out, 1 << 20).ok()?;
                    }
                    Packet::Disconnect => return Some(()),
                    _ => {}
                }
                if !out.is_empty() && stream.write_all(&out).await.is_err() {
                    return Some(());
                }
            }
        }
        // Err from read = needs more bytes.
        tokio::select! {
            n = stream.read(&mut chunk) => match n {
                Ok(0) | Err(_) => return Some(()),
                Ok(n) => inbuf.extend_from_slice(&chunk[..n]),
            },
            cmd = cmds.recv() => match cmd? {
                Cmd::Publish(topic, payload) => {
                    let mut out = BytesMut::new();
                    Packet::Publish(Publish::new(topic, QoS::AtMostOnce, payload)).write(&mut out, 1 << 20).ok()?;
                    if stream.write_all(&out).await.is_err() {
                        return Some(());
                    }
                }
                Cmd::DropConnection => return Some(()),
            },
        }
    }
}
