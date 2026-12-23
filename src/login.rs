//! One-time sign-in, then save the refresh token.
//!
//! OAuth Authorization Code + PKCE with a loopback callback, which is what
//! Yoto recommends for command-line and headless apps (the older
//! device-code flow is deprecated). The browser can be on a different
//! machine from this program: either forward the callback port over SSH, or
//! copy the address the browser lands on and paste it here.
use std::collections::HashMap;
use std::time::Duration;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use reqwest::Url;
use ring::rand::{SecureRandom, SystemRandom};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;

use crate::config::Config;
use crate::yoto::api;
use crate::yoto::auth::{self, AuthError, TokenStore};
use crate::yoto::endpoints::{AUDIENCE, AUTHORIZE_URL};

/// How long to wait for the browser (or the pasted address).
pub const TIME_LIMIT: Duration = Duration::from_secs(600);
/// A browser may open a connection and send nothing on it.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_REQUEST: usize = 32 * 1024;

type Params = HashMap<String, String>;

/// `bytes` random bytes, as URL-safe text.
fn random_token(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    SystemRandom::new()
        .fill(&mut buf)
        .expect("the system's random number generator");
    URL_SAFE_NO_PAD.encode(buf)
}

fn pkce_challenge(verifier: &str) -> String {
    let digest = ring::digest::digest(&ring::digest::SHA256, verifier.as_bytes());
    URL_SAFE_NO_PAD.encode(digest)
}

fn authorize_url(cfg: &Config, challenge: &str, state: &str) -> String {
    let mut url = Url::parse(AUTHORIZE_URL).expect("constant URL");
    url.query_pairs_mut()
        .append_pair("response_type", "code")
        .append_pair("client_id", &cfg.client_id)
        .append_pair("redirect_uri", &cfg.redirect_uri)
        .append_pair("scope", &cfg.scopes)
        .append_pair("audience", AUDIENCE)
        .append_pair("code_challenge", challenge)
        .append_pair("code_challenge_method", "S256")
        .append_pair("state", state);
    url.into()
}

/// Query parameters by name. Blank ones are dropped.
fn query_params(query: &str) -> Params {
    // Url does the percent-decoding; the host is never used.
    let mut url = Url::parse("http://localhost/").expect("constant URL");
    url.set_query(Some(query));
    let mut params = Params::new();
    for (k, v) in url.query_pairs().filter(|(_, v)| !v.is_empty()) {
        params
            .entry(k.into_owned())
            .or_insert_with(|| v.into_owned());
    }
    params
}

/// The authorization code from the callback's parameters.
fn parse_callback(params: &Params, expected_state: &str) -> Result<String, String> {
    if let Some(error) = params.get("error") {
        let why = params.get("error_description").unwrap_or(error);
        return Err(format!("Yoto refused the sign-in: {why}"));
    }
    if params.get("state").map(String::as_str) != Some(expected_state) {
        return Err(
            "sign-in response did not match this login attempt (state mismatch)".to_string(),
        );
    }
    params
        .get("code")
        .cloned()
        .ok_or_else(|| "no authorization code in the sign-in response".to_string())
}

/// What the user pasted: the whole callback address, or just its query.
/// `None` if it is neither.
fn parse_pasted(line: &str) -> Option<Params> {
    let query = line.split_once('?').map_or(line, |(_, q)| q);
    let query = query.split('#').next().unwrap_or_default();
    let params = query_params(query);
    (params.contains_key("code") || params.contains_key("error")).then_some(params)
}

/// The query string if this is a GET for the callback path, or the HTTP
/// status to answer with (a browser may also ask for /favicon.ico).
fn callback_query<'a>(request_head: &'a str, path: &str) -> Result<&'a str, &'static str> {
    let mut words = request_head.lines().next().unwrap_or_default().split(' ');
    let (method, target) = (words.next(), words.next().unwrap_or_default());
    let (target_path, query) = target.split_once('?').unwrap_or((target, ""));
    if target_path != path {
        return Err("404 Not Found");
    }
    if method != Some("GET") {
        return Err("405 Method Not Allowed");
    }
    Ok(query)
}

fn page(status: &str, title: &str, body: &str) -> String {
    let html = format!(
        "<!doctype html><meta charset=\"utf-8\"><title>{title}</title>\n\
         <body style=\"font-family:sans-serif;max-width:32em;margin:4em auto\">\n\
         <h1>{title}</h1><p>{body}</p></body>"
    );
    format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\n\
         Content-Length: {}\r\nCache-Control: no-store\r\n\
         Referrer-Policy: no-referrer\r\nConnection: close\r\n\r\n{html}",
        html.len()
    )
}

/// Answer one browser connection. Returns the sign-in result if it was the
/// callback.
async fn answer(
    stream: &mut TcpStream,
    path: &str,
    state: &str,
) -> std::io::Result<Option<Result<String, String>>> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
        let n = stream.read(&mut chunk).await?;
        if n == 0 || buf.len() > MAX_REQUEST {
            return Ok(None);
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    let head = String::from_utf8_lossy(&buf);
    let (reply, result) = match callback_query(&head, path) {
        Err(status) => (page(status, status, ""), None),
        Ok(query) => {
            let result = parse_callback(&query_params(query), state);
            let reply = match &result {
                Ok(_) => page(
                    "200 OK",
                    "Signed in",
                    "You can close this tab and go back to the terminal.",
                ),
                Err(_) => page(
                    "200 OK",
                    "Sign-in failed",
                    "Go back to the terminal for details.",
                ),
            };
            (reply, Some(result))
        }
    };
    // A browser that went away does not make the result any less valid.
    if stream.write_all(reply.as_bytes()).await.is_ok() && stream.shutdown().await.is_ok() {
        // Let it finish reading, because the program may exit right after.
        let drain = async { while matches!(stream.read(&mut chunk).await, Ok(n) if n > 0) {} };
        let _ = tokio::time::timeout(Duration::from_secs(1), drain).await;
    }
    Ok(result)
}

/// Answer browser connections until cancelled, reporting callback results.
async fn serve_callback(
    listener: TcpListener,
    path: String,
    state: String,
    results: mpsc::UnboundedSender<Result<String, String>>,
) {
    loop {
        let Ok((mut stream, _)) = listener.accept().await else {
            tokio::time::sleep(Duration::from_millis(100)).await;
            continue;
        };
        // Each connection on its own: browsers open spare ones and leave
        // them idle.
        let (path, state, results) = (path.clone(), state.clone(), results.clone());
        tokio::spawn(async move {
            let answered =
                tokio::time::timeout(REQUEST_TIMEOUT, answer(&mut stream, &path, &state)).await;
            if let Ok(Ok(Some(result))) = answered {
                let _ = results.send(result);
            }
        });
    }
}

/// The code from whichever comes first: the browser reaching the local
/// callback, or the user pasting the callback address into the terminal.
async fn wait_for_code(
    cfg: &Config,
    state: &str,
    mut paste: mpsc::UnboundedReceiver<String>,
    print: &mut impl FnMut(&str),
) -> Result<String, String> {
    let url = Url::parse(&cfg.redirect_uri)
        .map_err(|e| format!("YOTO_REDIRECT_URI {:?} is not a URL: {e}", cfg.redirect_uri))?;
    let port = url.port().unwrap_or(80);
    let path = match url.path() {
        "" => "/".to_string(),
        p => p.to_string(),
    };

    // `results` stays open even without a listener: then only pasting works.
    let (results, mut from_browser) = mpsc::unbounded_channel();
    let bind = cfg.login_bind.as_str();
    // Dropping the set when we return closes the listener.
    let mut server = tokio::task::JoinSet::new();
    match TcpListener::bind((bind, port)).await {
        Ok(l) => {
            server.spawn(serve_callback(l, path, state.to_string(), results.clone()));
        }
        Err(e) => print(&format!(
            "(Could not listen on {bind}:{port}: {e}. Use the paste option.)"
        )),
    }

    let mut paste_open = true;
    loop {
        tokio::select! {
            Some(result) = from_browser.recv() => return result,
            line = paste.recv(), if paste_open => match line.as_deref().map(str::trim) {
                None => paste_open = false, // no terminal attached
                Some("") => {}
                Some(line) => match parse_pasted(line) {
                    Some(params) => return parse_callback(&params, state),
                    None => print(
                        "That doesn't look like the callback address \
                         (it should contain ?code=...). Try again.",
                    ),
                },
            },
        }
    }
}

/// Sign in and save the refresh token. `paste` carries lines typed into the
/// terminal; `print` shows one line to the user. True if it worked.
pub async fn login(
    cfg: &Config,
    force: bool,
    paste: mpsc::UnboundedReceiver<String>,
    time_limit: Duration,
    mut print: impl FnMut(&str),
) -> bool {
    let store = TokenStore::new(cfg.token_file());
    let file = store.path().display().to_string();
    if !force {
        match store.read() {
            Err(AuthError::NoToken(_) | AuthError::EmptyToken(_)) => {}
            Ok(_) => {
                print(&format!("A refresh token already exists at {file}."));
                print("Run login again with --force to replace it.");
                return false;
            }
            Err(e) => {
                print(&format!("Cannot tell whether you are signed in: {e}"));
                return false;
            }
        }
    }

    let verifier = random_token(64);
    let state = random_token(24);
    let url = authorize_url(cfg, &pkce_challenge(&verifier), &state);
    for line in [
        "",
        "1. Open this link in a browser and sign in with your Yoto account:",
        "",
        &format!("   {url}"),
        "",
        &format!("2. Yoto then sends the browser to {}.", cfg.redirect_uri),
        "   - Browser on this machine, or the port forwarded over SSH:",
        "     it finishes by itself.",
        "   - Otherwise the browser shows a \"can't connect\" page. That's fine:",
        "     copy the full address from its address bar and paste it here.",
        "",
        "Waiting (10 minutes max)...",
    ] {
        print(line);
    }

    let waiting = wait_for_code(cfg, &state, paste, &mut print);
    let code = match tokio::time::timeout(time_limit, waiting).await {
        Ok(Ok(code)) => code,
        Ok(Err(e)) => {
            print(&format!("Sign-in failed: {e}"));
            return false;
        }
        Err(_) => {
            print("Timed out. Run login again.");
            return false;
        }
    };

    let http = api::http_client();
    let signed_in = match auth::exchange_code(
        &http,
        &cfg.endpoints,
        &cfg.client_id,
        &code,
        &verifier,
        &cfg.redirect_uri,
    )
    .await
    {
        Ok(s) => s,
        Err(e) => {
            let why = match e {
                AuthError::Rejected(why) => why,
                other => other.to_string(),
            };
            print(&format!("Sign-in failed: token exchange failed: {why}"));
            return false;
        }
    };
    let Some(refresh_token) = signed_in.refresh_token else {
        print(
            "Yoto did not return a refresh token. Check that your app allows \
             offline_access / refresh tokens (see the README).",
        );
        return false;
    };
    if let Err(e) = store.write(&refresh_token) {
        print(&format!(
            "Signed in, but could not save the token to {file}: {e}. \
             Fix that and run login again (see the README)."
        ));
        return false;
    }

    // The token is saved; the rest is just a friendly check.
    let players = match signed_in.access {
        Ok(access) => api::list_devices(&http, &cfg.endpoints, &access)
            .await
            .map_err(|e| e.to_string()),
        Err(e) => Err(e.to_string()),
    };
    if let Err(e) = &players {
        print(&format!(
            "(Saved the token, but listing players failed: {e})"
        ));
    }
    print("");
    print(&format!(
        "Signed in. Token saved to {file} (keep it private)."
    ));
    match players.as_deref() {
        Ok([]) => print("No Yoto players found on this account."),
        Ok(players) => {
            let names: Vec<&str> = players.iter().map(|d| d.display_name()).collect();
            print(&format!("Players on this account: {}", names.join(", ")));
        }
        Err(_) => {}
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn params(query: &str) -> Params {
        query_params(query)
    }

    #[test]
    fn authorize_url_has_everything_yoto_needs() {
        let cfg =
            Config::from_lookup(|k| (k == "YOTO_CLIENT_ID").then(|| "check dummy&x".to_string()))
                .unwrap();
        let url = authorize_url(&cfg, "chal", "st");
        assert!(url.starts_with("https://login.yotoplay.com/authorize?"));
        let url = Url::parse(&url).unwrap();
        let got: Vec<(String, String)> = url.query_pairs().into_owned().collect();
        let want = [
            ("response_type", "code"),
            ("client_id", "check dummy&x"),
            ("redirect_uri", "http://127.0.0.1:8787/callback"),
            (
                "scope",
                "openid profile offline_access family:devices:view family:devices:control",
            ),
            ("audience", "https://api.yotoplay.com"),
            ("code_challenge", "chal"),
            ("code_challenge_method", "S256"),
            ("state", "st"),
        ];
        assert_eq!(got, want.map(|(k, v)| (k.to_string(), v.to_string())));
    }

    #[test]
    fn pkce() {
        // The example from RFC 7636, appendix B.
        assert_eq!(
            pkce_challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
        let verifier = random_token(64);
        assert!((43..=128).contains(&verifier.len()));
        assert!(verifier
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'));
        assert_ne!(verifier, random_token(64));
    }

    #[test]
    fn callback_parsing() {
        assert_eq!(
            parse_callback(&params("code=a%2Fb&state=s"), "s"),
            Ok("a/b".to_string())
        );
        let err = |q: &str| parse_callback(&params(q), "s").unwrap_err();
        assert!(err("code=c&state=x").contains("state mismatch"));
        assert!(err("code=c").contains("state mismatch"));
        assert!(err("state=s&code=").contains("no authorization code"));
        assert_eq!(
            err("error=access_denied"),
            "Yoto refused the sign-in: access_denied"
        );
        assert_eq!(
            err("error=access_denied&error_description=Not+today"),
            "Yoto refused the sign-in: Not today"
        );
    }

    #[test]
    fn pasted_addresses() {
        let code = |line: &str| parse_pasted(line).and_then(|p| p.get("code").cloned());
        let full = "http://127.0.0.1:8787/callback?code=abc&state=st#top";
        assert_eq!(code(full).as_deref(), Some("abc"));
        assert_eq!(code("code=abc&state=st").as_deref(), Some("abc"));
        assert!(parse_pasted("http://127.0.0.1:8787/callback?error=x").is_some());
        for junk in ["y", "http://127.0.0.1:8787/callback", "code=", "?"] {
            assert!(parse_pasted(junk).is_none(), "{junk}");
        }
    }

    #[test]
    fn only_the_callback_path_counts() {
        let q = |head: &str| callback_query(head, "/callback").map(str::to_string);
        assert_eq!(
            q("GET /callback?code=c HTTP/1.1\r\nHost: x\r\n\r\n"),
            Ok("code=c".to_string())
        );
        assert_eq!(q("GET /callback HTTP/1.1\r\n\r\n"), Ok(String::new()));
        assert_eq!(q("GET /favicon.ico HTTP/1.1\r\n\r\n"), Err("404 Not Found"));
        assert_eq!(
            q("POST /callback?code=c HTTP/1.1\r\n\r\n"),
            Err("405 Method Not Allowed")
        );
        assert_eq!(q(""), Err("404 Not Found"));
    }
}
