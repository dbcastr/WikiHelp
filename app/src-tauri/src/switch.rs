//! A recorder and a speaker that the settings screen can replace while the app runs (another
//! microphone, other voice settings). The controller keeps one of each for its lifetime and
//! never notices the swap.

use std::sync::{Arc, Mutex, MutexGuard, RwLock};
use std::task::Poll;

use async_trait::async_trait;
use wikihelp_core::{AudioClip, Recorder, Result, Speaker};

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Records with the current microphone. A press keeps the recorder it started with: its
/// `stop` or `cancel` goes to that one even if the microphone was changed meanwhile.
pub struct SwitchRecorder {
    current: Mutex<Arc<dyn Recorder>>,
    /// The recorder the press in progress started on.
    active: Mutex<Option<Arc<dyn Recorder>>>,
}

impl SwitchRecorder {
    pub fn new(recorder: Arc<dyn Recorder>) -> Self {
        Self {
            current: Mutex::new(recorder),
            active: Mutex::new(None),
        }
    }

    /// Uses `recorder` from the next press on.
    pub fn replace(&self, recorder: Arc<dyn Recorder>) {
        *lock(&self.current) = recorder;
    }

    /// The recorder of the press in progress, or the current one.
    fn take_active(&self) -> Arc<dyn Recorder> {
        lock(&self.active)
            .take()
            .unwrap_or_else(|| Arc::clone(&lock(&self.current)))
    }
}

impl Recorder for SwitchRecorder {
    fn start(&self) -> Result<()> {
        let recorder = Arc::clone(&lock(&self.current));
        let earlier = lock(&self.active).replace(Arc::clone(&recorder));
        // A press always ends in stop or cancel, so this is only a start that failed before.
        if let Some(earlier) = earlier
            && !Arc::ptr_eq(&earlier, &recorder)
        {
            earlier.cancel();
        }
        recorder.start()
    }

    fn stop(&self) -> Result<AudioClip> {
        self.take_active().stop()
    }

    fn cancel(&self) {
        self.take_active().cancel();
    }
}

/// Speaks with the current speaker. Replacing it stops whatever the old one was saying.
pub struct SwitchSpeaker {
    current: RwLock<Arc<dyn Speaker>>,
}

impl SwitchSpeaker {
    pub fn new(speaker: Arc<dyn Speaker>) -> Self {
        Self {
            current: RwLock::new(speaker),
        }
    }

    fn get(&self) -> Arc<dyn Speaker> {
        Arc::clone(&self.current.read().unwrap_or_else(|e| e.into_inner()))
    }

    /// Speaks with `speaker` from now on; a reply the old one is playing stops.
    pub fn replace(&self, speaker: Arc<dyn Speaker>) {
        let old = std::mem::replace(
            &mut *self.current.write().unwrap_or_else(|e| e.into_inner()),
            speaker,
        );
        old.stop();
    }
}

#[async_trait]
impl Speaker for SwitchSpeaker {
    async fn speak(&self, text: &str, voice: &str) -> Result<()> {
        let speaker = self.get();
        let mut reply = speaker.speak(text, voice);
        // A speaker learns of a reply on the first poll (see `speech`). If it was replaced
        // between `get` and that poll, its `stop` found nothing to stop: stop the reply here.
        // Replaced after this check, the reply was registered, so `replace` stopped it.
        let first = std::future::poll_fn(|cx| Poll::Ready(reply.as_mut().poll(cx))).await;
        if let Poll::Ready(result) = first {
            return result;
        }
        if !Arc::ptr_eq(&speaker, &self.get()) {
            speaker.stop();
        }
        reply.await
    }

    fn stop(&self) {
        self.get().stop();
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use wikihelp_core::{Error, WHISPER_SAMPLE_RATE};

    use super::*;
    use crate::speech::tests::FakeSpeaker;

    #[derive(Default)]
    struct Mic {
        calls: Mutex<Vec<&'static str>>,
    }

    impl Mic {
        fn calls(&self) -> Vec<&'static str> {
            lock(&self.calls).clone()
        }
    }

    impl Recorder for Mic {
        fn start(&self) -> Result<()> {
            lock(&self.calls).push("start");
            Ok(())
        }
        fn stop(&self) -> Result<AudioClip> {
            lock(&self.calls).push("stop");
            Ok(AudioClip {
                samples: vec![0.0; 10],
                sample_rate: WHISPER_SAMPLE_RATE,
            })
        }
        fn cancel(&self) {
            lock(&self.calls).push("cancel");
        }
    }

    #[test]
    fn a_press_ends_on_the_microphone_it_started_on() {
        let (a, b) = (Arc::new(Mic::default()), Arc::new(Mic::default()));
        let switch = SwitchRecorder::new(a.clone());
        switch.start().unwrap();
        switch.replace(b.clone());
        switch.stop().unwrap();
        assert_eq!(a.calls(), ["start", "stop"]);
        assert!(b.calls().is_empty());

        // The next press uses the new one, and so does its cancel.
        switch.start().unwrap();
        switch.cancel();
        assert_eq!(b.calls(), ["start", "cancel"]);
        assert_eq!(a.calls().len(), 2);
    }

    #[test]
    fn a_start_left_open_on_the_old_microphone_is_cancelled() {
        let (a, b) = (Arc::new(Mic::default()), Arc::new(Mic::default()));
        let switch = SwitchRecorder::new(a.clone());
        switch.start().unwrap(); // say its press never ended in stop or cancel
        switch.replace(b.clone());
        switch.start().unwrap();
        assert_eq!(a.calls(), ["start", "cancel"]);
        assert_eq!(b.calls(), ["start"]);
    }

    #[tokio::test]
    async fn replacing_the_speaker_stops_its_reply_and_the_next_one_uses_the_new_one() {
        let old = Arc::new(FakeSpeaker::endless());
        let new = Arc::new(FakeSpeaker::default());
        let switch = Arc::new(SwitchSpeaker::new(old.clone()));
        let reply = tokio::spawn({
            let switch = Arc::clone(&switch);
            async move { switch.speak("hi", "alloy").await }
        });
        while old.calls().is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        switch.replace(new.clone());
        let ended = tokio::time::timeout(Duration::from_secs(5), reply)
            .await
            .expect("the old reply stopped")
            .unwrap();
        assert!(matches!(ended, Err(Error::Cancelled)), "{ended:?}");
        assert_eq!(old.calls(), ["speak alloy: hi", "stop (ended a reply)"]);

        switch.speak("again", "marin").await.unwrap();
        switch.stop();
        assert_eq!(new.calls(), ["speak marin: again", "stop"]);
    }
}
