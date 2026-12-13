//! Connects the talk key to the voice and answering services and to the overlay.
//!
//! Events arrive on a channel from the keyboard hook. One thread runs the hold/tap machine and
//! its timer; recording start/stop/cancel happen on that thread (they are quick and must stay in
//! order), while transcription and the answer run as a task on the async runtime.
//!
//! The microphone opens on key-down. A tap cancels that recording and toggles the overlay; only
//! a hold is stopped, transcribed and asked, so a tap never produces a question. A hold is
//! discarded too (cancelled, never asked) when it cannot be answered: while the speech model is
//! still loading, or when it or the wiki database failed to load, the overlay says why in place
//! of "Listening…"; a recording that reaches 30 s says "Recording too long — try again."
//!
//! Each question logs one timing line to the console (see `timing`). A question that a newer
//! one replaces before it is asked (while it was transcribed, or while the answerer loaded) is
//! never sent to Claude; its result would be dropped anyway.
//!
//! A spoken reply starts only for an answer that is on screen with the key up, and any press
//! stops it, even one that comes before playback starts: the microphone is open while the key
//! is down, and a tap dismisses the answer.
//!
//! If that thread panics it cancels any recording, shows an error and starts over, ignoring the
//! rest of a press that was down. If it ever stops for good, the channel closes and the hook lets
//! the key through again.

use std::any::Any;
use std::future::Future;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex, MutexGuard, RwLock};
use std::time::Instant;

use wikihelp_core::{Answerer, Error, Recorder, Speaker, Transcriber};

use crate::holdtap::{Action, HoldSetting, HoldTap, MAX_RECORDING};
use crate::overlay::{Content, Overlay, Placed, Surface};
use crate::slot::{Load, Slot};
use crate::speech::SpeechGate;
use crate::switch::{SwitchRecorder, SwitchSpeaker};
use crate::timing::Timing;

/// What the keyboard hook reports.
#[derive(Debug, Clone, PartialEq)]
pub enum HookEvent {
    /// The talk key went down or up at `at` (when the key moved, not when the hook ran).
    Key { down: bool, at: Instant },
    /// Key-ups may have been lost: the input desktop changed (lock screen, UAC prompt,
    /// Ctrl+Alt+Del) or the hook had to be reinstalled. Forget the press in progress.
    Reset,
    /// The hook stopped working and could not be reinstalled.
    Failed(String),
}

/// After this many panics the hotkey thread gives up and the key is let through again.
const MAX_RESTARTS: usize = 5;

/// A loaded speech-to-text model.
pub struct SpeechModel {
    pub transcriber: Arc<dyn Transcriber>,
    /// Where it runs, for the timing line: "GPU (<name>)" or "CPU".
    pub backend: String,
    /// It runs on the CPU (Settings says why).
    pub on_cpu: bool,
}

/// The other crates, seen only through the `wikihelp-core` traits. The speech model and the
/// answerer load in the background; until then their slots are `Loading`.
///
/// The settings screen replaces any of them while the app runs (`set_*`). A question in
/// progress keeps what it started with; the next one uses the new service.
pub struct Services {
    recorder: SwitchRecorder,
    speech: RwLock<Slot<SpeechModel>>,
    answerer: RwLock<Slot<dyn Answerer>>,
    speaker: Arc<SwitchSpeaker>,
    /// Voice for spoken replies; `None` when they are off.
    voice: RwLock<Option<String>>,
}

fn read<T: Clone>(lock: &RwLock<T>) -> T {
    lock.read().unwrap_or_else(|e| e.into_inner()).clone()
}

fn write<T>(lock: &RwLock<T>, value: T) {
    *lock.write().unwrap_or_else(|e| e.into_inner()) = value;
}

impl Services {
    pub fn new(
        recorder: Arc<dyn Recorder>,
        speech: Slot<SpeechModel>,
        answerer: Slot<dyn Answerer>,
        speaker: Arc<dyn Speaker>,
        voice: Option<String>,
    ) -> Self {
        Self {
            recorder: SwitchRecorder::new(recorder),
            speech: RwLock::new(speech),
            answerer: RwLock::new(answerer),
            speaker: Arc::new(SwitchSpeaker::new(speaker)),
            voice: RwLock::new(voice),
        }
    }

    pub fn recorder(&self) -> &dyn Recorder {
        &self.recorder
    }

    pub fn speech(&self) -> Slot<SpeechModel> {
        read(&self.speech)
    }

    pub fn answerer(&self) -> Slot<dyn Answerer> {
        read(&self.answerer)
    }

    /// The speaker for spoken replies (it follows `set_speaker`).
    pub fn speaker(&self) -> Arc<dyn Speaker> {
        Arc::clone(&self.speaker) as Arc<dyn Speaker>
    }

    pub fn voice(&self) -> Option<String> {
        read(&self.voice)
    }

    /// Another microphone, from the next press on.
    pub fn set_recorder(&self, recorder: Arc<dyn Recorder>) {
        self.recorder.replace(recorder);
    }

    /// Another speech model (loading in its own slot).
    pub fn set_speech(&self, speech: Slot<SpeechModel>) {
        write(&self.speech, speech);
    }

    /// Another answerer (another wiki database).
    pub fn set_answerer(&self, answerer: Slot<dyn Answerer>) {
        write(&self.answerer, answerer);
    }

    /// Other voice settings: a reply in progress stops. `voice` is `None` when replies are off.
    pub fn set_speaker(&self, speaker: Arc<dyn Speaker>, voice: Option<String>) {
        write(&self.voice, voice);
        self.speaker.replace(speaker);
    }
    /// The speech model, or the message a hold shows in place of "Listening…" because it cannot
    /// be answered: the wiki database or the speech model failed to load, or the speech model is
    /// still loading or downloading. (An answerer that is still loading is waited for after the
    /// recording.) A failed load is started again, so the next hold may find it ready: a
    /// download that failed offline, or a database that has been built since.
    fn speech_or_blocker(&self) -> Result<Arc<SpeechModel>, String> {
        let (answerer_slot, speech_slot) = (self.answerer(), self.speech());
        let answerer = answerer_slot.get();
        let speech = speech_slot.get();
        if matches!(answerer, Load::Failed(_)) {
            answerer_slot.retry();
        }
        if matches!(speech, Load::Failed(_)) {
            speech_slot.retry();
        }
        if let Load::Failed(message) = answerer {
            return Err(message);
        }
        match speech {
            Load::Ready(speech) => Ok(speech),
            Load::Loading(progress) => Err(progress.unwrap_or_else(|| LOADING_SPEECH.into())),
            Load::Failed(message) => Err(message),
        }
    }
}

/// Shown when the transcript is empty (silence or noise).
pub const NOTHING_HEARD: &str = "Didn't catch that.";
/// Shown for a hold made before the speech model has loaded.
pub const LOADING_SPEECH: &str = "Loading speech model…";
/// Shown when a recording reached `MAX_RECORDING` and was discarded.
pub const TOO_LONG: &str = "Recording too long — try again.";

/// The overlay text for a failure.
pub fn error_message(error: &Error) -> String {
    match error {
        Error::Offline(_) => "Offline: couldn't reach Claude.".into(),
        Error::MissingKey(service) => format!("No {service} API key is set."),
        other => other.to_string(),
    }
}

pub struct Controller<S> {
    services: Arc<Services>,
    overlay: Arc<Overlay<S>>,
    /// Set when the press in progress cannot become a question, with the overlay message saying
    /// why: `Recorder::start` failed, or a service was not ready when the press became a hold
    /// (its recording was cancelled then). Either way there is nothing to stop or cancel when
    /// the key comes up. The message is shown only once the press is a hold (in place of
    /// "Listening…"), so a tap still just toggles.
    blocked: Arc<Mutex<Option<String>>>,
    speech: Arc<SpeechGate>,
}

impl<S> Clone for Controller<S> {
    fn clone(&self) -> Self {
        Self {
            services: Arc::clone(&self.services),
            overlay: Arc::clone(&self.overlay),
            blocked: Arc::clone(&self.blocked),
            speech: Arc::clone(&self.speech),
        }
    }
}

impl<S: Surface> Controller<S> {
    pub fn new(services: Arc<Services>, overlay: Arc<Overlay<S>>) -> Self {
        Self {
            blocked: Arc::new(Mutex::new(None)),
            speech: Arc::new(SpeechGate::new(services.speaker())),
            services,
            overlay,
        }
    }

    fn blocked(&self) -> MutexGuard<'_, Option<String>> {
        self.blocked.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Ends the blocked state of the press that just ended; `true` if it was blocked (so there
    /// is no recording to stop or cancel).
    fn take_blocked(&self) -> bool {
        self.blocked().take().is_some()
    }

    /// Acts on what the hold/tap machine decided. `at` is when the key event (or the deadline)
    /// behind it happened; for `FinishRecording` that is the key release, where timing starts.
    pub fn handle(&self, action: Action, at: Instant) {
        match action {
            Action::StartRecording => {
                // Every press ends a spoken reply (a tap dismisses it, a hold asks again) and
                // keeps one from starting while the key is down.
                self.speech.press_begins();
                let error = self
                    .services
                    .recorder()
                    .start()
                    .err()
                    .map(|e| error_message(&e));
                *self.blocked() = error;
            }
            Action::ShowListening => {
                // Not `take`: the key-up still has to know that there is nothing to stop.
                let message = {
                    let mut blocked = self.blocked();
                    if blocked.is_none()
                        && let Err(message) = self.services.speech_or_blocker()
                    {
                        // Nothing could answer this press: close the microphone now.
                        self.services.recorder().cancel();
                        *blocked = Some(message);
                    }
                    blocked.clone()
                };
                match message {
                    None => self.overlay.with(|m| m.listening()),
                    Some(message) => self.overlay.with(|m| m.show_error(message)),
                }
            }
            Action::Tap { listening_shown } => {
                self.speech.press_ends();
                // A blocked press has no recording to cancel, and if the threshold passed, its
                // message is what went up in place of "Listening…".
                if !self.take_blocked() {
                    self.services.recorder().cancel();
                    if listening_shown {
                        self.overlay.with(|m| m.cancel_listening());
                    }
                }
                let hid = self.overlay.with(|m| {
                    let was_visible = m.visible();
                    m.toggle();
                    was_visible && !m.visible()
                });
                // Dismissed: the reply stops (its key-down stopped it already; this also covers
                // a reply that was just starting). Shown again: it is not spoken again.
                if hid {
                    self.speech.stop();
                }
            }
            Action::FinishRecording => {
                self.speech.press_ends();
                if let Some((generation, job)) = self.finish_job(at) {
                    self.spawn(generation, job);
                }
            }
            Action::RecordingTooLong => {
                // The microphone closes now; the rest of the press is ignored.
                self.speech.press_ends();
                // A blocked press was not recording, and its message stays up.
                if !self.take_blocked() {
                    self.services.recorder().cancel();
                    eprintln!(
                        "recording: reached {} s; discarded, not sent",
                        MAX_RECORDING.as_secs()
                    );
                    self.overlay.with(|m| m.show_error(TOO_LONG.into()));
                }
            }
        }
    }

    /// Asks a typed question (`--ask`), as if it had been heard: no microphone, no Whisper.
    pub fn ask_typed(&self, question: String) {
        let (generation, job) = self.typed_job(question);
        self.spawn(generation, job);
    }

    fn typed_job(&self, question: String) -> (u64, impl Future<Output = Timing> + Send + 'static) {
        self.speech.stop();
        let generation = self.overlay.with(|m| m.start_question());
        let job = answer(
            self.job_context(generation),
            question,
            Timing::typed(Instant::now()),
        );
        (generation, job)
    }

    fn job_context(&self, generation: u64) -> JobContext<S> {
        JobContext {
            services: Arc::clone(&self.services),
            overlay: Arc::clone(&self.overlay),
            speech: Arc::clone(&self.speech),
            generation,
        }
    }

    /// Runs a question's job on the async runtime.
    fn spawn(&self, generation: u64, job: impl Future<Output = Timing> + Send + 'static) {
        // A panic in the job would otherwise leave "…" on screen.
        let overlay = Arc::clone(&self.overlay);
        tauri::async_runtime::spawn(async move {
            if let Err(e) = tauri::async_runtime::spawn(job).await {
                overlay.with(|m| {
                    m.update(
                        generation,
                        Content::Error {
                            question: None,
                            message: format!("Internal error: {e}"),
                        },
                    )
                });
            }
        });
    }

    /// The press in progress was lost (see `HookEvent::Reset`): discard its recording and, if
    /// "Listening…" was up, put back what the overlay showed before.
    pub fn interrupt(&self) {
        self.speech.press_ends();
        if !self.take_blocked() {
            self.services.recorder().cancel();
            // Does nothing if "Listening…" never went up.
            self.overlay.with(|m| m.cancel_listening());
        }
    }

    /// Replaces whatever is on screen with `message`, and ends any reply about it.
    pub fn show_error(&self, message: String) {
        self.speech.stop();
        self.overlay.with(|m| m.show_error(message));
    }

    /// After a panic on the hotkey thread: make sure the microphone is off and say so.
    fn recover(&self, message: String) {
        self.speech.press_ends();
        self.blocked().take();
        let services = Arc::clone(&self.services);
        if catch_unwind(AssertUnwindSafe(|| services.recorder().cancel())).is_err() {
            eprintln!("hotkey: Recorder::cancel panicked too");
        }
        self.show_error(message);
    }

    /// Releases the key like `Action::FinishRecording`, then awaits the whole
    /// transcribe-and-answer job (tests).
    #[cfg(test)]
    pub async fn finish_recording(&self) -> Option<Timing> {
        self.speech.press_ends();
        let (_, job) = self.finish_job(Instant::now())?;
        Some(job.await)
    }

    /// Stops the recorder now and returns the question's generation and the rest of the work
    /// (transcribe, ask, show) as a future that resolves to the question's timing. `None` when
    /// the press was blocked: its message stays on screen.
    fn finish_job(
        &self,
        released: Instant,
    ) -> Option<(u64, impl Future<Output = Timing> + Send + 'static)> {
        if self.take_blocked() {
            return None;
        }
        // Already checked when "Listening…" went up; this only catches a press that skipped it.
        let speech = match self.services.speech_or_blocker() {
            Ok(speech) => speech,
            Err(message) => {
                self.services.recorder().cancel();
                self.overlay.with(|m| m.show_error(message));
                return None;
            }
        };
        let generation = self.overlay.with(|m| m.start_question());
        let clip = self.services.recorder().stop();
        let job = self.job_context(generation);
        let mut timing = Timing::spoken(released, speech.backend.clone());
        let job = async move {
            let clip = match clip {
                Ok(clip) => clip,
                Err(e) => return job.fail(None, &e, timing),
            };
            timing.audio(clip.duration_ms());
            let transcriber = Arc::clone(&speech.transcriber);
            let heard = tokio::task::spawn_blocking(move || transcriber.transcribe(&clip))
                .await
                .unwrap_or_else(|e| Err(Error::Other(format!("transcription task failed: {e}"))));
            timing.transcript_ready(Instant::now());
            let question = match heard {
                Ok(text) => text.trim().to_string(),
                Err(e) => return job.fail(None, &e, timing),
            };
            if question.is_empty() {
                timing.note("nothing heard");
                let nothing = Content::Error {
                    question: None,
                    message: NOTHING_HEARD.into(),
                };
                return job.finish(nothing, timing).0;
            }
            answer(job, question, timing).await
        };
        Some((generation, job))
    }
}

/// What a question's job works with.
struct JobContext<S> {
    services: Arc<Services>,
    overlay: Arc<Overlay<S>>,
    speech: Arc<SpeechGate>,
    generation: u64,
}

impl<S: Surface> JobContext<S> {
    fn is_current(&self) -> bool {
        self.overlay.with(|m| m.is_current(self.generation))
    }

    /// Logs the timing line of a question that a newer one replaced before it was asked.
    fn superseded(&self, mut timing: Timing) -> Timing {
        timing.note("superseded by a newer question; not asked");
        timing.log();
        timing
    }

    /// Shows a failure and logs the timing line.
    fn fail(&self, question: Option<String>, error: &Error, mut timing: Timing) -> Timing {
        let message = error_message(error);
        timing.note(format!("error: {message}"));
        self.finish(Content::Error { question, message }, timing).0
    }

    /// Shows the question's final content and logs the timing line. "shown" is timed only when
    /// the content is on screen.
    fn finish(&self, content: Content, mut timing: Timing) -> (Timing, Placed) {
        let placed = self.overlay.with(|m| m.update(self.generation, content));
        match placed {
            Placed::Shown => timing.shown(Instant::now()),
            Placed::BehindListening => {
                timing.note("kept behind \"Listening…\" (shown only if that press is a tap)")
            }
            Placed::Stale => timing.note("superseded by a newer question; not shown"),
        }
        timing.log();
        (timing, placed)
    }
}

/// Asks the answerer and shows the result, for a question heard or typed. Logs the timing line
/// before any spoken reply starts.
async fn answer<S: Surface>(job: JobContext<S>, question: String, mut timing: Timing) -> Timing {
    timing.question(&question);
    let thinking = Content::Thinking {
        question: Some(question.clone()),
    };
    if job.overlay.with(|m| m.update(job.generation, thinking)) == Placed::Stale {
        // A newer question started while this one was transcribed: its answer would be dropped,
        // so don't spend an API call on it.
        return job.superseded(timing);
    }
    let answerer = match job.services.answerer().wait().await {
        Ok(answerer) => answerer,
        Err(message) => return job.fail(Some(question), &Error::Other(message), timing),
    };
    // The same while the answerer was loading.
    if !job.is_current() {
        return job.superseded(timing);
    }
    let asked = answerer.ask(&question).await;
    // Let go of the answerer (and its database connection) now, not after a spoken reply
    // that may last minutes: a wiki database build has to replace that file.
    drop(answerer);
    let answer = match asked {
        Ok(answer) => answer,
        // Stopped on purpose (dismissed): don't leave "…" on screen.
        Err(Error::Cancelled) => {
            timing.answer_ready(Instant::now(), None);
            timing.note("cancelled");
            job.overlay.with(|m| m.abandon(job.generation));
            timing.log();
            return timing;
        }
        Err(e) => {
            timing.answer_ready(Instant::now(), None);
            return job.fail(Some(question), &e, timing);
        }
    };
    timing.answer_ready(Instant::now(), Some(answer.from_cache));
    let spoken = answer.text.clone();
    let content = Content::Answer {
        question: if answer.question.trim().is_empty() {
            question
        } else {
            answer.question
        },
        text: answer.text,
        gate: answer.gate,
        stage: answer
            .stage_update
            .map(|stage| stage.label.trim().to_string())
            .filter(|label| !label.is_empty()),
    };
    // Presses so far, read before the answer goes up: a press after this point (a tap
    // dismissing it, or the next question) keeps the reply from starting, or stops it.
    let seen = job.speech.presses_so_far();
    let (timing, placed) = job.finish(content, timing);
    if let Some(voice) = &job.services.voice()
        && placed == Placed::Shown
    {
        let still_shown = || job.overlay.with(|m| m.shows(job.generation));
        match job.speech.speak(&spoken, voice, seen, still_shown).await {
            None | Some(Ok(()) | Err(Error::Cancelled)) => {}
            Some(Err(e)) => eprintln!("speech: {}", error_message(&e)),
        }
    }
    timing
}

/// Runs the hold/tap machine on hook events until the channel closes. Blocks; call it on its
/// own thread. A panic cancels any recording, shows an error and restarts with a fresh machine;
/// after `MAX_RESTARTS` it gives up, which closes the channel so the hook lets the key through.
/// `hold` is read at each new press, so the settings screen can change it.
pub fn run<S: Surface>(events: Receiver<HookEvent>, hold: HoldSetting, controller: Controller<S>) {
    // Whether the talk key is down, as last reported. It outlives a restart, so the rest of a
    // press that was down when a panic struck is ignored, not taken for a new press.
    let mut key_down = false;
    for _ in 0..MAX_RESTARTS {
        match catch_unwind(AssertUnwindSafe(|| {
            run_machine(&events, &hold, &controller, &mut key_down)
        })) {
            Ok(()) => return,
            Err(panic) => {
                let message = panic_message(panic.as_ref());
                eprintln!("hotkey: internal error: {message}; starting over");
                controller.recover(format!("Internal error: {message}"));
            }
        }
    }
    eprintln!("hotkey: too many internal errors; the talk key is off");
    controller.show_error(
        "The talk key stopped working after repeated internal errors. Restart WikiHelp.".into(),
    );
}

fn run_machine<S: Surface>(
    events: &Receiver<HookEvent>,
    hold: &HoldSetting,
    controller: &Controller<S>,
    key_down: &mut bool,
) {
    let mut machine = HoldTap::new(hold.get());
    if *key_down {
        machine.ignore_press();
    }
    loop {
        let event = match machine.deadline() {
            None => match events.recv() {
                Ok(event) => event,
                Err(_) => return,
            },
            Some(deadline) => {
                match events.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                    Ok(event) => event,
                    Err(RecvTimeoutError::Timeout) => {
                        let now = Instant::now();
                        if let Some(action) = machine.tick(now) {
                            controller.handle(action, now);
                        }
                        continue;
                    }
                    Err(RecvTimeoutError::Disconnected) => return,
                }
            }
        };
        match event {
            HookEvent::Key { down, at } => {
                *key_down = down;
                // Deadlines that passed before this event happened come first.
                while let Some(action) = machine.tick(at) {
                    controller.handle(action, at);
                }
                let action = if down {
                    // Ignored unless this starts a new press.
                    machine.set_hold(hold.get());
                    machine.key_down(at)
                } else {
                    machine.key_up(at)
                };
                if let Some(action) = action {
                    controller.handle(action, at);
                }
            }
            HookEvent::Reset => {
                *key_down = false;
                if machine.reset() {
                    controller.interrupt();
                }
            }
            HookEvent::Failed(message) => {
                *key_down = false;
                if machine.reset() {
                    controller.interrupt();
                }
                controller.show_error(message);
            }
        }
    }
}

pub fn panic_message(panic: &(dyn Any + Send)) -> String {
    if let Some(s) = panic.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = panic.downcast_ref::<String>() {
        s.clone()
    } else {
        "unknown panic".into()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use async_trait::async_trait;
    use wikihelp_core::{Answer, AudioClip, QuestionKind, Result, Stage, WHISPER_SAMPLE_RATE};

    use super::*;
    use crate::overlay::tests::FakeSurface;
    use crate::speech::tests::FakeSpeaker;

    #[derive(Default, Clone, Copy, PartialEq)]
    enum Start {
        #[default]
        Works,
        Fails,
        /// Panics the first time, then works.
        PanicsOnce,
    }

    #[derive(Default)]
    struct FakeRecorder {
        calls: Mutex<Vec<&'static str>>,
        start: Mutex<Start>,
    }

    impl FakeRecorder {
        fn calls(&self) -> Vec<&'static str> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl Recorder for FakeRecorder {
        fn start(&self) -> Result<()> {
            self.calls.lock().unwrap().push("start");
            let mode = *self.start.lock().unwrap();
            match mode {
                Start::Works => Ok(()),
                Start::Fails => Err(Error::Audio("no input device".into())),
                Start::PanicsOnce => {
                    *self.start.lock().unwrap() = Start::Works;
                    panic!("boom");
                }
            }
        }
        fn stop(&self) -> Result<AudioClip> {
            self.calls.lock().unwrap().push("stop");
            Ok(AudioClip {
                samples: vec![0.0; 16_000],
                sample_rate: WHISPER_SAMPLE_RATE,
            })
        }
        fn cancel(&self) {
            self.calls.lock().unwrap().push("cancel");
        }
    }

    struct FakeTranscriber(Result<String>);

    impl Transcriber for FakeTranscriber {
        fn transcribe(&self, _clip: &AudioClip) -> Result<String> {
            match &self.0 {
                Ok(text) => Ok(text.clone()),
                Err(_) => Err(Error::Audio("no model".into())),
            }
        }
    }

    fn speech_model(heard: Result<String>) -> Arc<SpeechModel> {
        Arc::new(SpeechModel {
            transcriber: Arc::new(FakeTranscriber(heard)),
            backend: "GPU (Test GPU)".into(),
            on_cpu: false,
        })
    }

    #[derive(Clone, Copy)]
    enum Reply {
        Answer,
        /// The answer, from the cache.
        Cached,
        /// An answer whose question saved a stage with this label.
        SavesStage(&'static str),
        Offline,
        MissingKey,
        Cancelled,
    }

    struct FakeAnswerer {
        reply: Reply,
        asked: AtomicUsize,
    }

    impl FakeAnswerer {
        fn asked(&self) -> usize {
            self.asked.load(Ordering::SeqCst)
        }
    }

    #[async_trait]
    impl Answerer for FakeAnswerer {
        async fn ask(&self, question: &str) -> Result<Answer> {
            self.asked.fetch_add(1, Ordering::SeqCst);
            let answer = Answer {
                question: question.to_uppercase(),
                text: "Use a pickaxe.".into(),
                kind: QuestionKind::Fact,
                gate: Some("Pre-Hardmode".into()),
                found: true,
                sources: vec![],
                from_cache: false,
                stage_update: None,
            };
            match self.reply {
                Reply::Answer => Ok(answer),
                Reply::Cached => Ok(Answer {
                    from_cache: true,
                    ..answer
                }),
                Reply::SavesStage(label) => Ok(Answer {
                    stage_update: Some(Stage {
                        label: label.into(),
                    }),
                    ..answer
                }),
                Reply::Offline => Err(Error::Offline("dns".into())),
                Reply::MissingKey => Err(Error::MissingKey("Claude")),
                Reply::Cancelled => Err(Error::Cancelled),
            }
        }
        fn stage(&self) -> Option<Stage> {
            None
        }
        fn set_stage(&self, _stage: Option<Stage>) -> Result<()> {
            Ok(())
        }
    }

    /// How to build the services; by default everything is loaded and spoken replies are off.
    #[derive(Default)]
    struct Setup {
        /// `None`: loaded, hearing what the test says.
        speech: Option<Slot<SpeechModel>>,
        /// `None`: loaded, the `FakeAnswerer`.
        answerer: Option<Slot<dyn Answerer>>,
        voice: Option<&'static str>,
        /// Spoken replies play until a press stops them.
        endless_speech: bool,
    }

    struct Fixture {
        c: Controller<FakeSurface>,
        services: Arc<Services>,
        recorder: Arc<FakeRecorder>,
        overlay: Arc<Overlay<FakeSurface>>,
        answerer: Arc<FakeAnswerer>,
        speaker: Arc<FakeSpeaker>,
    }

    fn build(heard: Result<String>, reply: Reply, setup: Setup) -> Fixture {
        let recorder = Arc::new(FakeRecorder::default());
        let answerer = Arc::new(FakeAnswerer {
            reply,
            asked: AtomicUsize::new(0),
        });
        let speaker = Arc::new(if setup.endless_speech {
            FakeSpeaker::endless()
        } else {
            FakeSpeaker::default()
        });
        let services = Arc::new(Services::new(
            recorder.clone(),
            setup
                .speech
                .unwrap_or_else(|| Slot::ready(speech_model(heard))),
            setup
                .answerer
                .unwrap_or_else(|| Slot::ready(answerer.clone() as Arc<dyn Answerer>)),
            speaker.clone(),
            setup.voice.map(str::to_string),
        ));
        let overlay = Arc::new(Overlay::new(FakeSurface::default()));
        Fixture {
            c: Controller::new(Arc::clone(&services), overlay.clone()),
            services,
            recorder,
            overlay,
            answerer,
            speaker,
        }
    }

    fn controller(
        heard: Result<String>,
        reply: Reply,
    ) -> (
        Controller<FakeSurface>,
        Arc<FakeRecorder>,
        Arc<Overlay<FakeSurface>>,
    ) {
        let f = build(heard, reply, Setup::default());
        (f.c, f.recorder, f.overlay)
    }

    /// Handles `action` as if its key event happened now.
    fn act(c: &Controller<FakeSurface>, action: Action) {
        c.handle(action, Instant::now());
    }

    fn contents(overlay: &Overlay<FakeSurface>) -> Vec<Option<Content>> {
        let renders = overlay.surface().renders.lock().unwrap();
        renders.iter().map(|v| v.content.clone()).collect()
    }

    fn message(text: &str) -> Option<Content> {
        Some(Content::Error {
            question: None,
            message: text.into(),
        })
    }

    /// Puts a finished answer on screen, as if a question had been asked before.
    fn show_earlier_answer(overlay: &Overlay<FakeSurface>) -> Content {
        let earlier = Content::Error {
            question: None,
            message: "earlier".into(),
        };
        overlay.with(|m| {
            let g = m.start_question();
            m.update(g, earlier.clone());
        });
        earlier
    }

    #[tokio::test]
    async fn hold_records_from_key_down_then_shows_listening_question_and_answer() {
        let (c, recorder, overlay) = controller(Ok(" where is iron? ".into()), Reply::Answer);
        act(&c, Action::StartRecording);
        assert_eq!(recorder.calls(), vec!["start"]);
        assert!(contents(&overlay).is_empty(), "nothing shown at key-down");
        act(&c, Action::ShowListening);
        c.finish_recording().await;
        assert_eq!(recorder.calls(), vec!["start", "stop"]);
        assert_eq!(
            contents(&overlay),
            vec![
                Some(Content::Listening),
                Some(Content::Thinking { question: None }),
                Some(Content::Thinking {
                    question: Some("where is iron?".into())
                }),
                Some(Content::Answer {
                    question: "WHERE IS IRON?".into(),
                    text: "Use a pickaxe.".into(),
                    gate: Some("Pre-Hardmode".into()),
                    stage: None,
                }),
            ]
        );
        assert!(overlay.view().visible);
    }

    #[tokio::test]
    async fn a_saved_stage_is_shown_with_the_answer() {
        let (c, _, overlay) = controller(
            Ok("I just beat Skeletron".into()),
            Reply::SavesStage(" Pre-Hardmode, post-Skeletron "),
        );
        act(&c, Action::StartRecording);
        act(&c, Action::ShowListening);
        c.finish_recording().await;
        assert!(matches!(
            overlay.view().content,
            Some(Content::Answer { stage: Some(label), .. }) if label == "Pre-Hardmode, post-Skeletron"
        ));

        // A blank label is not worth a line.
        let (c, _, overlay) = controller(Ok("q".into()), Reply::SavesStage("  "));
        c.finish_recording().await;
        assert!(matches!(
            overlay.view().content,
            Some(Content::Answer { stage: None, .. })
        ));
    }

    #[tokio::test]
    async fn silence_says_nothing_was_heard_without_asking() {
        let f = build(Ok("  ".into()), Reply::Offline, Setup::default());
        let timing = f.c.finish_recording().await.unwrap();
        assert_eq!(f.overlay.view().content, message(NOTHING_HEARD));
        assert_eq!(f.answerer.asked(), 0);
        assert!(
            timing.line().contains("| nothing heard"),
            "{}",
            timing.line()
        );
    }

    #[tokio::test]
    async fn failures_are_shown_with_the_question() {
        let (c, _, overlay) = controller(Ok("q".into()), Reply::Offline);
        c.finish_recording().await;
        assert_eq!(
            overlay.view().content,
            Some(Content::Error {
                question: Some("q".into()),
                message: "Offline: couldn't reach Claude.".into()
            })
        );

        let (c, _, overlay) = controller(Ok("q".into()), Reply::MissingKey);
        let timing = c.finish_recording().await.unwrap();
        assert!(matches!(
            overlay.view().content,
            Some(Content::Error { message, .. }) if message == "No Claude API key is set."
        ));
        assert!(
            timing
                .line()
                .ends_with("| \"q\" | error: No Claude API key is set."),
            "{}",
            timing.line()
        );

        let (c, _, overlay) = controller(Err(Error::Cancelled), Reply::Answer);
        c.finish_recording().await;
        assert_eq!(overlay.view().content, message("audio: no model"));
    }

    #[tokio::test]
    async fn cancelled_answer_hides_and_leaves_no_placeholder() {
        let (c, _, overlay) = controller(Ok("q".into()), Reply::Cancelled);
        c.finish_recording().await;
        let view = overlay.view();
        assert!(!view.visible);
        assert_eq!(view.content, None, "nothing was answered before");
    }

    #[tokio::test]
    async fn failed_start_shows_its_error_only_once_the_press_is_a_hold() {
        let (c, recorder, overlay) = controller(Ok("q".into()), Reply::Answer);
        *recorder.start.lock().unwrap() = Start::Fails;
        let start_error = message("audio: no input device");

        // Key-down: the error is kept back, the press may be a tap.
        act(&c, Action::StartRecording);
        assert!(contents(&overlay).is_empty());
        // Threshold: the error goes up in place of "Listening…" and stays through release.
        act(&c, Action::ShowListening);
        assert_eq!(overlay.view().content, start_error);
        c.finish_recording().await;
        assert_eq!(overlay.view().content, start_error);
        assert!(overlay.view().visible);
        assert_eq!(recorder.calls(), vec!["start"], "no stop()");

        // A tap with a failed start just toggles: nothing to cancel, no error flashed.
        act(&c, Action::StartRecording);
        act(
            &c,
            Action::Tap {
                listening_shown: false,
            },
        );
        assert_eq!(recorder.calls(), vec!["start", "start"]);
        assert!(!overlay.view().visible);
        assert_eq!(overlay.view().content, start_error);

        // A raced tap after a failed start: nothing to cancel either.
        act(&c, Action::StartRecording);
        act(&c, Action::ShowListening);
        act(
            &c,
            Action::Tap {
                listening_shown: true,
            },
        );
        assert_eq!(recorder.calls(), vec!["start", "start", "start"]);

        // The next press that starts fine is handled normally.
        *recorder.start.lock().unwrap() = Start::Works;
        act(&c, Action::StartRecording);
        act(&c, Action::ShowListening);
        c.finish_recording().await;
        assert_eq!(
            recorder.calls(),
            vec!["start", "start", "start", "start", "stop"]
        );
        assert!(matches!(
            overlay.view().content,
            Some(Content::Answer { .. })
        ));
    }

    #[tokio::test]
    async fn a_hold_while_the_speech_model_loads_is_discarded() {
        let speech = Slot::loading();
        let f = build(
            Ok("q".into()),
            Reply::Answer,
            Setup {
                speech: Some(speech.clone()),
                ..Setup::default()
            },
        );

        // A tap is just a tap: no message.
        act(&f.c, Action::StartRecording);
        act(
            &f.c,
            Action::Tap {
                listening_shown: false,
            },
        );
        assert!(contents(&f.overlay).is_empty());

        // A hold says so in place of "Listening…" and closes the microphone at once.
        act(&f.c, Action::StartRecording);
        act(&f.c, Action::ShowListening);
        assert_eq!(f.overlay.view().content, message(LOADING_SPEECH));
        assert_eq!(
            f.recorder.calls(),
            vec!["start", "cancel", "start", "cancel"]
        );
        // Its release stops nothing and asks nothing; the message stays.
        assert!(f.c.finish_recording().await.is_none());
        assert_eq!(f.recorder.calls().len(), 4, "no stop()");
        assert_eq!(f.answerer.asked(), 0);
        assert_eq!(f.overlay.view().content, message(LOADING_SPEECH));
        // Neither does the 30 s cap.
        act(&f.c, Action::StartRecording);
        act(&f.c, Action::ShowListening);
        act(&f.c, Action::RecordingTooLong);
        assert_eq!(f.recorder.calls().len(), 6, "start and cancel only");
        assert_eq!(f.overlay.view().content, message(LOADING_SPEECH));

        // Once it has loaded, holds are asked.
        speech.set(Ok(speech_model(Ok("q".into()))));
        act(&f.c, Action::StartRecording);
        act(&f.c, Action::ShowListening);
        assert_eq!(f.overlay.view().content, Some(Content::Listening));
        f.c.finish_recording().await;
        assert_eq!(f.answerer.asked(), 1);
        assert!(matches!(
            f.overlay.view().content,
            Some(Content::Answer { .. })
        ));
    }

    #[tokio::test]
    async fn missing_data_is_shown_on_hold() {
        // The database message wins over a model that is still loading.
        let f = build(
            Ok("q".into()),
            Reply::Answer,
            Setup {
                speech: Some(Slot::loading()),
                answerer: Some(Slot::failed("Wiki database not found: X:\\data\\wiki.db")),
                ..Setup::default()
            },
        );
        act(&f.c, Action::StartRecording);
        act(&f.c, Action::ShowListening);
        assert_eq!(
            f.overlay.view().content,
            message("Wiki database not found: X:\\data\\wiki.db")
        );
        assert!(f.c.finish_recording().await.is_none());
        assert_eq!(f.recorder.calls(), vec!["start", "cancel"]);

        let f = build(
            Ok("q".into()),
            Reply::Answer,
            Setup {
                speech: Some(Slot::failed("Couldn't load the speech model: x")),
                ..Setup::default()
            },
        );
        act(&f.c, Action::StartRecording);
        act(&f.c, Action::ShowListening);
        assert_eq!(
            f.overlay.view().content,
            message("Couldn't load the speech model: x")
        );
        assert!(f.c.finish_recording().await.is_none());
        assert_eq!(f.answerer.asked(), 0);
    }

    #[tokio::test]
    async fn the_answer_waits_for_the_answerer_to_load() {
        let slot: Slot<dyn Answerer> = Slot::loading();
        let f = build(
            Ok("q".into()),
            Reply::Answer,
            Setup {
                answerer: Some(slot.clone()),
                ..Setup::default()
            },
        );
        act(&f.c, Action::StartRecording);
        act(&f.c, Action::ShowListening);
        assert_eq!(f.overlay.view().content, Some(Content::Listening));
        let c = f.c.clone();
        let job = tokio::spawn(async move { c.finish_recording().await });
        comes_to_show(
            &f.overlay,
            Content::Thinking {
                question: Some("q".into()),
            },
        )
        .await;
        slot.set(Ok(f.answerer.clone() as Arc<dyn Answerer>));
        job.await.unwrap();
        assert!(matches!(
            f.overlay.view().content,
            Some(Content::Answer { .. })
        ));
    }

    #[tokio::test]
    async fn a_question_superseded_while_transcribing_is_never_asked() {
        let f = build(Ok("q".into()), Reply::Answer, Setup::default());
        let (_, first) = f.c.finish_job(Instant::now()).unwrap();
        let (_, second) = f.c.finish_job(Instant::now()).unwrap();
        let timing = first.await;
        assert_eq!(f.answerer.asked(), 0, "no API call for a dropped answer");
        assert!(timing.line().contains("superseded"), "{}", timing.line());
        second.await;
        assert_eq!(f.answerer.asked(), 1);
        assert!(matches!(
            f.overlay.view().content,
            Some(Content::Answer { .. })
        ));
    }

    #[tokio::test]
    async fn timing_reports_cache_hits_and_where_whisper_ran() {
        let f = build(Ok("where is iron".into()), Reply::Cached, Setup::default());
        let line = f.c.finish_recording().await.unwrap().line();
        assert!(
            line.starts_with("timing: key release -> transcript "),
            "{line}"
        );
        assert!(
            line.contains(
                " | cache hit | Whisper: GPU (Test GPU) | audio 1.0 s | \"where is iron\""
            ),
            "{line}"
        );
        assert!(!line.contains("shown -"), "{line}");

        let f = build(Ok("q".into()), Reply::Answer, Setup::default());
        let line = f.c.finish_recording().await.unwrap().line();
        assert!(line.contains(" | cache miss | "), "{line}");
    }

    #[tokio::test]
    async fn a_typed_question_skips_the_microphone() {
        let f = build(Err(Error::Cancelled), Reply::MissingKey, Setup::default());
        let (_, job) = f.c.typed_job("where is the dungeon".into());
        let line = job.await.line();
        assert!(f.recorder.calls().is_empty());
        assert_eq!(
            f.overlay.view().content,
            Some(Content::Error {
                question: Some("where is the dungeon".into()),
                message: "No Claude API key is set.".into()
            })
        );
        assert!(
            line.starts_with("timing: typed question -> answer "),
            "{line}"
        );
    }

    #[tokio::test]
    async fn the_real_answerer_without_a_key_shows_the_missing_key_message() {
        use crate::services::tests::{closed_port_url, temp_dir, tiny_database};
        let dir = temp_dir("controller-no-key");
        let database = tiny_database(&dir);
        // Claude at a closed local port, and no key: nothing can leave this machine.
        let claude = answer::ClaudeConfig {
            base_url: closed_port_url(),
            ..answer::ClaudeConfig::default()
        };
        let real = crate::services::open_answerer(&database, &dir.join("stage.json"), claude, None)
            .unwrap();
        let f = build(
            Ok("Where is the Dungeon?".into()),
            Reply::Answer,
            Setup {
                answerer: Some(Slot::ready(real)),
                ..Setup::default()
            },
        );
        act(&f.c, Action::StartRecording);
        act(&f.c, Action::ShowListening);
        let line = f.c.finish_recording().await.unwrap().line();
        assert_eq!(
            f.overlay.view().content,
            Some(Content::Error {
                question: Some("Where is the Dungeon?".into()),
                message: "No Claude API key is set.".into()
            })
        );
        assert!(line.ends_with("error: No Claude API key is set."), "{line}");
        drop(f); // closes the database, so Windows lets the folder go
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Waits until the overlay shows `content`: transcription runs on a blocking thread, which
    /// a busy machine may start late. Fails after 5 s.
    async fn comes_to_show(overlay: &Overlay<FakeSurface>, content: Content) {
        for _ in 0..1_000 {
            if overlay.view().content.as_ref() == Some(&content) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!(
            "the overlay never showed {content:?}; it shows {:?}",
            overlay.view().content
        );
    }

    /// A spoken question whose job is running and waiting for `answerer` to load.
    async fn question_waiting_for(f: &Fixture) -> tokio::task::JoinHandle<Timing> {
        let (_, job) = f.c.finish_job(Instant::now()).unwrap();
        let job = tokio::spawn(job);
        // Transcribed, waiting for the answerer.
        comes_to_show(
            &f.overlay,
            Content::Thinking {
                question: Some("q".into()),
            },
        )
        .await;
        job
    }

    #[tokio::test]
    async fn an_answer_that_arrives_while_the_key_is_held_is_not_spoken() {
        let slot: Slot<dyn Answerer> = Slot::loading();
        let f = build(
            Ok("q".into()),
            Reply::Answer,
            Setup {
                answerer: Some(slot.clone()),
                voice: Some("alloy"),
                ..Setup::default()
            },
        );
        let q1 = question_waiting_for(&f).await;
        // The user holds the key for a follow-up: the microphone is open, "Listening…" is up.
        act(&f.c, Action::StartRecording);
        act(&f.c, Action::ShowListening);
        slot.set(Ok(f.answerer.clone() as Arc<dyn Answerer>));
        let line = q1.await.unwrap().line();
        assert_eq!(f.answerer.asked(), 1);
        assert_eq!(f.overlay.view().content, Some(Content::Listening));
        assert_eq!(f.speaker.calls(), vec!["stop"], "never spoken");
        assert!(line.contains("-> shown - |"), "not on screen: {line}");
        assert!(line.contains("kept behind \"Listening…\""), "{line}");

        // The press was a tap after all: the answer is put back and the tap toggles it away,
        // still without a word.
        act(
            &f.c,
            Action::Tap {
                listening_shown: true,
            },
        );
        assert!(matches!(
            f.overlay.view().content,
            Some(Content::Answer { .. })
        ));
        assert_eq!(f.speaker.calls(), vec!["stop", "stop"], "never spoken");
    }

    #[tokio::test]
    async fn an_answer_that_arrives_during_a_tap_is_not_spoken() {
        let slot: Slot<dyn Answerer> = Slot::loading();
        let f = build(
            Ok("q".into()),
            Reply::Answer,
            Setup {
                answerer: Some(slot.clone()),
                voice: Some("alloy"),
                ..Setup::default()
            },
        );
        let q1 = question_waiting_for(&f).await;
        // Key-down of what will be a tap (under the threshold, so no "Listening…").
        act(&f.c, Action::StartRecording);
        slot.set(Ok(f.answerer.clone() as Arc<dyn Answerer>));
        let line = q1.await.unwrap().line();
        assert!(matches!(
            f.overlay.view().content,
            Some(Content::Answer { .. })
        ));
        assert!(!line.contains("shown -"), "it is on screen: {line}");
        act(
            &f.c,
            Action::Tap {
                listening_shown: false,
            },
        );
        assert!(!f.overlay.view().visible, "the tap dismissed it");
        // From the key-down, and from the tap hiding the answer.
        assert_eq!(f.speaker.calls(), vec!["stop", "stop"], "never spoken");
    }

    /// Waits until the fake speaker has started a reply.
    async fn reply_started(f: &Fixture) {
        for _ in 0..500 {
            if f.speaker.calls().iter().any(|c| c.starts_with("speak")) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("no reply started: {:?}", f.speaker.calls());
    }

    #[tokio::test]
    async fn a_press_stops_a_spoken_reply() {
        let f = build(
            Ok("q".into()),
            Reply::Answer,
            Setup {
                voice: Some("alloy"),
                endless_speech: true,
                ..Setup::default()
            },
        );
        let c = f.c.clone();
        let job = tokio::spawn(async move { c.finish_recording().await });
        reply_started(&f).await;
        // The next question begins: playback stops and the job ends.
        act(&f.c, Action::StartRecording);
        tokio::time::timeout(Duration::from_secs(5), job)
            .await
            .expect("the reply stopped")
            .unwrap();
        assert_eq!(
            f.speaker.calls(),
            vec!["speak alloy: Use a pickaxe.", "stop (ended a reply)"]
        );
    }

    #[tokio::test]
    async fn an_error_that_replaces_the_answer_stops_its_reply() {
        let f = build(
            Ok("q".into()),
            Reply::Answer,
            Setup {
                voice: Some("alloy"),
                endless_speech: true,
                ..Setup::default()
            },
        );
        let c = f.c.clone();
        let job = tokio::spawn(async move { c.finish_recording().await });
        reply_started(&f).await;
        // E.g. the keyboard hook failed, or the hotkey thread recovered from a panic.
        f.c.show_error("hook gone".into());
        tokio::time::timeout(Duration::from_secs(5), job)
            .await
            .expect("the reply stopped")
            .unwrap();
        assert_eq!(f.overlay.view().content, message("hook gone"));
        assert_eq!(
            f.speaker.calls(),
            vec!["speak alloy: Use a pickaxe.", "stop (ended a reply)"]
        );
    }

    #[tokio::test]
    async fn a_tap_that_hides_the_answer_stops_it_and_showing_it_again_stays_silent() {
        let f = build(
            Ok("q".into()),
            Reply::Answer,
            Setup {
                voice: Some("alloy"),
                endless_speech: true,
                ..Setup::default()
            },
        );
        let c = f.c.clone();
        let job = tokio::spawn(async move { c.finish_recording().await });
        reply_started(&f).await;
        let tap = || {
            act(&f.c, Action::StartRecording);
            act(
                &f.c,
                Action::Tap {
                    listening_shown: false,
                },
            );
        };
        tap();
        assert!(!f.overlay.view().visible);
        tokio::time::timeout(Duration::from_secs(5), job)
            .await
            .expect("the reply stopped")
            .unwrap();
        tap();
        assert!(f.overlay.view().visible, "shown again");
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(
            f.speaker.calls(),
            vec![
                "speak alloy: Use a pickaxe.",
                "stop (ended a reply)", // key-down of the tap that hides it
                "stop",                 // the tap hiding it
                "stop",                 // key-down of the tap that shows it again
            ],
            "not spoken again"
        );
    }

    #[tokio::test]
    async fn a_question_replaced_while_the_answerer_loads_is_never_asked() {
        let slot: Slot<dyn Answerer> = Slot::loading();
        let f = build(
            Ok("q".into()),
            Reply::Answer,
            Setup {
                answerer: Some(slot.clone()),
                ..Setup::default()
            },
        );
        let first = question_waiting_for(&f).await;
        let (_, second) = f.c.finish_job(Instant::now()).unwrap();
        slot.set(Ok(f.answerer.clone() as Arc<dyn Answerer>));
        let line = first.await.unwrap().line();
        assert_eq!(f.answerer.asked(), 0, "no API call for a dropped answer");
        assert!(
            line.contains("superseded by a newer question; not asked"),
            "{line}"
        );
        second.await;
        assert_eq!(f.answerer.asked(), 1);
        assert!(matches!(
            f.overlay.view().content,
            Some(Content::Answer { .. })
        ));
    }

    #[tokio::test]
    async fn a_hold_shows_download_progress() {
        let speech = Slot::loading();
        speech.set_progress(Some("Downloading speech model… 45%".into()));
        let f = build(
            Ok("q".into()),
            Reply::Answer,
            Setup {
                speech: Some(speech),
                ..Setup::default()
            },
        );
        act(&f.c, Action::StartRecording);
        act(&f.c, Action::ShowListening);
        assert_eq!(
            f.overlay.view().content,
            message("Downloading speech model… 45%")
        );
        assert_eq!(f.recorder.calls(), vec!["start", "cancel"]);
    }

    #[tokio::test]
    async fn a_hold_after_a_failed_load_retries_it() {
        // The first load fails (offline download), the retry works.
        let attempts = Arc::new(AtomicUsize::new(0));
        let speech = Slot::spawn("test-speech", {
            let attempts = Arc::clone(&attempts);
            move |_: &Slot<SpeechModel>| match attempts.fetch_add(1, Ordering::SeqCst) {
                0 => Err("Couldn't download the speech model: offline: dns".into()),
                _ => Ok(speech_model(Ok("q".into()))),
            }
        });
        assert!(speech.wait().await.is_err());
        let f = build(
            Ok("q".into()),
            Reply::Answer,
            Setup {
                speech: Some(speech.clone()),
                ..Setup::default()
            },
        );
        // This hold says what went wrong, and starts the load again.
        act(&f.c, Action::StartRecording);
        act(&f.c, Action::ShowListening);
        assert_eq!(
            f.overlay.view().content,
            message("Couldn't download the speech model: offline: dns")
        );
        assert!(f.c.finish_recording().await.is_none());
        assert!(speech.wait().await.is_ok());
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
        // The next hold is asked.
        act(&f.c, Action::StartRecording);
        act(&f.c, Action::ShowListening);
        assert_eq!(f.overlay.view().content, Some(Content::Listening));
        f.c.finish_recording().await;
        assert_eq!(f.answerer.asked(), 1);
    }

    #[tokio::test]
    async fn spoken_replies_follow_the_answer_and_any_press_stops_them() {
        let f = build(
            Ok("q".into()),
            Reply::Answer,
            Setup {
                voice: Some("alloy"),
                ..Setup::default()
            },
        );
        act(&f.c, Action::StartRecording);
        assert_eq!(f.speaker.calls(), vec!["stop"]);
        act(&f.c, Action::ShowListening);
        f.c.finish_recording().await;
        assert_eq!(
            f.speaker.calls(),
            vec!["stop", "speak alloy: Use a pickaxe."]
        );
        // A tap stops it too.
        act(&f.c, Action::StartRecording);
        assert_eq!(f.speaker.calls().last().unwrap(), "stop");

        // Errors are not spoken.
        let f = build(
            Ok("q".into()),
            Reply::Offline,
            Setup {
                voice: Some("alloy"),
                ..Setup::default()
            },
        );
        f.c.finish_recording().await;
        assert!(f.speaker.calls().is_empty());

        // Spoken replies off: nothing is spoken.
        let f = build(Ok("q".into()), Reply::Answer, Setup::default());
        f.c.finish_recording().await;
        assert!(f.speaker.calls().is_empty());
    }

    #[test]
    fn a_tap_cancels_its_recording_and_toggles_without_flashing_listening() {
        let (c, recorder, overlay) = controller(Ok("q".into()), Reply::Answer);
        let earlier = show_earlier_answer(&overlay);
        let renders_before = contents(&overlay).len();

        act(&c, Action::StartRecording);
        act(
            &c,
            Action::Tap {
                listening_shown: false,
            },
        );
        assert_eq!(recorder.calls(), vec!["start", "cancel"], "never stop()");
        let view = overlay.view();
        assert!(!view.visible, "the tap hid the answer");
        assert_eq!(view.content, Some(earlier));
        assert_eq!(
            contents(&overlay)[renders_before..],
            [message("earlier")],
            "only the toggle was drawn"
        );
    }

    #[test]
    fn a_raced_tap_takes_listening_down_and_toggles() {
        let (c, recorder, overlay) = controller(Ok("q".into()), Reply::Answer);
        let earlier = show_earlier_answer(&overlay);
        overlay.with(|m| m.toggle());
        assert!(!overlay.view().visible);

        act(&c, Action::StartRecording);
        act(&c, Action::ShowListening);
        assert_eq!(overlay.view().content, Some(Content::Listening));
        act(
            &c,
            Action::Tap {
                listening_shown: true,
            },
        );
        assert_eq!(recorder.calls(), vec!["start", "cancel"]);
        // Back to the earlier message, and the tap toggled it from hidden to shown.
        assert!(overlay.view().visible);
        assert_eq!(overlay.view().content, Some(earlier));
    }

    fn key(down: bool, at: Instant) -> HookEvent {
        HookEvent::Key { down, at }
    }

    /// Feeds `events` to `run` on its own thread and waits for it to drain them.
    fn run_events(c: Controller<FakeSurface>, events: Vec<HookEvent>) {
        let (tx, rx) = std::sync::mpsc::channel();
        for e in events {
            tx.send(e).unwrap();
        }
        drop(tx);
        let hold = HoldSetting::new(Duration::from_millis(300));
        std::thread::spawn(move || run(rx, hold, c)).join().unwrap();
    }

    #[tokio::test]
    async fn services_replaced_by_settings_are_used_from_the_next_question() {
        let f = build(
            Ok("q".into()),
            Reply::Answer,
            Setup {
                voice: Some("alloy"),
                ..Setup::default()
            },
        );
        // Another wiki database and other voice settings.
        let other = Arc::new(FakeAnswerer {
            reply: Reply::Offline,
            asked: AtomicUsize::new(0),
        });
        f.services
            .set_answerer(Slot::ready(other.clone() as Arc<dyn Answerer>));
        let new_speaker = Arc::new(FakeSpeaker::default());
        f.services
            .set_speaker(new_speaker.clone(), Some("marin".into()));
        f.c.finish_recording().await;
        assert_eq!((f.answerer.asked(), other.asked()), (0, 1));
        assert!(matches!(
            f.overlay.view().content,
            Some(Content::Error { message, .. }) if message == "Offline: couldn't reach Claude."
        ));

        // Spoken replies now come from the new speaker, in the new voice; turned off, none.
        f.services
            .set_answerer(Slot::ready(f.answerer.clone() as Arc<dyn Answerer>));
        f.c.finish_recording().await;
        assert_eq!(new_speaker.calls(), ["speak marin: Use a pickaxe."]);
        assert_eq!(
            f.speaker.calls(),
            ["stop"],
            "the old one was stopped, never used"
        );
        f.services.set_speaker(new_speaker.clone(), None);
        f.c.finish_recording().await;
        assert_eq!(new_speaker.calls().len(), 2, "a stop, no new reply");

        // A new microphone from the next press on.
        let mic = Arc::new(FakeRecorder::default());
        f.services.set_recorder(mic.clone());
        act(&f.c, Action::StartRecording);
        act(
            &f.c,
            Action::Tap {
                listening_shown: false,
            },
        );
        assert_eq!(mic.calls(), ["start", "cancel"]);
    }

    #[test]
    fn a_new_hold_threshold_applies_to_the_next_press() {
        let (c, recorder, overlay) = controller(Ok("q".into()), Reply::Answer);
        let t0 = Instant::now();
        let ms = |n| t0 + Duration::from_millis(n);
        let hold = HoldSetting::new(Duration::from_millis(300));
        let (tx, rx) = std::sync::mpsc::channel();
        let runner = std::thread::spawn({
            let hold = hold.clone();
            move || run(rx, hold, c)
        });
        hold.set(Duration::from_millis(1_000));
        // 600 ms: a hold at 300 ms, a tap at 1 s.
        tx.send(key(true, ms(0))).unwrap();
        tx.send(key(false, ms(600))).unwrap();
        drop(tx);
        runner.join().unwrap();
        assert_eq!(recorder.calls(), ["start", "cancel"], "a tap: never stop()");
        assert!(contents(&overlay).is_empty(), "no \"Listening…\"");
    }

    #[test]
    fn taps_never_produce_a_question() {
        let (c, recorder, overlay) = controller(Ok("q".into()), Reply::Answer);
        let t0 = Instant::now();
        let ms = |n| t0 + Duration::from_millis(n);
        let mut events = Vec::new();
        for (i, len) in [0, 30, 120, 250, 299].into_iter().enumerate() {
            let down = 1_000 * i as u64;
            events.push(key(true, ms(down)));
            if len >= 250 {
                events.push(key(true, ms(down + 250))); // first auto-repeat
            }
            events.push(key(false, ms(down + len)));
        }
        run_events(c, events);
        assert_eq!(
            recorder.calls(),
            ["start", "cancel"].repeat(5),
            "never stop()"
        );
        assert!(
            contents(&overlay).is_empty(),
            "no \"Listening…\", no question, and nothing to toggle"
        );
    }

    #[test]
    fn a_recording_that_reaches_30_s_is_discarded_and_never_sent() {
        let (c, recorder, overlay) = controller(Ok("q".into()), Reply::Answer);
        let t0 = Instant::now();
        let ms = |n| t0 + Duration::from_millis(n);
        run_events(
            c,
            vec![
                key(true, ms(0)),
                key(true, ms(30_500)), // still auto-repeating past the cap
                key(false, ms(31_000)),
                // The next press works normally: a tap hides the message.
                key(true, ms(32_000)),
                key(false, ms(32_100)),
            ],
        );
        assert_eq!(
            recorder.calls(),
            vec!["start", "cancel", "start", "cancel"],
            "never stop()"
        );
        assert_eq!(
            contents(&overlay),
            vec![
                Some(Content::Listening),
                message(TOO_LONG),
                message(TOO_LONG)
            ],
            "no question; the last render is the tap hiding the message"
        );
        assert!(!overlay.view().visible);
    }

    #[test]
    fn reset_mid_recording_discards_it_and_restores_the_overlay() {
        let (c, recorder, overlay) = controller(Ok("q".into()), Reply::Answer);
        let t0 = Instant::now();
        run_events(
            c,
            vec![
                key(true, t0),
                key(true, t0 + Duration::from_millis(400)), // auto-repeat past the threshold
                HookEvent::Reset, // e.g. Win+L: the key-up will never come
            ],
        );
        assert_eq!(recorder.calls(), vec!["start", "cancel"]);
        let view = overlay.view();
        assert_eq!(view.content, None);
        assert!(!view.visible);
    }

    #[test]
    fn reset_before_the_threshold_discards_the_recording_quietly() {
        let (c, recorder, overlay) = controller(Ok("q".into()), Reply::Answer);
        run_events(c, vec![key(true, Instant::now()), HookEvent::Reset]);
        assert_eq!(recorder.calls(), vec!["start", "cancel"]);
        assert!(contents(&overlay).is_empty());
    }

    #[test]
    fn a_press_dropped_by_the_hook_is_cancelled_and_never_asked() {
        // The hook lost the key-up of a press it swallowed and dropped it (`Reset`), then the
        // next press comes. Nothing may be stopped, transcribed or asked for the dropped press.
        let (c, recorder, overlay) = controller(Ok("q".into()), Reply::Answer);
        let t0 = Instant::now();
        let ms = |n| t0 + Duration::from_millis(n);
        run_events(
            c,
            vec![
                key(true, ms(0)),
                key(true, ms(500)), // held past the threshold: "Listening…"
                HookEvent::Reset,   // its key-up was lost
                key(true, ms(10_000)),
                key(false, ms(10_100)), // the next press is a tap
            ],
        );
        assert_eq!(
            recorder.calls(),
            vec!["start", "cancel", "start", "cancel"],
            "never stop()"
        );
        assert!(
            !contents(&overlay)
                .iter()
                .any(|c| matches!(c, Some(Content::Thinking { .. } | Content::Answer { .. }))),
            "nothing asked"
        );
        assert_eq!(overlay.view().content, None, "\"Listening…\" taken down");
    }

    #[test]
    fn hook_failure_is_shown() {
        let (c, _, overlay) = controller(Ok("q".into()), Reply::Answer);
        run_events(c, vec![HookEvent::Failed("hook gone".into())]);
        assert_eq!(overlay.view().content, message("hook gone"));
    }

    #[test]
    fn panic_cancels_the_recording_shows_an_error_and_keeps_going() {
        let (c, recorder, overlay) = controller(Ok("q".into()), Reply::Answer);
        *recorder.start.lock().unwrap() = Start::PanicsOnce;
        let t0 = Instant::now();
        let ms = |n| t0 + Duration::from_millis(n);
        run_events(
            c,
            vec![
                key(true, ms(0)), // start() panics
                // The loop restarted. The rest of that press is ignored: its auto-repeat is not
                // taken for a new press, so nothing records and nothing is asked.
                key(true, ms(400)),
                key(true, ms(433)),
                key(false, ms(2_000)),
                // A tap after the panic still toggles.
                key(true, ms(3_000)),
                key(false, ms(3_100)),
            ],
        );
        assert_eq!(recorder.calls(), vec!["start", "cancel", "start", "cancel"]);
        let view = overlay.view();
        assert_eq!(view.content, message("Internal error: boom"));
        assert!(!view.visible, "the tap hid the error");
    }
}
