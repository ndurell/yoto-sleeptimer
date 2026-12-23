//! Sign in from start to finish against local fakes: the test plays the
//! browser (or the person pasting the address), and a fake server stands in
//! for Yoto's token and device-list endpoints.
mod fakes;

use std::collections::HashMap;
use std::os::unix::fs::PermissionsExt;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use fakes::{fixture, wait_for, FakeHttp};
use reqwest::Url;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use yoto_sleeptimer::config::Config;
use yoto_sleeptimer::login::login;

const WAIT: Duration = Duration::from_secs(5);

struct Rig {
    http: FakeHttp,
    /// Deleted when the test ends.
    _dir: tempfile::TempDir,
    cfg: Config,
    output: Arc<Mutex<Vec<String>>>,
}

impl Rig {
    async fn new() -> Rig {
        // A port that was free a moment ago.
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .and_then(|l| l.local_addr())
            .unwrap()
            .port();
        let dir = tempfile::tempdir().unwrap();
        let env: HashMap<&str, String> = [
            ("YOTO_CLIENT_ID", "check-dummy".to_string()),
            // A folder that does not exist yet.
            ("DATA_DIR", dir.path().join("data").display().to_string()),
            (
                "YOTO_REDIRECT_URI",
                format!("http://127.0.0.1:{port}/callback"),
            ),
        ]
        .into();
        let mut cfg = Config::from_lookup(|k| env.get(k).cloned()).unwrap();
        let http = FakeHttp::start().await;
        cfg.endpoints.token_url = http.token_url();
        cfg.endpoints.api_base = http.base.clone();
        Rig {
            http,
            _dir: dir,
            cfg,
            output: Arc::default(),
        }
    }

    fn start(&self, force: bool, limit: Duration) -> (JoinHandle<bool>, Paste) {
        let (tx, rx) = mpsc::unbounded_channel();
        let (cfg, output) = (self.cfg.clone(), self.output.clone());
        let task = tokio::spawn(async move {
            login(&cfg, force, rx, limit, |line| {
                output.lock().unwrap().push(line.to_string())
            })
            .await
        });
        (task, tx)
    }

    fn output(&self) -> String {
        self.output.lock().unwrap().join("\n")
    }

    /// The sign-in link's parameters, once it is waiting for the browser.
    async fn link(&self) -> HashMap<String, String> {
        wait_for("the sign-in link", WAIT, || {
            self.output().contains("Waiting (")
        })
        .await;
        let output = self.output();
        let link = output.lines().find(|l| l.contains("/authorize?")).unwrap();
        let link = Url::parse(link.trim()).unwrap();
        link.query_pairs().into_owned().collect()
    }

    /// What the browser would be redirected to.
    fn callback(&self, query: &[(&str, &str)]) -> Url {
        Url::parse_with_params(&self.cfg.redirect_uri, query).unwrap()
    }

    fn token(&self) -> Option<String> {
        std::fs::read_to_string(self.cfg.token_file()).ok()
    }

    fn put_token(&self, token: &str) {
        std::fs::create_dir_all(&self.cfg.data_dir).unwrap();
        std::fs::write(self.cfg.token_file(), token).unwrap();
    }
}

type Paste = mpsc::UnboundedSender<String>;

async fn finish(task: JoinHandle<bool>) -> bool {
    tokio::time::timeout(WAIT, task).await.unwrap().unwrap()
}

/// GET like a browser, retrying until the listener is up.
async fn browse(url: Url) -> (u16, String) {
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        match reqwest::get(url.clone()).await {
            Ok(r) => return (r.status().as_u16(), r.text().await.unwrap()),
            Err(e) if tokio::time::Instant::now() > deadline => panic!("{e}"),
            Err(_) => tokio::time::sleep(Duration::from_millis(20)).await,
        }
    }
}

#[tokio::test]
async fn browser_callback_signs_in_and_lists_the_players() {
    let rig = Rig::new().await;
    let (task, _paste) = rig.start(false, WAIT);
    let link = rig.link().await;

    // An idle spare connection and a favicon request must not get in the way.
    let port = Url::parse(&rig.cfg.redirect_uri).unwrap().port().unwrap();
    let mut other = rig.callback(&[]);
    other.set_path("/favicon.ico");
    assert_eq!(browse(other).await.0, 404);
    let _idle = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .unwrap();

    let url = rig.callback(&[("code", "fake-code"), ("state", &link["state"])]);
    let (status, page) = browse(url).await;
    assert_eq!(status, 200);
    assert!(page.contains("Signed in"), "{page}");
    assert!(finish(task).await, "{}", rig.output());

    // The refresh token is saved, private, with nothing left behind.
    assert_eq!(rig.token().as_deref(), Some("fake-refresh-2"));
    let mode = std::fs::metadata(rig.cfg.token_file())
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);
    assert_eq!(std::fs::read_dir(&rig.cfg.data_dir).unwrap().count(), 1);

    // The exchange carried the code and the verifier behind the challenge.
    let requests = rig.http.requests.lock().unwrap().clone();
    let paths: Vec<&str> = requests.iter().map(|r| r.path.as_str()).collect();
    assert_eq!(paths, ["/oauth/token", "/device-v2/devices/mine"]);
    let form = Url::parse(&format!("http://x/?{}", requests[0].body)).unwrap();
    let form: HashMap<String, String> = form.query_pairs().into_owned().collect();
    assert_eq!(form["grant_type"], "authorization_code");
    assert_eq!(form["client_id"], "check-dummy");
    assert_eq!(form["code"], "fake-code");
    assert_eq!(form["redirect_uri"], rig.cfg.redirect_uri);
    assert_eq!(link["code_challenge"], s256(&form["code_verifier"]));
    assert_eq!(
        requests[1].header("authorization"),
        Some("Bearer fake-access-1")
    );

    let output = rig.output();
    assert!(output.contains("Players on this account: Bedroom, Playroom"));
    for secret in ["fake-refresh-2", "fake-access-1", "fake-code"] {
        assert!(!output.contains(secret), "{output}");
    }
}

fn s256(verifier: &str) -> String {
    use base64::Engine;
    let digest = ring::digest::digest(&ring::digest::SHA256, verifier.as_bytes());
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest)
}

#[tokio::test]
async fn pasting_the_address_signs_in() {
    let mut rig = Rig::new().await;
    // Nothing can listen here, as when the port is taken.
    rig.cfg.login_bind = "192.0.2.1".into();
    let (task, paste) = rig.start(false, WAIT);
    let link = rig.link().await;
    paste.send("\n".into()).unwrap();
    paste.send("what?\n".into()).unwrap();
    let url = rig.callback(&[("code", "fake-code"), ("state", &link["state"])]);
    paste.send(format!("  {url}\n")).unwrap();
    assert!(finish(task).await, "{}", rig.output());
    assert_eq!(rig.token().as_deref(), Some("fake-refresh-2"));
    assert!(rig.output().contains("Use the paste option"));
    assert!(rig.output().contains("doesn't look like the callback"));
}

#[tokio::test]
async fn state_mismatch_is_refused() {
    let rig = Rig::new().await;
    let (task, _paste) = rig.start(false, WAIT);
    rig.link().await;
    let url = rig.callback(&[("code", "fake-code"), ("state", "someone-elses")]);
    assert!(browse(url).await.1.contains("Sign-in failed"));
    assert!(!finish(task).await);
    assert!(rig.output().contains("state mismatch"));
    assert_eq!(rig.token(), None);
    assert!(rig.http.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn refused_sign_in_is_reported() {
    let rig = Rig::new().await;
    // No terminal attached: only the callback is left.
    let (task, paste) = rig.start(false, WAIT);
    drop(paste);
    let link = rig.link().await;
    let url = rig.callback(&[
        ("error", "access_denied"),
        ("error_description", "Scopes not allowed"),
        ("state", &link["state"]),
    ]);
    browse(url).await;
    assert!(!finish(task).await);
    assert!(rig
        .output()
        .contains("Yoto refused the sign-in: Scopes not allowed"));
    assert_eq!(rig.token(), None);
}

/// Sign in by pasting; returns whether it worked.
async fn paste_through(rig: &Rig, force: bool) -> bool {
    let (task, paste) = rig.start(force, WAIT);
    let link = rig.link().await;
    paste
        .send(format!("code=fake-code&state={}\n", link["state"]))
        .unwrap();
    finish(task).await
}

#[tokio::test]
async fn failed_exchange_keeps_the_old_token() {
    let rig = Rig::new().await;
    rig.put_token("old");
    *rig.http.token_reply.lock().unwrap() = (403, fixture("token_invalid_grant.json"));
    assert!(!paste_through(&rig, true).await);
    assert!(rig.output().contains("token exchange failed"));
    assert_eq!(rig.token().as_deref(), Some("old"));

    // An app without offline access: a reply, but no refresh token.
    rig.output.lock().unwrap().clear();
    *rig.http.token_reply.lock().unwrap() = (200, r#"{"access_token":"fake-access-1"}"#.into());
    assert!(!paste_through(&rig, true).await);
    assert!(rig.output().contains("did not return a refresh token"));
    assert_eq!(rig.token().as_deref(), Some("old"));
}

#[tokio::test]
async fn token_is_kept_when_listing_players_fails() {
    let rig = Rig::new().await;
    *rig.http.devices_reply.lock().unwrap() = (403, "{}".into());
    assert!(paste_through(&rig, false).await);
    assert!(rig.output().contains("listing players failed"));
    assert_eq!(rig.token().as_deref(), Some("fake-refresh-2"));
}

#[tokio::test]
async fn existing_token_is_kept_without_force() {
    let rig = Rig::new().await;
    rig.put_token("old\n");
    let (task, _paste) = rig.start(false, WAIT);
    assert!(!finish(task).await);
    assert!(rig.output().contains("--force"));
    assert!(!rig.output().contains("authorize?"));
    assert_eq!(rig.token().as_deref(), Some("old\n"));
    assert!(rig.http.requests.lock().unwrap().is_empty());

    assert!(paste_through(&rig, true).await);
    assert_eq!(rig.token().as_deref(), Some("fake-refresh-2"));
}

#[tokio::test]
async fn gives_up_after_the_time_limit() {
    let rig = Rig::new().await;
    let (task, _paste) = rig.start(false, Duration::from_millis(100));
    assert!(!finish(task).await);
    assert!(rig.output().contains("Timed out"));
    assert_eq!(rig.token(), None);
}
