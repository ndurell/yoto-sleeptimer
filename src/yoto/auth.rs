//! OAuth token requests and the refresh-token file.
//!
//! The refresh token rotates on every refresh: the old one stops working
//! the moment Yoto hands out the new one. So the new token is written to
//! disk (tmp file + rename, mode 0600) before anything else uses the new
//! access token, and the token is re-read from disk before every refresh,
//! never cached in memory across refreshes.
use std::fmt;
use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::endpoints::{Endpoints, AUDIENCE};
use super::models::TokenResponse;

#[derive(Debug)]
pub enum AuthError {
    /// No token file: not signed in yet.
    NoToken(PathBuf),
    EmptyToken(PathBuf),
    /// Yoto refused the refresh token (revoked, already used, or rotated
    /// by another process). Retrying will not help.
    Rejected(String),
    /// A non-2xx reply without an OAuth error body.
    Http(u16),
    Network(String),
    Malformed(String),
    /// A new refresh token arrived but could not be saved. The old one is
    /// already dead, so this is the worst case: sign in again.
    Persist(io::Error),
}

impl AuthError {
    /// Errors a quick retry cannot fix.
    pub fn is_permanent(&self) -> bool {
        matches!(
            self,
            AuthError::NoToken(_)
                | AuthError::EmptyToken(_)
                | AuthError::Rejected(_)
                | AuthError::Persist(_)
        )
    }
}

impl fmt::Display for AuthError {
    // Never prints a token; Auth0's error text does not contain one.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            AuthError::NoToken(p) => write!(f, "no refresh token at {}. Run the login step first (see the README).", p.display()),
            AuthError::EmptyToken(p) => write!(f, "{} is empty. Run the login step again (see the README).", p.display()),
            AuthError::Rejected(why) => write!(f, "Yoto rejected the refresh token ({why}). Sign in again with login --force (see the README)."),
            AuthError::Http(code) => write!(f, "token request failed with HTTP {code}"),
            AuthError::Network(e) => write!(f, "token request failed: {e}"),
            AuthError::Malformed(e) => write!(f, "token reply was not understood: {e}"),
            AuthError::Persist(e) => write!(f, "got a new refresh token but could not save it ({e}); the old one no longer works. Sign in again."),
        }
    }
}

impl std::error::Error for AuthError {}

/// The refresh-token file. Only ever written by `write`, atomically.
#[derive(Clone, Debug)]
pub struct TokenStore {
    path: PathBuf,
}

impl TokenStore {
    pub fn new(path: impl Into<PathBuf>) -> TokenStore {
        TokenStore { path: path.into() }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn read(&self) -> Result<String, AuthError> {
        match fs::read_to_string(&self.path) {
            Ok(s) if s.trim().is_empty() => Err(AuthError::EmptyToken(self.path.clone())),
            Ok(s) => Ok(s.trim().to_string()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                Err(AuthError::NoToken(self.path.clone()))
            }
            Err(e) => Err(AuthError::Malformed(format!(
                "cannot read {}: {e}",
                self.path.display()
            ))),
        }
    }

    /// Write next to the target and rename over it, so a crash mid-write
    /// never leaves a half-written token. Needs the directory to be
    /// writable, which is why compose mounts a directory, not the file.
    pub fn write(&self, token: &str) -> io::Result<()> {
        let dir = self
            .path
            .parent()
            .filter(|d| !d.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        fs::create_dir_all(dir)?;
        let mut tmp_name = self.path.file_name().unwrap_or_default().to_os_string();
        tmp_name.push(".tmp");
        let tmp = dir.join(tmp_name);
        // A leftover tmp file (earlier crash) would keep its old, possibly
        // wider mode through O_CREAT, and the token would be written into
        // it before any chmod. Remove it and create a fresh 0600 file.
        match fs::remove_file(&tmp) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        f.write_all(token.as_bytes())?;
        f.sync_all()?;
        drop(f);
        fs::rename(&tmp, &self.path)?;
        if let Ok(d) = fs::File::open(dir) {
            let _ = d.sync_all();
        }
        Ok(())
    }
}

/// A short-lived access token: the REST bearer and the MQTT password.
#[derive(Clone)]
pub struct AccessToken {
    pub value: String,
    pub expires_at: Instant,
}

impl fmt::Debug for AccessToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AccessToken")
            .field("value", &"<redacted>")
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

impl AccessToken {
    /// Still usable for at least `margin`?
    pub fn valid_for(&self, margin: Duration, now: Instant) -> bool {
        self.expires_at > now + margin
    }
}

/// POST a form to the token endpoint. An OAuth error in the reply becomes
/// `Rejected`, unless the status says the trouble is on the server's side.
async fn token_request(
    http: &reqwest::Client,
    ep: &Endpoints,
    form: &[(&str, &str)],
) -> Result<TokenResponse, AuthError> {
    let network = |e: reqwest::Error| AuthError::Network(e.without_url().to_string());
    let resp = http
        .post(&ep.token_url)
        .form(form)
        .send()
        .await
        .map_err(network)?;
    let status = resp.status();
    // Rate limits and server errors pass by themselves, even when their reply
    // looks like an OAuth error. The sign-in itself is still good.
    if status.as_u16() == 429 || status.is_server_error() {
        return Err(AuthError::Http(status.as_u16()));
    }
    let body = resp.bytes().await.map_err(network)?;
    let parsed: Option<TokenResponse> = serde_json::from_slice(&body).ok();

    if let Some(TokenResponse {
        error: Some(error),
        error_description,
        ..
    }) = &parsed
    {
        // invalid_grant = the refresh token or code is dead. Other OAuth
        // errors (invalid_client, unauthorized_client) are configuration
        // problems a retry cannot fix either.
        return Err(AuthError::Rejected(
            match error_description.as_deref().filter(|d| !d.is_empty()) {
                Some(why) => format!("{error}: {why}"),
                None => error.clone(),
            },
        ));
    }
    if !status.is_success() {
        return Err(AuthError::Http(status.as_u16()));
    }
    parsed.ok_or_else(|| AuthError::Malformed("not the expected JSON".into()))
}

fn access_token(reply: &TokenResponse, requested_at: Instant) -> Result<AccessToken, AuthError> {
    let value = reply
        .access_token
        .clone()
        .filter(|t| !t.is_empty())
        .ok_or_else(|| AuthError::Malformed("no access_token".into()))?;
    let ttl = Duration::from_secs(reply.expires_in.unwrap_or(3600));
    Ok(AccessToken {
        value,
        expires_at: requested_at + ttl,
    })
}

/// Exchange the stored refresh token for an access token, and save the
/// rotated refresh token before returning.
pub async fn refresh(
    http: &reqwest::Client,
    ep: &Endpoints,
    client_id: &str,
    store: &TokenStore,
) -> Result<AccessToken, AuthError> {
    let refresh_token = store.read()?;
    let started = Instant::now();
    let form = [
        ("client_id", client_id),
        ("grant_type", "refresh_token"),
        ("refresh_token", refresh_token.as_str()),
        ("audience", AUDIENCE),
    ];
    let reply = token_request(http, ep, &form).await?;
    let access = access_token(&reply, started);
    // Save first. If Yoto ever stops rotating, keep the current one.
    if let Some(new_refresh) = reply.refresh_token.filter(|t| !t.is_empty()) {
        if new_refresh != refresh_token {
            store.write(&new_refresh).map_err(AuthError::Persist)?;
            crate::info!("Refresh token rotated and saved.");
        }
    }
    access
}

/// What a sign-in returns. The refresh token is not saved yet.
pub struct SignIn {
    /// `None` when the app does not allow offline access.
    pub refresh_token: Option<String>,
    pub access: Result<AccessToken, AuthError>,
}

/// Exchange the authorization code from the sign-in callback for tokens.
pub async fn exchange_code(
    http: &reqwest::Client,
    ep: &Endpoints,
    client_id: &str,
    code: &str,
    verifier: &str,
    redirect_uri: &str,
) -> Result<SignIn, AuthError> {
    let started = Instant::now();
    let form = [
        ("grant_type", "authorization_code"),
        ("client_id", client_id),
        ("code", code),
        ("code_verifier", verifier),
        ("redirect_uri", redirect_uri),
    ];
    let reply = token_request(http, ep, &form).await?;
    Ok(SignIn {
        access: access_token(&reply, started),
        refresh_token: reply.refresh_token.filter(|t| !t.is_empty()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn write_is_atomic_and_private() {
        let dir = tempfile::tempdir().unwrap();
        let store = TokenStore::new(dir.path().join(".refresh_token"));
        assert!(matches!(store.read(), Err(AuthError::NoToken(_))));
        // A stale, world-readable tmp file from an earlier crash.
        let tmp = dir.path().join(".refresh_token.tmp");
        fs::write(&tmp, "stale").unwrap();
        fs::set_permissions(&tmp, fs::Permissions::from_mode(0o644)).unwrap();

        store.write("first").unwrap();
        store.write("second").unwrap();
        assert_eq!(store.read().unwrap(), "second");
        let mode = fs::metadata(store.path()).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert!(!tmp.exists(), "tmp file is renamed away");
    }

    #[test]
    fn empty_and_whitespace() {
        let dir = tempfile::tempdir().unwrap();
        let store = TokenStore::new(dir.path().join(".refresh_token"));
        fs::write(store.path(), " \n").unwrap();
        assert!(matches!(store.read(), Err(AuthError::EmptyToken(_))));
        fs::write(store.path(), "tok\n").unwrap();
        assert_eq!(store.read().unwrap(), "tok");
    }

    #[test]
    fn errors_never_print_the_token() {
        let e = AuthError::Rejected("invalid_grant: Unknown or invalid refresh token.".into());
        assert!(e.is_permanent());
        assert!(!AuthError::Http(503).is_permanent());
        assert!(!AuthError::Network("timeout".into()).is_permanent());
        let t = AccessToken {
            value: "secret-access".into(),
            expires_at: Instant::now(),
        };
        assert!(!format!("{t:?}").contains("secret-access"));
    }

    #[test]
    fn valid_for_margin() {
        let now = Instant::now();
        let t = AccessToken {
            value: String::new(),
            expires_at: now + Duration::from_secs(600),
        };
        assert!(t.valid_for(Duration::from_secs(300), now));
        assert!(!t.valid_for(Duration::from_secs(600), now));
    }
}
