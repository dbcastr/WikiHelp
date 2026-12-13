//! Tells a tap of the talk key from a hold.
//!
//! - Every press starts recording on **key-down**, so no speech is lost while the threshold
//!   runs. Nothing is shown yet: the press may still turn out to be a tap.
//! - A press released before `hold` is a **tap**: its recording is discarded and the overlay is
//!   toggled. A tap never shows "Listening…" and never produces a question.
//! - A press still held at `hold` shows "Listening…"; releasing it finishes the recording, which
//!   is transcribed and asked.
//! - A recording that reaches `MAX_RECORDING` (30 s from key-down) is discarded, never sent, and
//!   the rest of that press is ignored.
//!
//! One race remains: the threshold timer can fire while the key-up event is still on its way from
//! the keyboard hook. Every event carries the time the key moved (from the keyboard event itself,
//! not when the hook got to it), so a key-up stamped before the threshold is still a tap, and the
//! caller is told that "Listening…" went up and must be taken down again.
//!
//! The machine has no clock of its own: callers pass the time of each event, and `tick` when
//! `deadline` passes. Tests drive it with made-up `Instant`s.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Longest recording, counted from key-down. A recording that reaches it is discarded, never
/// sent (the key is stuck or was held by mistake), and the rest of the press is ignored. Whisper
/// reads 30 seconds at a time.
pub const MAX_RECORDING: Duration = Duration::from_secs(30);

/// Allowed range for the hold threshold. Below it a quick tap would count as a hold; above it
/// holds get awkwardly long (and at `MAX_RECORDING` every hold would be an empty recording).
pub const MIN_HOLD: Duration = Duration::from_millis(150);
pub const MAX_HOLD: Duration = Duration::from_millis(2_000);

/// The hold threshold for `hold_threshold_ms` from settings, clamped to `MIN_HOLD..=MAX_HOLD`.
/// The flag is `true` when the setting was out of range.
pub fn hold_threshold(hold_threshold_ms: u32) -> (Duration, bool) {
    let wanted = Duration::from_millis(u64::from(hold_threshold_ms));
    let hold = wanted.clamp(MIN_HOLD, MAX_HOLD);
    (hold, hold != wanted)
}

/// The hold threshold, shared between the settings screen (which changes it) and the hotkey
/// thread (which reads it at each new press). Clones share the value.
#[derive(Debug, Clone)]
pub struct HoldSetting(Arc<AtomicU64>);

impl HoldSetting {
    pub fn new(hold: Duration) -> Self {
        Self(Arc::new(AtomicU64::new(millis(hold))))
    }

    pub fn get(&self) -> Duration {
        Duration::from_millis(self.0.load(Ordering::Relaxed))
    }

    /// Takes effect from the next press.
    pub fn set(&self, hold: Duration) {
        self.0.store(millis(hold), Ordering::Relaxed);
    }
}

fn millis(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// The key went down: start recording now. Show nothing yet.
    StartRecording,
    /// Held past the threshold: show "Listening…".
    ShowListening,
    /// Released after the threshold: stop, transcribe, ask.
    FinishRecording,
    /// Still held when the recording reached `MAX_RECORDING`: discard it (never stop or ask)
    /// and say so. The rest of the press is ignored.
    RecordingTooLong,
    /// Released before the threshold: discard the recording (never stop or ask) and toggle the
    /// overlay. `listening_shown` is set when the threshold timer won the race with the key-up,
    /// so "Listening…" went up and must be taken down before toggling.
    Tap { listening_shown: bool },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Idle,
    /// Key down and recording; threshold not reached yet, nothing shown.
    Pressed {
        down: Instant,
    },
    /// Held past the threshold: recording with "Listening…" shown.
    Held {
        down: Instant,
    },
    /// Waiting for the key to come up; the rest of this press is ignored (the recording hit
    /// `MAX_RECORDING`, or the press was lost to an internal error).
    WaitingForRelease,
}

#[derive(Debug)]
pub struct HoldTap {
    hold: Duration,
    /// The longest recording asked for; `max_recording` is this, but never under `hold`.
    max_recording_wanted: Duration,
    max_recording: Duration,
    state: State,
}

impl HoldTap {
    pub fn new(hold: Duration) -> Self {
        Self::with_max_recording(hold, MAX_RECORDING)
    }

    pub fn with_max_recording(hold: Duration, max_recording: Duration) -> Self {
        Self {
            hold,
            max_recording_wanted: max_recording,
            max_recording: max_recording.max(hold),
            state: State::Idle,
        }
    }

    /// Changes the hold threshold (the settings screen). Only between presses: a press in
    /// progress keeps the threshold it started with, so it can't turn from a tap into a hold
    /// halfway through.
    pub fn set_hold(&mut self, hold: Duration) {
        if self.state == State::Idle {
            self.hold = hold;
            self.max_recording = self.max_recording_wanted.max(hold);
        }
    }

    /// Key went down at `at`. A new press starts recording; auto-repeat key-downs while held are
    /// ignored.
    pub fn key_down(&mut self, at: Instant) -> Option<Action> {
        if self.state != State::Idle {
            return None;
        }
        self.state = State::Pressed { down: at };
        Some(Action::StartRecording)
    }

    /// Key came up at `at`.
    pub fn key_up(&mut self, at: Instant) -> Option<Action> {
        let action = match self.state {
            // A key-up with no key-down seen, or the end of an ignored press: nothing to do.
            State::Idle | State::WaitingForRelease => None,
            State::Pressed { .. } => Some(Action::Tap {
                listening_shown: false,
            }),
            State::Held { down } => Some(if at.saturating_duration_since(down) < self.hold {
                Action::Tap {
                    listening_shown: true,
                }
            } else {
                Action::FinishRecording
            }),
        };
        self.state = State::Idle;
        action
    }

    /// When `tick` must next be called, if a press is in progress.
    pub fn deadline(&self) -> Option<Instant> {
        match self.state {
            State::Pressed { down } => Some(down + self.hold),
            State::Held { down } => Some(down + self.max_recording),
            State::Idle | State::WaitingForRelease => None,
        }
    }

    /// Advances time to `now`. Shows "Listening…" once the threshold has passed with the key
    /// still down, and discards a recording that has run for `max_recording`.
    pub fn tick(&mut self, now: Instant) -> Option<Action> {
        match self.state {
            State::Pressed { down } if now >= down + self.hold => {
                self.state = State::Held { down };
                Some(Action::ShowListening)
            }
            State::Held { down } if now >= down + self.max_recording => {
                self.state = State::WaitingForRelease;
                Some(Action::RecordingTooLong)
            }
            _ => None,
        }
    }

    /// Forgets the press in progress, for when its key-up may never arrive (the input desktop
    /// changed for the lock screen, a UAC prompt or Ctrl+Alt+Del, or the hook was replaced).
    /// Returns `true` if a recording was running: the caller must discard it.
    pub fn reset(&mut self) -> bool {
        let was_recording = matches!(self.state, State::Pressed { .. } | State::Held { .. });
        self.state = State::Idle;
        was_recording
    }

    /// Ignores the rest of a press that is already down (its start was lost): its repeats and
    /// key-up do nothing, and the next press works normally.
    pub fn ignore_press(&mut self) {
        self.state = State::WaitingForRelease;
    }

    #[cfg(test)]
    pub fn is_recording(&self) -> bool {
        matches!(self.state, State::Pressed { .. } | State::Held { .. })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOLD: Duration = Duration::from_millis(300);

    fn ms(t0: Instant, n: u64) -> Instant {
        t0 + Duration::from_millis(n)
    }

    /// Drives the machine the way the controller does: before handling an event, any deadline
    /// that has passed is ticked.
    fn run(m: &mut HoldTap, t0: Instant, events: &[(u64, bool)]) -> Vec<Action> {
        let mut out = Vec::new();
        for &(at, down) in events {
            let at = ms(t0, at);
            while let Some(d) = m.deadline().filter(|d| *d <= at) {
                out.extend(m.tick(d));
            }
            if down {
                out.extend(m.key_down(at));
            } else {
                out.extend(m.key_up(at));
            }
        }
        out
    }

    const START: Action = Action::StartRecording;
    const LISTEN: Action = Action::ShowListening;
    const FINISH: Action = Action::FinishRecording;
    const TOO_LONG: Action = Action::RecordingTooLong;
    const TAP: Action = Action::Tap {
        listening_shown: false,
    };

    #[test]
    fn short_press_starts_recording_then_discards_it_as_a_tap() {
        let t0 = Instant::now();
        for len in [0, 1, 50, 150, 299] {
            let mut m = HoldTap::new(HOLD);
            let out = run(&mut m, t0, &[(0, true), (len, false)]);
            assert_eq!(out, vec![START, TAP], "press of {len} ms");
            assert!(!m.is_recording());
            assert_eq!(m.deadline(), None);
        }
    }

    #[test]
    fn taps_never_show_listening_or_produce_a_question() {
        // Every tap length below the threshold, with and without auto-repeats (Windows repeats a
        // held key after ~250 ms, then every ~33 ms), and with repeats arriving late.
        let t0 = Instant::now();
        for len in 0..300 {
            for repeats in [false, true] {
                let mut events = vec![(0, true)];
                if repeats {
                    events.extend((250..len).step_by(33).map(|t| (t, true)));
                }
                events.push((len, false));
                let mut m = HoldTap::new(HOLD);
                let out = run(&mut m, t0, &events);
                assert_eq!(out, vec![START, TAP], "press of {len} ms");
            }
        }
    }

    #[test]
    fn recording_starts_on_key_down_before_the_threshold() {
        let t0 = Instant::now();
        let mut m = HoldTap::new(HOLD);
        assert_eq!(m.key_down(t0), Some(START));
        assert!(m.is_recording());
        assert_eq!(m.deadline(), Some(ms(t0, 300)));
        assert_eq!(
            m.tick(ms(t0, 299)),
            None,
            "nothing shown before the threshold"
        );
        assert_eq!(m.key_up(ms(t0, 299)), Some(TAP));
    }

    #[test]
    fn hold_shows_listening_at_threshold_and_release_finishes() {
        let t0 = Instant::now();
        let mut m = HoldTap::new(HOLD);
        assert_eq!(m.key_down(t0), Some(START));
        assert_eq!(m.tick(ms(t0, 300)), Some(LISTEN));
        assert!(m.is_recording());
        // Further ticks before the cap change nothing.
        assert_eq!(m.tick(ms(t0, 2_000)), None);
        assert_eq!(m.key_up(ms(t0, 2_500)), Some(FINISH));
        assert!(!m.is_recording());
    }

    #[test]
    fn auto_repeat_key_downs_are_ignored() {
        let t0 = Instant::now();
        let mut m = HoldTap::new(HOLD);
        let mut events = vec![(0, true)];
        events.extend((250..1_500).step_by(33).map(|t| (t, true)));
        events.push((1_500, false));
        let out = run(&mut m, t0, &events);
        assert_eq!(out, vec![START, LISTEN, FINISH]);

        // A repeat within the threshold must not restart the timer or the recording.
        let mut m = HoldTap::new(HOLD);
        let out = run(
            &mut m,
            t0,
            &[(0, true), (200, true), (250, true), (280, false)],
        );
        assert_eq!(out, vec![START, TAP]);
    }

    #[test]
    fn key_up_racing_the_timer_is_still_a_tap() {
        // The timer fired at 301 ms, but the key-up the hook stamped at 290 ms was still queued.
        let t0 = Instant::now();
        let mut m = HoldTap::new(HOLD);
        assert_eq!(m.key_down(t0), Some(START));
        assert_eq!(m.tick(ms(t0, 301)), Some(LISTEN));
        assert_eq!(
            m.key_up(ms(t0, 290)),
            Some(Action::Tap {
                listening_shown: true
            })
        );
        assert!(!m.is_recording());
    }

    #[test]
    fn release_exactly_at_threshold_is_a_hold() {
        let t0 = Instant::now();
        let mut m = HoldTap::new(HOLD);
        let out = run(&mut m, t0, &[(0, true), (300, false)]);
        assert_eq!(out, vec![START, LISTEN, FINISH]);
    }

    #[test]
    fn stray_key_up_is_ignored() {
        let t0 = Instant::now();
        let mut m = HoldTap::new(HOLD);
        assert_eq!(m.key_up(t0), None);
        assert_eq!(m.tick(ms(t0, 10_000)), None);
    }

    #[test]
    fn recording_is_capped_from_key_down_and_rest_of_press_ignored() {
        let t0 = Instant::now();
        let mut m = HoldTap::with_max_recording(HOLD, Duration::from_secs(5));
        let mut events = vec![(0, true)];
        // Keep auto-repeating well past the cap: must not start a second recording.
        events.extend((500..8_000).step_by(33).map(|t| (t, true)));
        events.push((8_000, false));
        let out = run(&mut m, t0, &events);
        assert_eq!(
            out,
            vec![START, LISTEN, TOO_LONG],
            "discarded, never finished"
        );
        assert_eq!(m.deadline(), None);

        // The cap counts from key-down, when the recording started.
        let mut m = HoldTap::with_max_recording(HOLD, Duration::from_secs(5));
        m.key_down(t0);
        m.tick(ms(t0, 300));
        assert_eq!(m.deadline(), Some(ms(t0, 5_000)));

        // The next press works normally.
        let out = run(&mut m, t0, &[(9_000, false), (9_100, true), (9_200, false)]);
        assert_eq!(out, vec![TOO_LONG, START, TAP]);

        // At the real cap: a 29.9 s recording is still sent, one that reaches 30 s is not.
        let mut m = HoldTap::new(HOLD);
        let out = run(&mut m, t0, &[(0, true), (29_900, false)]);
        assert_eq!(out, vec![START, LISTEN, FINISH]);
        let mut m = HoldTap::new(HOLD);
        let out = run(&mut m, t0, &[(0, true), (30_000, false)]);
        assert_eq!(out, vec![START, LISTEN, TOO_LONG]);
    }

    #[test]
    fn hold_threshold_is_clamped() {
        assert_eq!(hold_threshold(300), (Duration::from_millis(300), false));
        assert_eq!(hold_threshold(150), (MIN_HOLD, false));
        assert_eq!(hold_threshold(2_000), (MAX_HOLD, false));
        assert_eq!(hold_threshold(0), (MIN_HOLD, true));
        assert_eq!(hold_threshold(149), (MIN_HOLD, true));
        assert_eq!(hold_threshold(30_000), (MAX_HOLD, true));
        assert_eq!(hold_threshold(u32::MAX), (MAX_HOLD, true));
    }

    #[test]
    fn reset_drops_the_press_in_progress() {
        let t0 = Instant::now();

        // Key-up lost while held (e.g. Win+L): reset reports the recording to discard, and there
        // is no 30 s recording, no stuck state, and the next press works.
        let mut m = HoldTap::new(HOLD);
        m.key_down(t0);
        assert_eq!(m.tick(ms(t0, 300)), Some(LISTEN));
        assert!(m.reset());
        assert_eq!(m.deadline(), None);
        assert_eq!(m.tick(ms(t0, 40_000)), None);
        let out = run(&mut m, t0, &[(41_000, true), (41_100, false)]);
        assert_eq!(out, vec![START, TAP]);

        // Before the threshold the microphone is already open: that recording is discarded too,
        // and "Listening…" never shows.
        let mut m = HoldTap::new(HOLD);
        m.key_down(t0);
        assert!(m.reset());
        assert_eq!(m.tick(ms(t0, 1_000)), None);

        // After the 30 s cap the recording was already discarded: nothing more to discard, and
        // the next press is no longer eaten.
        let mut m = HoldTap::with_max_recording(HOLD, Duration::from_secs(5));
        let out = run(&mut m, t0, &[(0, true), (6_000, true)]);
        assert_eq!(out, vec![START, LISTEN, TOO_LONG]);
        assert!(!m.reset());
        let out = run(&mut m, t0, &[(7_000, true), (7_100, false)]);
        assert_eq!(out, vec![START, TAP]);

        // Idle: nothing to discard.
        assert!(!HoldTap::new(HOLD).reset());
    }

    #[test]
    fn an_ignored_press_does_nothing_until_its_key_up() {
        let t0 = Instant::now();
        let mut m = HoldTap::new(HOLD);
        m.ignore_press();
        let out = run(&mut m, t0, &[(0, true), (400, true), (2_000, false)]);
        assert!(out.is_empty(), "{out:?}");
        let out = run(&mut m, t0, &[(3_000, true), (3_100, false)]);
        assert_eq!(out, vec![START, TAP]);
    }

    #[test]
    fn taps_and_holds_alternate_cleanly() {
        let t0 = Instant::now();
        let mut m = HoldTap::new(HOLD);
        let out = run(
            &mut m,
            t0,
            &[
                (0, true),
                (100, false),
                (500, true),
                (1_500, false),
                (2_000, true),
                (2_050, false),
                (3_000, true),
                (3_299, false),
            ],
        );
        assert_eq!(
            out,
            vec![START, TAP, START, LISTEN, FINISH, START, TAP, START, TAP]
        );
    }

    #[test]
    fn a_new_threshold_applies_from_the_next_press() {
        let t0 = Instant::now();
        let mut m = HoldTap::new(HOLD);
        // Changed mid-press: this press keeps 300 ms, so 400 ms is a hold.
        let mut out = run(&mut m, t0, &[(0, true)]);
        m.set_hold(Duration::from_millis(600));
        out.extend(run(&mut m, t0, &[(400, false)]));
        assert_eq!(out, vec![START, LISTEN, FINISH]);
        // The next press uses 600 ms: 400 ms is now a tap, 700 ms a hold.
        m.set_hold(Duration::from_millis(600));
        let out = run(&mut m, t0, &[(1_000, true), (1_400, false)]);
        assert_eq!(out, vec![START, TAP]);
        let out = run(&mut m, t0, &[(2_000, true), (2_700, false)]);
        assert_eq!(out, vec![START, LISTEN, FINISH]);

        // A threshold above the recording cap raises the cap with it.
        let mut m = HoldTap::with_max_recording(HOLD, Duration::from_millis(500));
        m.set_hold(Duration::from_millis(800));
        m.key_down(t0);
        assert_eq!(m.deadline(), Some(t0 + Duration::from_millis(800)));
    }

    #[test]
    fn the_shared_setting_is_seen_by_every_clone() {
        let setting = HoldSetting::new(HOLD);
        let reader = setting.clone();
        setting.set(Duration::from_millis(450));
        assert_eq!(reader.get(), Duration::from_millis(450));
    }
}
