//! Per-player playback state, built by merging partial patches.
//!
//! Yoto sends live updates as partial patches: one packet may carry only the
//! playback status, the next only the sleep-timer flag. Deciding from a
//! single packet would either miss a start (no timer field yet) or arm over
//! a timer set by hand (no playback field in the packet that said so). So
//! every patch is merged into one state per player and decisions read the
//! merged state. This module knows nothing about Yoto's field names; the
//! `yoto` module turns wire payloads into [`Patch`]es.
use std::collections::HashMap;
use std::time::Instant;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Playback {
    Playing,
    /// Paused, stopped, or anything else that is not playing.
    NotPlaying,
}

/// What one packet said. `None` means "this packet did not mention it",
/// never "it is off".
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Patch {
    pub playback: Option<Playback>,
    pub timer_active: Option<bool>,
}

impl Patch {
    pub fn is_empty(&self) -> bool {
        self.playback.is_none() && self.timer_active.is_none()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PlayerState {
    pub playback: Option<Playback>,
    /// `None` until the player has reported its sleep timer at least once.
    pub timer_active: Option<bool>,
    /// When the player last went from not playing (or unknown) to playing.
    pub playing_since: Option<Instant>,
}

impl PlayerState {
    pub fn merge(&mut self, patch: Patch, now: Instant) {
        if let Some(playback) = patch.playback {
            match playback {
                Playback::Playing if self.playback != Some(Playback::Playing) => {
                    self.playing_since = Some(now);
                }
                Playback::Playing => {}
                Playback::NotPlaying => self.playing_since = None,
            }
            self.playback = Some(playback);
        }
        if let Some(active) = patch.timer_active {
            self.timer_active = Some(active);
        }
    }

    pub fn is_playing(&self) -> bool {
        self.playback == Some(Playback::Playing)
    }
}

/// Merged state for every watched player, keyed by device id.
#[derive(Debug, Default)]
pub struct Players {
    states: HashMap<String, PlayerState>,
}

impl Players {
    pub fn merge(&mut self, device_id: &str, patch: Patch, now: Instant) -> &PlayerState {
        let state = self.states.entry(device_id.to_string()).or_default();
        state.merge(patch, now);
        state
    }

    pub fn get(&self, device_id: &str) -> Option<&PlayerState> {
        self.states.get(device_id)
    }

    /// Forget what we knew (player went offline, or a new connection is
    /// about to replay a full report).
    pub fn reset(&mut self, device_id: &str) {
        self.states.remove(device_id);
    }

    pub fn clear(&mut self) {
        self.states.clear();
    }

    pub fn iter(&self) -> impl Iterator<Item = (&String, &PlayerState)> {
        self.states.iter()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn playback(p: Playback) -> Patch {
        Patch {
            playback: Some(p),
            timer_active: None,
        }
    }
    fn timer(active: bool) -> Patch {
        Patch {
            playback: None,
            timer_active: Some(active),
        }
    }

    #[test]
    fn playback_only_packet_keeps_timer_unknown() {
        let mut s = PlayerState::default();
        let t0 = Instant::now();
        s.merge(playback(Playback::Playing), t0);
        assert!(s.is_playing());
        assert_eq!(s.timer_active, None);
        assert_eq!(s.playing_since, Some(t0));
    }

    #[test]
    fn timer_only_packet_keeps_playback() {
        let mut s = PlayerState::default();
        let t0 = Instant::now();
        s.merge(playback(Playback::Playing), t0);
        s.merge(timer(true), t0 + Duration::from_secs(1));
        assert!(s.is_playing());
        assert_eq!(s.timer_active, Some(true));
        // A later playback-only packet must not erase the timer flag.
        s.merge(playback(Playback::Playing), t0 + Duration::from_secs(2));
        assert_eq!(s.timer_active, Some(true));
        assert_eq!(s.playing_since, Some(t0), "still the same play episode");
    }

    #[test]
    fn timer_before_playback_is_remembered() {
        let mut s = PlayerState::default();
        let t0 = Instant::now();
        s.merge(timer(false), t0);
        assert!(!s.is_playing());
        s.merge(playback(Playback::Playing), t0);
        assert_eq!(s.timer_active, Some(false));
        assert!(s.is_playing());
    }

    #[test]
    fn stopping_clears_playing_since_and_restart_sets_it_again() {
        let mut s = PlayerState::default();
        let t0 = Instant::now();
        s.merge(playback(Playback::Playing), t0);
        s.merge(playback(Playback::NotPlaying), t0 + Duration::from_secs(5));
        assert_eq!(s.playing_since, None);
        let t1 = t0 + Duration::from_secs(9);
        s.merge(playback(Playback::Playing), t1);
        assert_eq!(s.playing_since, Some(t1));
    }

    #[test]
    fn empty_patch_changes_nothing() {
        let mut s = PlayerState::default();
        let t0 = Instant::now();
        s.merge(
            Patch {
                playback: Some(Playback::Playing),
                timer_active: Some(false),
            },
            t0,
        );
        let before = s.clone();
        s.merge(Patch::default(), t0 + Duration::from_secs(1));
        assert_eq!(s, before);
        assert!(Patch::default().is_empty());
    }

    #[test]
    fn players_are_independent_and_reset() {
        let mut p = Players::default();
        let t0 = Instant::now();
        p.merge("a", playback(Playback::Playing), t0);
        p.merge("b", timer(true), t0);
        assert!(p.get("a").unwrap().is_playing());
        assert_eq!(p.get("a").unwrap().timer_active, None);
        assert_eq!(p.get("b").unwrap().timer_active, Some(true));
        p.reset("a");
        assert!(p.get("a").is_none());
        assert!(p.get("b").is_some());
        p.clear();
        assert_eq!(p.iter().count(), 0);
    }
}
