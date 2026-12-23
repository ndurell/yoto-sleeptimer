//! The decision: should we set a sleep timer on this player right now?
//!
//! Pure: no clock, no network, no Yoto field names. It sees "is playing",
//! "a sleep timer is running" and timestamps, and says arm or don't.
use std::collections::HashMap;
use std::time::{Duration, Instant};

use chrono::NaiveTime;

use crate::state::PlayerState;

/// A daily window such as 19:30-07:00. May wrap past midnight; equal start
/// and end means all day.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ActiveHours {
    pub start: NaiveTime,
    pub end: NaiveTime,
}

impl ActiveHours {
    /// Parse "HH:MM-HH:MM". Empty means always (`Ok(None)`).
    pub fn parse(raw: &str) -> Result<Option<ActiveHours>, String> {
        let raw = raw.trim();
        if raw.is_empty() {
            return Ok(None);
        }
        let bad = || format!("ACTIVE_HOURS must look like 18:00-07:00, got {raw:?}");
        let (start, end) = raw.split_once('-').ok_or_else(bad)?;
        let parse = |s: &str| NaiveTime::parse_from_str(s.trim(), "%H:%M").map_err(|_| bad());
        Ok(Some(ActiveHours {
            start: parse(start)?,
            end: parse(end)?,
        }))
    }

    pub fn contains(&self, t: NaiveTime) -> bool {
        if self.start == self.end {
            return true;
        }
        if self.start < self.end {
            self.start <= t && t < self.end
        } else {
            t >= self.start || t < self.end
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Policy {
    /// Do not arm the same player twice within this long (one press of play
    /// produces a burst of packets).
    pub cooldown: Duration,
    pub active_hours: Option<ActiveHours>,
    /// A playing player that never reports its timer state is assumed to
    /// have none after this long, or a player that never sends the field
    /// would never be armed.
    pub unknown_timer_grace: Duration,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    Arm {
        /// The player never said whether a timer was running; the grace
        /// period ran out, so we assume none.
        assumed_no_timer: bool,
    },
    NotPlaying,
    /// A timer is already running, for example one set by hand in the app.
    /// Never touched.
    TimerAlreadyRunning,
    /// Playing, but the timer state has not been reported yet. Wait.
    TimerUnknown,
    /// The player never reports its timer state, and we already armed it
    /// since it started playing.
    AlreadyArmedUnreported,
    CoolingDown,
    OutsideActiveHours,
}

pub fn should_arm(
    state: &PlayerState,
    last_arm: Option<Instant>,
    now: Instant,
    local_time: NaiveTime,
    policy: &Policy,
) -> Decision {
    if !state.is_playing() {
        return Decision::NotPlaying;
    }
    let assumed_no_timer = match state.timer_active {
        Some(true) => return Decision::TimerAlreadyRunning,
        Some(false) => false,
        None => {
            let waited = state
                .playing_since
                .map(|since| now.saturating_duration_since(since))
                .unwrap_or_default();
            if waited < policy.unknown_timer_grace {
                return Decision::TimerUnknown;
            }
            // Only once per stretch of playing: this player never tells us
            // our timer is running, so arming again and again would push
            // the end back for as long as it plays.
            if last_arm >= state.playing_since {
                return Decision::AlreadyArmedUnreported;
            }
            true
        }
    };
    if let Some(last) = last_arm {
        if now.saturating_duration_since(last) < policy.cooldown {
            return Decision::CoolingDown;
        }
    }
    if let Some(hours) = policy.active_hours {
        if !hours.contains(local_time) {
            return Decision::OutsideActiveHours;
        }
    }
    Decision::Arm { assumed_no_timer }
}

/// When we last armed each player (monotonic clock).
#[derive(Debug, Default)]
pub struct ArmLog {
    last: HashMap<String, Instant>,
}

impl ArmLog {
    pub fn last(&self, device_id: &str) -> Option<Instant> {
        self.last.get(device_id).copied()
    }
    pub fn record(&mut self, device_id: &str, at: Instant) {
        self.last.insert(device_id.to_string(), at);
    }
    /// The arm failed: let the next packet try again straight away.
    pub fn forget(&mut self, device_id: &str) {
        self.last.remove(device_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{Patch, Playback};

    const COOLDOWN: Duration = Duration::from_secs(120);
    const GRACE: Duration = Duration::from_secs(20);

    fn policy() -> Policy {
        Policy {
            cooldown: COOLDOWN,
            active_hours: None,
            unknown_timer_grace: GRACE,
        }
    }
    fn t(h: u32, m: u32) -> NaiveTime {
        NaiveTime::from_hms_opt(h, m, 0).unwrap()
    }
    fn evening() -> NaiveTime {
        t(20, 0)
    }
    fn state(packets: &[Patch], at: Instant) -> PlayerState {
        let mut s = PlayerState::default();
        for p in packets {
            s.merge(*p, at);
        }
        s
    }
    fn playing() -> Patch {
        Patch {
            playback: Some(Playback::Playing),
            timer_active: None,
        }
    }
    fn paused() -> Patch {
        Patch {
            playback: Some(Playback::NotPlaying),
            timer_active: None,
        }
    }
    fn timer(on: bool) -> Patch {
        Patch {
            playback: None,
            timer_active: Some(on),
        }
    }

    #[test]
    fn arms_when_playing_with_no_timer() {
        let now = Instant::now();
        let s = state(&[playing(), timer(false)], now);
        assert_eq!(
            should_arm(&s, None, now, evening(), &policy()),
            Decision::Arm {
                assumed_no_timer: false
            }
        );
    }

    #[test]
    fn packet_with_only_playback_status_waits_for_timer_state() {
        let now = Instant::now();
        let s = state(&[playing()], now);
        assert_eq!(
            should_arm(&s, None, now, evening(), &policy()),
            Decision::TimerUnknown
        );
        // ... and the next packet, carrying only the timer flag, decides.
        let s = state(&[playing(), timer(false)], now);
        assert_eq!(
            should_arm(&s, None, now, evening(), &policy()),
            Decision::Arm {
                assumed_no_timer: false
            }
        );
    }

    #[test]
    fn packet_with_only_timer_flag_never_arms_on_its_own() {
        let now = Instant::now();
        let s = state(&[timer(false)], now);
        assert_eq!(
            should_arm(&s, None, now, evening(), &policy()),
            Decision::NotPlaying
        );
    }

    #[test]
    fn user_set_timer_is_left_alone() {
        let now = Instant::now();
        // Timer flag first, then a playback-only packet: the merged state
        // still knows a timer is running.
        let s = state(&[timer(true), playing()], now);
        assert_eq!(
            should_arm(&s, None, now, evening(), &policy()),
            Decision::TimerAlreadyRunning
        );
        // Even long after the grace period.
        let later = now + Duration::from_secs(3600);
        assert_eq!(
            should_arm(&s, None, later, evening(), &policy()),
            Decision::TimerAlreadyRunning
        );
    }

    #[test]
    fn not_playing_never_arms() {
        let now = Instant::now();
        let s = state(&[playing(), timer(false), paused()], now);
        assert_eq!(
            should_arm(&s, None, now, evening(), &policy()),
            Decision::NotPlaying
        );
        assert_eq!(
            should_arm(&PlayerState::default(), None, now, evening(), &policy()),
            Decision::NotPlaying
        );
    }

    #[test]
    fn unknown_timer_is_assumed_off_after_grace() {
        let start = Instant::now();
        let s = state(&[playing()], start);
        let p = policy();
        assert_eq!(
            should_arm(
                &s,
                None,
                start + GRACE - Duration::from_millis(1),
                evening(),
                &p
            ),
            Decision::TimerUnknown
        );
        assert_eq!(
            should_arm(&s, None, start + GRACE, evening(), &p),
            Decision::Arm {
                assumed_no_timer: true
            }
        );
    }

    #[test]
    fn unreported_timer_is_armed_once_per_stretch_of_playing() {
        let start = Instant::now();
        let mut s = state(&[playing()], start);
        let p = policy();
        let armed = start + GRACE;
        // Still playing long after the cooldown: our timer must run out.
        s.merge(playing(), armed + COOLDOWN);
        assert_eq!(
            should_arm(&s, Some(armed), armed + 2 * COOLDOWN, evening(), &p),
            Decision::AlreadyArmedUnreported
        );
        // Stopped and played again: a fresh timer.
        let again = armed + 3 * COOLDOWN;
        s.merge(paused(), again);
        s.merge(playing(), again);
        assert_eq!(
            should_arm(&s, Some(armed), again + GRACE, evening(), &p),
            Decision::Arm {
                assumed_no_timer: true
            }
        );
    }

    #[test]
    fn cooldown_swallows_a_burst_then_allows_again() {
        let now = Instant::now();
        let s = state(&[playing(), timer(false)], now);
        let p = policy();
        assert_eq!(
            should_arm(&s, Some(now), now + Duration::from_secs(1), evening(), &p),
            Decision::CoolingDown
        );
        assert_eq!(
            should_arm(
                &s,
                Some(now),
                now + COOLDOWN - Duration::from_millis(1),
                evening(),
                &p
            ),
            Decision::CoolingDown
        );
        assert_eq!(
            should_arm(&s, Some(now), now + COOLDOWN, evening(), &p),
            Decision::Arm {
                assumed_no_timer: false
            }
        );
    }

    #[test]
    fn zero_cooldown_allows_immediately() {
        let now = Instant::now();
        let s = state(&[playing(), timer(false)], now);
        let p = Policy {
            cooldown: Duration::ZERO,
            ..policy()
        };
        assert_eq!(
            should_arm(&s, Some(now), now, evening(), &p),
            Decision::Arm {
                assumed_no_timer: false
            }
        );
    }

    #[test]
    fn active_hours_gate() {
        let now = Instant::now();
        let s = state(&[playing(), timer(false)], now);
        let p = Policy {
            active_hours: ActiveHours::parse("19:30-07:00").unwrap(),
            ..policy()
        };
        assert_eq!(
            should_arm(&s, None, now, t(12, 0), &p),
            Decision::OutsideActiveHours
        );
        assert_eq!(
            should_arm(&s, None, now, t(19, 30), &p),
            Decision::Arm {
                assumed_no_timer: false
            }
        );
        assert_eq!(
            should_arm(&s, None, now, t(6, 59), &p),
            Decision::Arm {
                assumed_no_timer: false
            }
        );
        assert_eq!(
            should_arm(&s, None, now, t(7, 0), &p),
            Decision::OutsideActiveHours
        );
    }

    #[test]
    fn active_hours_parse_and_contains() {
        assert_eq!(ActiveHours::parse("").unwrap(), None);
        assert_eq!(ActiveHours::parse("  ").unwrap(), None);
        let day = ActiveHours::parse("09:00-17:00").unwrap().unwrap();
        assert!(day.contains(t(9, 0)) && day.contains(t(16, 59)));
        assert!(!day.contains(t(17, 0)) && !day.contains(t(8, 59)));
        let all = ActiveHours::parse("00:00-00:00").unwrap().unwrap();
        assert!(all.contains(t(3, 0)));
        let short = ActiveHours::parse("18:00-7:05").unwrap().unwrap();
        assert_eq!(short.end, t(7, 5));
        let spaced = ActiveHours::parse(" 18:00 - 07:00 ").unwrap().unwrap();
        assert_eq!(spaced.start, t(18, 0));
        for bad in ["18:00", "25:00-07:00", "evening", "18-07"] {
            assert!(ActiveHours::parse(bad).is_err(), "{bad} should be rejected");
        }
    }

    #[test]
    fn arm_log_records_and_forgets() {
        let mut log = ArmLog::default();
        let now = Instant::now();
        assert_eq!(log.last("a"), None);
        log.record("a", now);
        assert_eq!(log.last("a"), Some(now));
        assert_eq!(log.last("b"), None);
        log.forget("a");
        assert_eq!(log.last("a"), None);
    }
}
