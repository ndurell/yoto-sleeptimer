//! The program itself, as a user runs it. `check` and usage errors never
//! touch the network.
use std::path::Path;
use std::process::{Command, Output};

fn yoto(dir: &Path, args: &[&str], env: &[(&str, &str)]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_yoto-sleeptimer"))
        .args(args)
        .current_dir(dir)
        .env_clear()
        .envs(env.iter().copied())
        .output()
        .unwrap()
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

#[test]
fn check_reads_dotenv_and_real_variables_win() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join(".env"),
        "YOTO_CLIENT_ID=check-dummy\nSLEEP_MINUTES=45  # short\nPLAYERS='Bedroom, Playroom'\n\
         ACTIVE_HOURS=18:00-07:00\nVOLUME_PERCENT=25\nDRY_RUN=1\n",
    )
    .unwrap();
    std::fs::create_dir(dir.path().join("data")).unwrap();

    let out = yoto(dir.path(), &["check"], &[("SLEEP_MINUTES", "60")]);
    assert_eq!(out.status.code(), Some(0));
    let text = stdout(&out);
    for want in [
        "./data/.refresh_token (missing, run login)",
        "Sleep timer:   60 min",
        "Volume:        25% with each timer",
        "Players:       bedroom, playroom",
        "Active hours:  18:00-07:00",
        "Dry run:       yes",
    ] {
        assert!(text.contains(want), "missing {want:?} in:\n{text}");
    }
    assert!(!text.contains("check-dummy"));

    std::fs::write(dir.path().join("data/.refresh_token"), "fake").unwrap();
    let text = stdout(&yoto(dir.path(), &["check"], &[]));
    assert!(text.contains("(present)"), "{text}");
    assert!(text.contains("45 min"), "{text}");
}

#[test]
fn bad_settings_and_bad_commands_exit_2() {
    let dir = tempfile::tempdir().unwrap();
    let out = yoto(dir.path(), &["check"], &[]);
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("YOTO_CLIENT_ID is not set"));
    let out = yoto(dir.path(), &["watch"], &[("YOTO_CLIENT_ID", "x")]);
    assert_eq!(out.status.code(), Some(2));
    // Help works before anything is configured.
    let out = yoto(dir.path(), &["--help"], &[]);
    assert_eq!(out.status.code(), Some(0));
    assert!(stdout(&out).contains("login"));
}
