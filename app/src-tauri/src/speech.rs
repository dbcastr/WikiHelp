//! When spoken replies start and stop.
//!
//! A reply may start only for an answer that is on screen, with the talk key up and no press
//! since the answer went up: while the key is down the microphone is open, and a press is
//! either a tap that dismisses the answer or the next question. Every press, and a tap that
//! hides the answer, stops the reply.
//!
//! The speaker only learns of a reply on the first poll of its `speak` future, so a `stop` that
//! comes before that poll is lost. [`SpeechGate`] closes that gap. Presses and stops take its
//! lock; a reply is checked under the lock, then polled once outside it (that first poll may
//! start `piper.exe`, which must not hold up a key-down and so the microphone), then checked
//! again under the lock and stopped if a press or a dismissal came in between. Either a press
//! comes before the first check and the reply never starts, or the reply is stopped: by the
//! press itself once it is registered, or by the second check.

use std::sync::{Arc, Mutex, MutexGuard};
use std::task::Poll;

use wikihelp_core::{Result, Speaker};

#[derive(Default)]
struct Presses {
    /// Key-downs so far.
    count: u64,
    /// The key is down (and the microphone may be open).
    down: bool,
}

impl Presses {
    /// A reply for an answer put up after `seen` presses may (still) play.
    fn allow(&self, seen: u64, still_shown: impl Fn() -> bool) -> bool {
        !self.down && self.count == seen && still_shown()
    }
}

/// The speaker, and the talk-key presses that stop it. See the module docs.
pub struct SpeechGate {
    speaker: Arc<dyn Speaker>,
    presses: Mutex<Presses>,
}

impl SpeechGate {
    pub fn new(speaker: Arc<dyn Speaker>) -> Self {
        Self {
            speaker,
            presses: Mutex::new(Presses::default()),
        }
    }

    fn presses(&self) -> MutexGuard<'_, Presses> {
        self.presses.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The key went down: stops any reply and keeps new ones from starting until it is up.
    pub fn press_begins(&self) {
        let mut presses = self.presses();
        presses.count += 1;
        presses.down = true;
        self.speaker.stop();
    }

    /// The key is up again, or the press no longer records (the 30 s cap, a lost press).
    pub fn press_ends(&self) {
        self.presses().down = false;
    }

    /// Stops any reply (the answer was dismissed or replaced).
    pub fn stop(&self) {
        let _presses = self.presses();
        self.speaker.stop();
    }

    /// Key-downs so far. Read it before putting an answer up, and pass it to `speak`.
    pub fn presses_so_far(&self) -> u64 {
        self.presses().count
    }

    /// Speaks `text` if the key is up, no press has come since `seen`, and `still_shown()` (it
    /// must not take this gate). Returns `None` if the reply did not start, else how it ended
    /// (`Error::Cancelled` when a press or a dismissal stopped it).
    pub async fn speak(
        &self,
        text: &str,
        voice: &str,
        seen: u64,
        still_shown: impl Fn() -> bool,
    ) -> Option<Result<()>> {
        if !self.presses().allow(seen, &still_shown) {
            return None;
        }
        let mut reply = self.speaker.speak(text, voice);
        // The first poll registers the reply for `stop`. Outside the lock: it may start a
        // process, and a key-down must not wait for that.
        let first = std::future::poll_fn(|cx| Poll::Ready(reply.as_mut().poll(cx))).await;
        if let Poll::Ready(result) = first {
            return Some(result);
        }
        {
            // A press or a dismissal between the check and the first poll stopped nothing.
            let presses = self.presses();
            if !presses.allow(seen, &still_shown) {
                self.speaker.stop();
            }
        }
        Some(reply.await)
    }
}

#[cfg(test)]
pub mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use async_trait::async_trait;
    use tokio::sync::oneshot;
    use wikihelp_core::Error;

    use super::*;

    /// A speaker that records what it was asked to do, in order. Like the real one, a reply is
    /// registered on the first poll of `speak`, and `stop` only ends a registered reply.
    #[derive(Default)]
    pub struct FakeSpeaker {
        calls: Mutex<Vec<String>>,
        /// Replies play until stopped, instead of ending at once.
        endless: bool,
        playing: Mutex<Option<oneshot::Sender<()>>>,
    }

    impl FakeSpeaker {
        pub fn endless() -> Self {
            Self {
                endless: true,
                ..Self::default()
            }
        }

        pub fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }

        fn log(&self, call: String) {
            self.calls.lock().unwrap().push(call);
        }
    }

    #[async_trait]
    impl Speaker for FakeSpeaker {
        async fn speak(&self, text: &str, voice: &str) -> Result<()> {
            self.log(format!("speak {voice}: {text}"));
            let (tx, rx) = oneshot::channel();
            *self.playing.lock().unwrap() = Some(tx);
            if !self.endless {
                self.playing.lock().unwrap().take();
                return Ok(());
            }
            let _ = rx.await;
            Err(Error::Cancelled)
        }

        fn stop(&self) {
            let playing = self.playing.lock().unwrap().take();
            self.log(if playing.is_some() {
                "stop (ended a reply)".into()
            } else {
                "stop".into()
            });
        }
    }

    #[tokio::test]
    async fn a_reply_starts_only_with_the_key_up_and_no_press_since() {
        let speaker = Arc::new(FakeSpeaker::default());
        let gate = SpeechGate::new(speaker.clone());
        let seen = gate.presses_so_far();
        assert!(matches!(
            gate.speak("hi", "alloy", seen, || true).await,
            Some(Ok(()))
        ));
        assert_eq!(speaker.calls(), vec!["speak alloy: hi"]);

        // Not on screen any more.
        assert!(gate.speak("hi", "alloy", seen, || false).await.is_none());
        // A press since the answer went up (it's down still, then it's up again).
        gate.press_begins();
        assert!(gate.speak("hi", "alloy", seen, || true).await.is_none());
        gate.press_ends();
        assert!(gate.speak("hi", "alloy", seen, || true).await.is_none());
        // A press in progress when the answer went up.
        gate.press_begins();
        let seen = gate.presses_so_far();
        assert!(gate.speak("hi", "alloy", seen, || true).await.is_none());
        assert_eq!(speaker.calls(), vec!["speak alloy: hi", "stop", "stop"]);
    }

    #[tokio::test]
    async fn a_press_or_a_dismissal_ends_a_reply_that_started() {
        let speaker = Arc::new(FakeSpeaker::endless());
        let gate = Arc::new(SpeechGate::new(speaker.clone()));
        for press in [true, false] {
            let seen = gate.presses_so_far();
            let reply = tokio::spawn({
                let gate = Arc::clone(&gate);
                async move { gate.speak("hi", "alloy", seen, || true).await }
            });
            while !speaker
                .calls()
                .last()
                .is_some_and(|c| c.starts_with("speak"))
            {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            if press {
                gate.press_begins();
                gate.press_ends();
            } else {
                gate.stop();
            }
            let ended = tokio::time::timeout(Duration::from_secs(5), reply).await;
            assert!(matches!(
                ended.expect("the reply ended").unwrap(),
                Some(Err(Error::Cancelled))
            ));
            assert_eq!(speaker.calls().last().unwrap(), "stop (ended a reply)");
        }
    }

    #[tokio::test]
    async fn a_dismissal_before_the_reply_registers_still_stops_it() {
        // The answer is on screen at the first check and hidden by the second, as when a tap
        // lands between them: its stop found nothing registered, so the gate stops the reply.
        let speaker = Arc::new(FakeSpeaker::endless());
        let gate = SpeechGate::new(speaker.clone());
        let checks = std::sync::atomic::AtomicUsize::new(0);
        let shown = || checks.fetch_add(1, Ordering::SeqCst) == 0;
        let ended = tokio::time::timeout(
            Duration::from_secs(5),
            gate.speak("hi", "alloy", gate.presses_so_far(), shown),
        )
        .await
        .expect("the reply was stopped");
        assert!(matches!(ended, Some(Err(Error::Cancelled))));
        assert_eq!(
            speaker.calls(),
            vec!["speak alloy: hi", "stop (ended a reply)"]
        );
    }

    /// Whatever the timing, a press never leaves a reply playing: it either comes first (the
    /// reply never starts) or stops the reply. Without the gate, a stop landing before the
    /// reply's first poll is lost and the reply plays on.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_press_at_the_start_of_a_reply_is_never_lost() {
        let mut started = 0;
        for i in 0..300u64 {
            let speaker = Arc::new(FakeSpeaker::endless());
            let gate = Arc::new(SpeechGate::new(speaker.clone()));
            let seen = gate.presses_so_far();
            let go = Arc::new(AtomicBool::new(false));
            let reply = tokio::spawn({
                let (gate, go) = (Arc::clone(&gate), Arc::clone(&go));
                async move {
                    while !go.load(Ordering::SeqCst) {
                        std::hint::spin_loop();
                    }
                    gate.speak("hi", "alloy", seen, || true).await
                }
            });
            go.store(true, Ordering::SeqCst);
            // Land the press at varying moments around the start of the reply.
            for _ in 0..(i % 50) * 20 {
                std::hint::spin_loop();
            }
            gate.press_begins();
            let ended = tokio::time::timeout(Duration::from_secs(5), reply)
                .await
                .unwrap_or_else(|_| panic!("run {i}: a reply played on after a press"))
                .unwrap();
            match ended {
                None => assert_eq!(speaker.calls(), vec!["stop"], "run {i}"),
                Some(Err(Error::Cancelled)) => {
                    started += 1;
                    // The reply started and was then ended: by the press, or by the second
                    // check when the press's own stop came before the reply registered.
                    let calls = speaker.calls();
                    let spoke = calls.iter().position(|c| c == "speak alloy: hi");
                    let ended = calls.iter().rposition(|c| c == "stop (ended a reply)");
                    assert!(
                        matches!((spoke, ended), (Some(s), Some(e)) if s < e),
                        "run {i}: {calls:?}"
                    );
                }
                other => panic!("run {i}: {other:?}"),
            }
        }
        // Not an assertion on timing, only a note of how the runs fell.
        eprintln!("{started} of 300 replies started before the press");
    }
}
