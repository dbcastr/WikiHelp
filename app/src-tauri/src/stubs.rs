//! Stand-ins for the voice and answer crates, for `--demo`: the whole hold → "Listening…" →
//! release → question + answer flow runs with no microphone, no Whisper and no network.
//!
//! - `SilentRecorder` returns silence as long as the key was held.
//! - `CannedTranscriber` "hears" the canned questions in turn.
//! - `CannedAnswerer` answers them after a short delay, to show each kind of overlay content: a
//!   recipe with its gate, a "what next" answer that saves a stage ("Stage saved: …"), a guide
//!   too long for the overlay (cut with "…"), and an offline error.

use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use wikihelp_core::{
    Answer, Answerer, AudioClip, Error, QuestionKind, Recorder, Result, Stage, Transcriber,
    WHISPER_SAMPLE_RATE,
};

use crate::controller::{Services, SpeechModel};
use crate::services::NoSpeaker;
use crate::slot::Slot;

pub fn services() -> Services {
    let answerer: Arc<dyn Answerer> = Arc::new(CannedAnswerer {
        delay: Duration::from_millis(1_200),
        stage: Mutex::new(None),
    });
    Services {
        recorder: Arc::new(SilentRecorder::default()),
        speech: Slot::ready(Arc::new(SpeechModel {
            transcriber: Arc::new(CannedTranscriber::default()),
            backend: "stub".into(),
        })),
        answerer: Slot::ready(answerer),
        speaker: Arc::new(NoSpeaker),
        voice: None,
    }
}

const TERRA_BLADE: &str = "How do I craft the Terra Blade?";
const AFTER_SKELETRON: &str = "I just beat Skeletron, what should I do next?";
const WALL_OF_FLESH: &str = "How do I get ready for the Wall of Flesh?";
const BLIZZARD: &str = "Where do I find a Blizzard in a Bottle?";
const QUESTIONS: [&str; 4] = [TERRA_BLADE, AFTER_SKELETRON, WALL_OF_FLESH, BLIZZARD];

/// Longer than the default overlay (420 × 320 px at 16 px) can show.
const WALL_OF_FLESH_GUIDE: &str = "\
Build a long, flat bridge across the Underworld; the fight moves sideways over lava.
Bring a strong ranged or magic weapon such as the Phoenix Blaster, Minishark, Molten Fury, \
Water Bolt or Demon Scythe.
Wear the best armor you have (Molten armor is a good choice) and a Cobalt Shield against \
knockback.
Drink Ironskin, Regeneration, Swiftness and Archery potions before the fight, and keep \
Healing Potions on your hotbar.
Kill The Hungry when they get close, and keep moving away from the Wall along the bridge while \
you attack.
Summon it by dropping a Guide Voodoo Doll into lava in the Underworld while the Guide is alive.
Defeating it starts Hardmode, which brings new ores, enemies and biomes such as the Hallow, \
and makes the Corruption, Crimson and Hallow spread faster.";

#[derive(Default)]
pub struct SilentRecorder {
    started: Mutex<Option<Instant>>,
}

impl Recorder for SilentRecorder {
    fn start(&self) -> Result<()> {
        *self.started.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
        Ok(())
    }

    fn stop(&self) -> Result<AudioClip> {
        let started = self
            .started
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        let held = started.map_or(Duration::ZERO, |t| t.elapsed());
        let samples = (held.as_secs_f64() * f64::from(WHISPER_SAMPLE_RATE)) as usize;
        Ok(AudioClip {
            samples: vec![0.0; samples],
            sample_rate: WHISPER_SAMPLE_RATE,
        })
    }

    fn cancel(&self) {
        self.started
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
    }
}

#[derive(Default)]
pub struct CannedTranscriber {
    next: AtomicUsize,
}

impl Transcriber for CannedTranscriber {
    fn transcribe(&self, clip: &AudioClip) -> Result<String> {
        if clip.samples.is_empty() {
            return Ok(String::new());
        }
        let i = self.next.fetch_add(1, Ordering::Relaxed) % QUESTIONS.len();
        Ok(QUESTIONS[i].to_string())
    }
}

pub struct CannedAnswerer {
    delay: Duration,
    stage: Mutex<Option<Stage>>,
}

#[async_trait]
impl Answerer for CannedAnswerer {
    async fn ask(&self, question: &str) -> Result<Answer> {
        tokio::time::sleep(self.delay).await;
        let (text, kind, gate, stage) = match question {
            TERRA_BLADE => (
                "True Night's Edge, True Excalibur and Broken Hero Sword at a Mythril or \
                 Orichalcum Anvil.",
                QuestionKind::Recipe,
                Some("Hardmode, post-Plantera"),
                None,
            ),
            AFTER_SKELETRON => (
                "Explore the Dungeon for a Water Bolt, Muramasa and Cobalt Shield.\n\
                 Free the Mechanic and recruit the Clothier.\n\
                 Fight Queen Bee in the Underground Jungle.\n\
                 Dig a hellevator, build a long bridge in the Underworld, then fight the Wall \
                 of Flesh.",
                QuestionKind::WhatNext,
                None,
                Some("Pre-Hardmode, post-Skeletron"),
            ),
            WALL_OF_FLESH => (
                WALL_OF_FLESH_GUIDE,
                QuestionKind::Guide,
                Some("Pre-Hardmode"),
                None,
            ),
            _ => {
                return Err(Error::Offline("stub answerer: canned offline error".into()));
            }
        };
        let stage_update = stage.map(|label| Stage {
            label: label.to_string(),
        });
        if let Some(stage) = &stage_update {
            self.set_stage(Some(stage.clone()))?;
        }
        Ok(Answer {
            question: question.to_string(),
            text: text.to_string(),
            kind,
            gate: gate.map(str::to_string),
            found: true,
            sources: vec![],
            from_cache: false,
            stage_update,
        })
    }

    fn stage(&self) -> Option<Stage> {
        self.stage.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn set_stage(&self, stage: Option<Stage>) -> Result<()> {
        *self.stage.lock().unwrap_or_else(|e| e.into_inner()) = stage;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recorder_returns_silence_for_the_held_time_and_cancel_discards() {
        let r = SilentRecorder::default();
        assert!(r.stop().unwrap().samples.is_empty(), "stop without start");
        r.start().unwrap();
        std::thread::sleep(Duration::from_millis(20));
        let clip = r.stop().unwrap();
        assert_eq!(clip.sample_rate, WHISPER_SAMPLE_RATE);
        assert!(clip.duration_ms() >= 20);
        r.start().unwrap();
        r.cancel();
        assert!(r.stop().unwrap().samples.is_empty());
    }

    #[test]
    fn transcriber_cycles_and_hears_nothing_in_an_empty_clip() {
        let t = CannedTranscriber::default();
        let clip = AudioClip {
            samples: vec![0.0; 10],
            sample_rate: WHISPER_SAMPLE_RATE,
        };
        let heard: Vec<String> = (0..5).map(|_| t.transcribe(&clip).unwrap()).collect();
        assert_eq!(
            heard,
            [
                TERRA_BLADE,
                AFTER_SKELETRON,
                WALL_OF_FLESH,
                BLIZZARD,
                TERRA_BLADE
            ]
        );
        assert_eq!(t.transcribe(&AudioClip::default()).unwrap(), "");
    }

    #[tokio::test]
    async fn answerer_answers_canned_questions_and_fails_offline_otherwise() {
        let a = CannedAnswerer {
            delay: Duration::ZERO,
            stage: Mutex::new(None),
        };
        let answer = a.ask(TERRA_BLADE).await.unwrap();
        assert_eq!(answer.gate.as_deref(), Some("Hardmode, post-Plantera"));
        assert_eq!(answer.question, TERRA_BLADE);
        assert_eq!(answer.stage_update, None);
        assert!(matches!(a.ask(BLIZZARD).await, Err(Error::Offline(_))));

        let saved = Some(Stage {
            label: "Pre-Hardmode, post-Skeletron".into(),
        });
        assert_eq!(a.ask(AFTER_SKELETRON).await.unwrap().stage_update, saved);
        assert_eq!(a.stage(), saved, "the answerer saves the stage it reports");
        assert!(a.ask(WALL_OF_FLESH).await.unwrap().text.len() > 700);
    }
}
