//! Yoto sleep-timer watcher (Rust port of the Python `yoto-sleeptimer`).
//! When a player starts playing with no sleep timer running, arm one.
//! A timer set by hand in the Yoto app is never touched.
#![forbid(unsafe_code)]

#[macro_use]
pub mod log;
pub mod config;
pub mod run;
pub mod state;
pub mod watcher;
pub mod yoto;
