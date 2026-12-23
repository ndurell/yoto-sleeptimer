//! `yoto-sleeptimer [run|check]`. `run` (the default) watches the players
//! forever; `check` validates settings and the token handoff, then exits.
//! There is no `login`: sign in with the Python watcher (see the README).
use std::process::ExitCode;
use std::time::Duration;

use yoto_sleeptimer::config::Config;
use yoto_sleeptimer::run::{token_guard, RunError, Runtime};
use yoto_sleeptimer::{error, info, log, warn};

/// After Yoto rejects the token, ask again this rarely (a handed-over
/// token is also picked up by restarting the container).
const REJECTED_RETRY: Duration = Duration::from_secs(300);

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    // Same provider for every TLS user in the process (see yoto/mqtt.rs).
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let command = std::env::args().nth(1).unwrap_or_else(|| "run".into());
    let cfg = match Config::from_env() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("Config error: {e}");
            return ExitCode::from(2);
        }
    };
    log::set_level(cfg.log_level);
    match command.as_str() {
        "run" => run_forever(cfg).await,
        "check" => check(&cfg),
        "-h" | "--help" | "help" => {
            println!("usage: yoto-sleeptimer [run|check]\n  run    watch the players (default)\n  check  validate settings and exit");
            ExitCode::SUCCESS
        }
        other => {
            eprintln!("unknown command {other:?}. Use run or check. (Sign in with the Python watcher's login.)");
            ExitCode::from(2)
        }
    }
}

fn check(cfg: &Config) -> ExitCode {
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
            "missing, hand it over (see the README)"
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
    match (&cfg.other_token_file, token_guard(cfg)) {
        (None, _) => println!("Other watcher: not checked (YOTO_OTHER_TOKEN_FILE unset)"),
        (Some(p), Ok(())) => println!(
            "Other watcher: {} is empty or absent; this watcher may use the token",
            p.display()
        ),
        (Some(_), Err(RunError::OtherWatcherOwnsToken(p))) => {
            println!("Other watcher: {} holds a token. This watcher will NOT refresh until the handoff is finished.", p.display());
            return ExitCode::from(3);
        }
        (Some(_), Err(e)) => {
            // Could not check (fail closed): distinct from "Python holds it",
            // so the handoff script does not mistake it for the normal case.
            println!("Other watcher: {e}");
            return ExitCode::from(4);
        }
    }
    ExitCode::SUCCESS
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
    if cfg.other_token_file.is_none() {
        warn!("YOTO_OTHER_TOKEN_FILE is unset: not checking whether the Python watcher holds the token.");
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
