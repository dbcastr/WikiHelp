//! Short follow-up memory and the answer cache (PLAN step 8).

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use wikihelp_core::{Answer, QuestionKind};

/// One question and its answer, remembered for follow-ups.
#[derive(Debug, Clone)]
pub(crate) struct Exchange {
    pub at: Instant,
    pub question: String,
    pub answer: String,
    pub kind: QuestionKind,
    /// What the exchange was about, usually page titles ("Hermes Boots"). Added to the
    /// retrieval query of a follow-up.
    pub topic: String,
    /// This was the answerer asking the player for their stage.
    pub stage_prompt: bool,
}

/// The last few exchanges, each forgotten `window` after it happened.
pub(crate) struct Memory {
    turns: usize,
    window: Duration,
    exchanges: VecDeque<Exchange>,
}

impl Memory {
    pub fn new(turns: usize, window: Duration) -> Self {
        Self {
            turns,
            window,
            exchanges: VecDeque::new(),
        }
    }

    /// Forgets exchanges older than the window.
    pub fn prune(&mut self, now: Instant) {
        let window = self.window;
        self.exchanges
            .retain(|e| now.saturating_duration_since(e.at) < window);
    }

    pub fn push(&mut self, exchange: Exchange) {
        if self.turns == 0 {
            return;
        }
        self.exchanges.push_back(exchange);
        while self.exchanges.len() > self.turns {
            self.exchanges.pop_front();
        }
    }

    /// Remembered exchanges, oldest first.
    pub fn recent(&self) -> Vec<Exchange> {
        self.exchanges.iter().cloned().collect()
    }

    pub fn clear(&mut self) {
        self.exchanges.clear();
    }
}

/// A cached answer and the topic to remember when it is served again.
#[derive(Debug, Clone)]
pub(crate) struct Cached {
    pub answer: Answer,
    pub topic: String,
}

/// Least-recently-used cache of answers to standalone questions.
pub(crate) struct AnswerCache {
    capacity: usize,
    entries: VecDeque<(String, Cached)>,
}

impl AnswerCache {
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity,
            entries: VecDeque::new(),
        }
    }

    pub fn get(&mut self, key: &str) -> Option<Cached> {
        let i = self.entries.iter().position(|(k, _)| k == key)?;
        let entry = self.entries.remove(i)?;
        let value = entry.1.clone();
        self.entries.push_back(entry);
        Some(value)
    }

    pub fn put(&mut self, key: String, value: Cached) {
        if self.capacity == 0 {
            return;
        }
        if let Some(i) = self.entries.iter().position(|(k, _)| *k == key) {
            self.entries.remove(i);
        }
        self.entries.push_back((key, value));
        while self.entries.len() > self.capacity {
            self.entries.pop_front();
        }
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn clear(&mut self) {
        self.entries.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn exchange(at: Instant, q: &str) -> Exchange {
        Exchange {
            at,
            question: q.into(),
            answer: "a".into(),
            kind: QuestionKind::Fact,
            topic: String::new(),
            stage_prompt: false,
        }
    }

    fn cached(text: &str) -> Cached {
        Cached {
            answer: Answer {
                question: text.into(),
                text: text.into(),
                kind: QuestionKind::Fact,
                gate: None,
                found: true,
                sources: vec![],
                from_cache: false,
                stage_update: None,
            },
            topic: String::new(),
        }
    }

    #[test]
    fn memory_keeps_last_turns_within_window() {
        let t0 = Instant::now();
        let mut m = Memory::new(2, Duration::from_secs(300));
        m.push(exchange(t0, "one"));
        m.push(exchange(t0 + Duration::from_secs(10), "two"));
        m.push(exchange(t0 + Duration::from_secs(20), "three"));
        let qs: Vec<_> = m.recent().into_iter().map(|e| e.question).collect();
        assert_eq!(qs, ["two", "three"]);

        m.prune(t0 + Duration::from_secs(315));
        let qs: Vec<_> = m.recent().into_iter().map(|e| e.question).collect();
        assert_eq!(qs, ["three"]);

        m.prune(t0 + Duration::from_secs(400));
        assert!(m.recent().is_empty());
    }

    #[test]
    fn cache_evicts_least_recently_used() {
        let mut c = AnswerCache::new(20);
        for i in 0..20 {
            c.put(format!("q{i}"), cached(&format!("a{i}")));
        }
        // Touch q0 so q1 becomes the oldest.
        assert_eq!(c.get("q0").unwrap().answer.text, "a0");
        c.put("q20".into(), cached("a20"));
        assert_eq!(c.len(), 20);
        assert!(c.get("q1").is_none());
        assert!(c.get("q0").is_some());
        assert!(c.get("q20").is_some());

        c.put("q20".into(), cached("new"));
        assert_eq!(c.len(), 20);
        assert_eq!(c.get("q20").unwrap().answer.text, "new");
    }
}
