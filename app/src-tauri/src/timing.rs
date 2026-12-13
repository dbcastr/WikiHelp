//! Step 14 timing: one console line per question, with the time from key release to the
//! transcript, to the answer and to the overlay showing it, whether the answer came from the
//! cache, and where Whisper ran.
//!
//! ```text
//! timing: key release -> transcript 412 ms -> answer 1650 ms (+1238) -> shown 1652 ms | cache miss | Whisper: GPU (AMD Radeon RX 6700 XT) | audio 2.4 s | "how do I craft a terra blade"
//! ```
//!
//! "shown" is when the answer was handed to the overlay window; the page draws it on its next
//! frame.

use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
pub struct Timing {
    /// Key release, or when a typed question (`--ask`) was asked.
    start: Instant,
    /// Where Whisper ran; `None` for a typed question.
    whisper: Option<String>,
    audio_ms: Option<u64>,
    transcript: Option<Duration>,
    answer: Option<Duration>,
    shown: Option<Duration>,
    cache_hit: Option<bool>,
    question: Option<String>,
    /// What happened besides (or instead of) an answer, e.g. "error: …".
    notes: Vec<String>,
}

impl Timing {
    /// A spoken question whose key came up at `released`.
    pub fn spoken(released: Instant, whisper: impl Into<String>) -> Self {
        Self::new(released, Some(whisper.into()))
    }

    /// A typed question (`--ask`), asked now.
    pub fn typed(asked: Instant) -> Self {
        Self::new(asked, None)
    }

    fn new(start: Instant, whisper: Option<String>) -> Self {
        Self {
            start,
            whisper,
            audio_ms: None,
            transcript: None,
            answer: None,
            shown: None,
            cache_hit: None,
            question: None,
            notes: Vec::new(),
        }
    }

    fn since_start(&self, at: Instant) -> Duration {
        at.saturating_duration_since(self.start)
    }

    pub fn audio(&mut self, ms: u64) {
        self.audio_ms = Some(ms);
    }

    pub fn transcript_ready(&mut self, at: Instant) {
        self.transcript = Some(self.since_start(at));
    }

    pub fn question(&mut self, question: &str) {
        self.question = Some(question.to_string());
    }

    /// The answerer returned at `at`; `cache_hit` is `None` when it failed.
    pub fn answer_ready(&mut self, at: Instant, cache_hit: Option<bool>) {
        self.answer = Some(self.since_start(at));
        self.cache_hit = cache_hit;
    }

    pub fn shown(&mut self, at: Instant) {
        self.shown = Some(self.since_start(at));
    }

    pub fn note(&mut self, note: impl Into<String>) {
        self.notes.push(note.into());
    }

    pub fn line(&self) -> String {
        let ms =
            |d: Option<Duration>| d.map_or("-".to_string(), |d| format!("{} ms", d.as_millis()));
        let step = |d: Option<Duration>, before: Option<Duration>| match (d, before) {
            (Some(d), Some(before)) => format!(
                "{} (+{})",
                ms(Some(d)),
                d.saturating_sub(before).as_millis()
            ),
            _ => ms(d),
        };
        let mut line = if self.whisper.is_some() {
            format!(
                "timing: key release -> transcript {} -> answer {} -> shown {}",
                ms(self.transcript),
                step(self.answer, self.transcript),
                ms(self.shown)
            )
        } else {
            format!(
                "timing: typed question -> answer {} -> shown {}",
                ms(self.answer),
                ms(self.shown)
            )
        };
        if let Some(hit) = self.cache_hit {
            line.push_str(if hit { " | cache hit" } else { " | cache miss" });
        }
        if let Some(whisper) = &self.whisper {
            line.push_str(&format!(" | Whisper: {whisper}"));
        }
        if let Some(audio) = self.audio_ms {
            line.push_str(&format!(" | audio {:.1} s", audio as f64 / 1000.0));
        }
        if let Some(question) = &self.question {
            line.push_str(&format!(" | {question:?}"));
        }
        for note in &self.notes {
            line.push_str(&format!(" | {note}"));
        }
        line
    }

    /// Prints the line to the console.
    pub fn log(&self) {
        eprintln!("{}", self.line());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    #[test]
    fn an_answered_spoken_question() {
        let t0 = Instant::now();
        let mut t = Timing::spoken(t0, "GPU (Test GPU)");
        t.audio(2_430);
        t.transcript_ready(t0 + ms(412));
        t.question("how do I craft a terra blade");
        t.answer_ready(t0 + ms(1_650), Some(false));
        t.shown(t0 + ms(1_652));
        assert_eq!(
            t.line(),
            "timing: key release -> transcript 412 ms -> answer 1650 ms (+1238) -> shown 1652 ms \
             | cache miss | Whisper: GPU (Test GPU) | audio 2.4 s | \"how do I craft a terra blade\""
        );
    }

    #[test]
    fn a_cache_hit_and_a_typed_question() {
        let t0 = Instant::now();
        let mut t = Timing::typed(t0);
        t.question("where is the dungeon");
        t.answer_ready(t0 + ms(9), Some(true));
        t.shown(t0 + ms(10));
        assert_eq!(
            t.line(),
            "timing: typed question -> answer 9 ms -> shown 10 ms | cache hit | \"where is the dungeon\""
        );
    }

    #[test]
    fn failures_say_what_was_shown_instead() {
        let t0 = Instant::now();
        let mut t = Timing::spoken(t0, "CPU");
        t.audio(800);
        t.transcript_ready(t0 + ms(300));
        t.note("nothing heard");
        t.shown(t0 + ms(301));
        assert_eq!(
            t.line(),
            "timing: key release -> transcript 300 ms -> answer - -> shown 301 ms | Whisper: CPU \
             | audio 0.8 s | nothing heard"
        );

        let mut t = Timing::spoken(t0, "CPU");
        t.transcript_ready(t0 + ms(300));
        t.question("q");
        t.answer_ready(t0 + ms(320), None);
        t.note("error: No Claude API key is set.");
        t.shown(t0 + ms(321));
        assert_eq!(
            t.line(),
            "timing: key release -> transcript 300 ms -> answer 320 ms (+20) -> shown 321 ms \
             | Whisper: CPU | \"q\" | error: No Claude API key is set."
        );
    }
}
