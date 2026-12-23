//! `yoto-sleeptimer [run|login [--force]|check]`. `run` (the default) watches
//! the players forever, `login` signs in once and saves a refresh token, and
//! `check` validates the settings and exits.
use std::io::BufRead;
use std::path::Path;
use std::process::ExitCode;
use std::time::Duration;

use tokio::sync::mpsc;
use yoto_sleeptimer::config::{self, Config};
use yoto_sleeptimer::run::Runtime;
use yoto_sleeptimer::{error, info, log, login, warn};

/// After Yoto rejects the token, ask again this rarely. Signing in again and
/// restarting picks up the new token straight away.
const REJECTED_RETRY: Duration = Duration::from_secs(300);

const USAGE: &str = "\
usage: yoto-sleeptimer [run | login [--force] | check]

Automatically arm a sleep timer whenever a Yoto player starts playing.

  run      watch the players (default)
  login    sign in to Yoto and save a refresh token
           --force  replace an existing token
  check    validate settings and exit";

#[derive(Debug, PartialEq, Eq)]
enum Command {
    Run,
    Login { force: bool },
    Check,
    Help,
}

fn parse_args(args: &[String]) -> Result<Command, String> {
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    if args.iter().any(|a| matches!(*a, "-h" | "--help" | "help")) {
        return Ok(Command::Help);
    }
    match args.as_slice() {
        [] | ["run"] => Ok(Command::Run),
        ["login"] => Ok(Command::Login { force: false }),
        ["login", "--force"] => Ok(Command::Login { force: true }),
        ["check"] => Ok(Command::Check),
        other => Err(format!("unknown command: {}", other.join(" "))),
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let command = match parse_args(&args) {
        Ok(Command::Help) => {
            println!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        Ok(c) => c,
        Err(e) => {
            eprintln!("{e}\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    // Before any thread starts: this sets environment variables (TZ too).
    let loaded = config::load_dotenv(Path::new(".env")).and_then(|()| Config::from_env());
    let cfg = match loaded {
        Ok(c) => c,
        Err(e) => {
            eprintln!("Config error: {e}");
            return ExitCode::from(2);
        }
    };
    log::set_level(cfg.log_level);
    if command == Command::Check {
        check(&cfg);
        return ExitCode::SUCCESS;
    }

    // Same provider for every TLS user in the process (see yoto/mqtt.rs).
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("async runtime");
    match command {
        Command::Login { force } => runtime.block_on(sign_in(cfg, force)),
        _ => runtime.block_on(run_forever(cfg)),
    }
}

async fn sign_in(cfg: Config, force: bool) -> ExitCode {
    let (tx, paste) = mpsc::unbounded_channel();
    // A plain thread, not tokio's stdin: a blocked read cannot be cancelled,
    // and the runtime would wait for it on exit, so login would hang until
    // Enter was pressed. This thread is simply abandoned.
    std::thread::spawn(move || {
        let mut stdin = std::io::stdin().lock();
        let mut line = Vec::new();
        // Ends when no terminal is attached; the callback still works then.
        while matches!(stdin.read_until(b'\n', &mut line), Ok(n) if n > 0) {
            if tx
                .send(String::from_utf8_lossy(&line).into_owned())
                .is_err()
            {
                return;
            }
            line.clear();
        }
    });
    let signed_in = login::login(&cfg, force, paste, login::TIME_LIMIT, |line| {
        println!("{line}")
    });
    tokio::select! {
        ok = signed_in => if ok { ExitCode::SUCCESS } else { ExitCode::FAILURE },
        _ = shutdown() => ExitCode::from(130),
    }
}

fn check(cfg: &Config) {
    let token = cfg.token_file();
    let present = std::fs::metadata(&token)
        .map(|m| m.len() > 0)
        .unwrap_or(false);
    println!("Client ID:     set");
    println!(
        "Token file:    {} ({})",
        token.display(),
        if present {
            "present"
        } else {
            "missing, run login"
        }
    );
    println!("Sleep timer:   {} min", cfg.sleep_minutes);
    match cfg.volume_percent {
        Some(v) => println!("Volume:        {v}% with each timer"),
        None => println!("Volume:        not changed"),
    }
    let players: Vec<&str> = cfg.players.iter().map(String::as_str).collect();
    println!(
        "Players:       {}",
        if players.is_empty() {
            "all".to_string()
        } else {
            players.join(", ")
        }
    );
    match cfg.active_hours {
        Some(h) => println!(
            "Active hours:  {}-{}",
            h.start.format("%H:%M"),
            h.end.format("%H:%M")
        ),
        None => println!("Active hours:  always"),
    }
    println!("Dry run:       {}", if cfg.dry_run { "yes" } else { "no" });
    println!(
        "Broker:        {} ({})",
        cfg.endpoints.mqtt_url, cfg.endpoints.authorizer
    );
}

async fn shutdown() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut term = signal(SignalKind::terminate()).expect("SIGTERM handler");
        tokio::select! {
            _ = term.recv() => {}
            _ = tokio::signal::ctrl_c() => {}
        }
    }
    #[cfg(not(unix))]
    let _ = tokio::signal::ctrl_c().await;
}

async fn run_forever(cfg: Config) -> ExitCode {
    if cfg.dry_run {
        info!("DRY_RUN is on: timers will be logged, not set.");
    }
    if let Some(v) = cfg.volume_percent {
        info!("Setting volume to {v}% with each timer.");
    }
    if let Some(h) = cfg.active_hours {
        info!(
            "Only arming between {} and {}.",
            h.start.format("%H:%M"),
            h.end.format("%H:%M")
        );
    }
    let retry = cfg.retry;
    let mut rt = Runtime::new(cfg);
    let gate = rt.refresh_gate();
    let stop = shutdown();
    tokio::pin!(stop);
    loop {
        let err = tokio::select! {
            e = rt.run_once() => e,
            _ = &mut stop => return stopping(&gate).await,
        };
        if err.is_permanent() {
            error!("{err}");
        } else {
            warn!("Watcher stopped: {err}");
        }
        let wait = if err.token_rejected() {
            retry.max(REJECTED_RETRY)
        } else {
            retry
        };
        info!("Retrying in {}s...", wait.as_secs());
        tokio::select! {
            _ = tokio::time::sleep(wait) => {}
            _ = &mut stop => return stopping(&gate).await,
        }
    }
}

/// Exit only once no token refresh is in flight, so a rotated refresh
/// token is always saved before the process ends.
async fn stopping(gate: &tokio::sync::Mutex<()>) -> ExitCode {
    let _held = match gate.try_lock() {
        Ok(g) => g,
        Err(_) => {
            info!("Waiting for the token refresh in flight to be saved before stopping...");
            gate.lock().await
        }
    };
    info!("Stopping.");
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(line: &str) -> Result<Command, String> {
        let args: Vec<String> = line.split_whitespace().map(String::from).collect();
        parse_args(&args)
    }

    #[test]
    fn command_line() {
        assert_eq!(parse(""), Ok(Command::Run));
        assert_eq!(parse("run"), Ok(Command::Run));
        assert_eq!(parse("check"), Ok(Command::Check));
        assert_eq!(parse("login"), Ok(Command::Login { force: false }));
        assert_eq!(parse("login --force"), Ok(Command::Login { force: true }));
        assert_eq!(parse("login --help"), Ok(Command::Help));
        for bad in ["watch", "login --forse", "run now", "--force"] {
            assert!(parse(bad).is_err(), "{bad}");
        }
    }
}
