//! What the overlay shows, independent of the window that shows it.
//!
//! `OverlayModel` holds the content and visibility and decides how taps, recordings and results
//! change them. `Overlay` wraps a model with a `Surface` (the real window, or a fake in tests) and
//! pushes every change to it. Placement on screen is computed by `place`.

use std::sync::Mutex;

use serde::Serialize;
use wikihelp_core::{Corner, OverlaySettings};

/// One screenful of overlay content. Serialized to the web view as `{ "kind": ..., ... }`.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Content {
    /// The talk key is held and the microphone is recording.
    Listening,
    /// Recording finished; transcribing (no question yet) or waiting for the answer.
    Thinking { question: Option<String> },
    Answer {
        question: String,
        text: String,
        gate: Option<String>,
        /// Label of a stage this question saved ("Stage saved: …" line).
        stage: Option<String>,
    },
    Error {
        question: Option<String>,
        message: String,
    },
}

/// What `OverlayModel::update` did with new content.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Placed {
    /// On screen now.
    Shown,
    /// Kept behind "Listening…" (a press is in progress); shown only if that press is a tap.
    BehindListening,
    /// Dropped: a newer question has started.
    Stale,
}

/// What the web view renders. `seq` grows with every change so the page can ignore stale copies.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct View {
    pub seq: u64,
    pub visible: bool,
    pub content: Option<Content>,
}

#[derive(Debug, Default)]
pub struct OverlayModel {
    content: Option<Content>,
    visible: bool,
    /// What was on screen before "Listening…" replaced it, so a press that turns out to be a tap
    /// can put it back. `Some` exactly while listening.
    before_listening: Option<(Option<Content>, bool)>,
    /// Identifies the current question. Results for older questions are dropped.
    generation: u64,
    /// The last finished result (answer or error), shown again if a question is abandoned.
    settled: Option<Content>,
}

impl OverlayModel {
    #[cfg(test)]
    pub fn content(&self) -> Option<&Content> {
        self.content.as_ref()
    }

    pub fn visible(&self) -> bool {
        self.visible
    }

    /// `true` while the answer to question `generation` is on screen: no newer question, not
    /// hidden, not covered by "Listening…".
    pub fn shows(&self, generation: u64) -> bool {
        generation == self.generation
            && self.visible
            && self.before_listening.is_none()
            && matches!(self.content, Some(Content::Answer { .. }))
    }

    /// The key has been held past the threshold: show "Listening…".
    pub fn listening(&mut self) {
        if self.before_listening.is_none() {
            self.before_listening = Some((self.content.take(), self.visible));
        }
        self.content = Some(Content::Listening);
        self.visible = true;
    }

    /// The press was a tap after all: put back what was shown before "Listening…".
    pub fn cancel_listening(&mut self) {
        if let Some((content, visible)) = self.before_listening.take() {
            self.content = content;
            self.visible = visible;
        }
    }

    /// Recording finished: a new question begins. Returns its generation, to pass to `update`.
    pub fn start_question(&mut self) -> u64 {
        self.generation += 1;
        self.before_listening = None;
        self.content = Some(Content::Thinking { question: None });
        self.visible = true;
        self.generation
    }

    /// `true` while no newer question has started since `generation`.
    pub fn is_current(&self, generation: u64) -> bool {
        generation == self.generation
    }

    /// Shows progress or a result for question `generation`. Ignored (`Placed::Stale`) if a
    /// newer question has started since. Arriving while "Listening…" is up, it is kept for a
    /// possible tap to restore (`Placed::BehindListening`). New content always makes the overlay
    /// visible.
    pub fn update(&mut self, generation: u64, content: Content) -> Placed {
        if generation != self.generation {
            return Placed::Stale;
        }
        if matches!(content, Content::Answer { .. } | Content::Error { .. }) {
            self.settled = Some(content.clone());
        }
        match &mut self.before_listening {
            Some(saved) => {
                *saved = (Some(content), true);
                Placed::BehindListening
            }
            None => {
                self.content = Some(content);
                self.visible = true;
                Placed::Shown
            }
        }
    }

    /// Question `generation` was stopped on purpose (`Error::Cancelled`): drop its "…", put back
    /// the last finished result for a later tap, and hide. Ignored if a newer question started.
    pub fn abandon(&mut self, generation: u64) {
        if generation != self.generation {
            return;
        }
        let restored = (self.settled.clone(), false);
        match &mut self.before_listening {
            Some(saved) => *saved = restored,
            None => (self.content, self.visible) = restored,
        }
    }

    /// Shows a message that belongs to no question (e.g. the keyboard hook failed).
    pub fn show_error(&mut self, message: String) {
        let generation = self.start_question();
        self.update(
            generation,
            Content::Error {
                question: None,
                message,
            },
        );
    }

    /// A tap: hide the overlay, or show the last content again. Nothing to show, nothing happens.
    pub fn toggle(&mut self) {
        if self.before_listening.is_some() {
            return;
        }
        if self.visible {
            self.visible = false;
        } else if self.content.is_some() {
            self.visible = true;
        }
    }
}

/// The window the overlay is drawn in.
pub trait Surface: Send + Sync + 'static {
    /// Sends new content to the page. Called before `set_visible(true)`.
    fn render(&self, view: &View);
    /// Shows (without taking focus) or hides the window.
    fn set_visible(&self, visible: bool);
}

/// What the surface shows: the model, or a preview over it.
#[derive(Debug, Default)]
struct Shown {
    seq: u64,
    /// Sample content shown while the settings screen is open (see `Overlay::set_preview`).
    preview: Option<Content>,
    /// The content and visibility last pushed to the surface.
    content: Option<Content>,
    visible: bool,
}

/// An `OverlayModel` connected to a `Surface`.
///
/// While the settings screen is open, a preview (a sample question and answer) can be shown in
/// place of the model, so style and placement changes are visible. The preview never touches
/// the model: when it ends, the overlay is back to what it was (hidden, or the last answer).
/// Any real change (a press past the threshold, a question, a message) ends the preview at
/// once and shows the real overlay.
pub struct Overlay<S> {
    state: Mutex<(OverlayModel, Shown)>,
    surface: S,
}

impl<S: Surface> Overlay<S> {
    pub fn new(surface: S) -> Self {
        Self {
            state: Mutex::new((OverlayModel::default(), Shown::default())),
            surface,
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, (OverlayModel, Shown)> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Runs `f` on the model, then pushes any change to the surface.
    pub fn with<R>(&self, f: impl FnOnce(&mut OverlayModel) -> R) -> R {
        let mut guard = self.lock();
        let (model, shown) = &mut *guard;
        let (old_content, old_visible) = (model.content.clone(), model.visible);
        let result = f(model);
        if model.content != old_content || model.visible != old_visible {
            // Real activity takes over from a preview.
            shown.preview = None;
        }
        self.push(model, shown);
        result
    }

    /// Shows `preview` in place of the model (`Some`), or goes back to the model (`None`).
    pub fn set_preview(&self, preview: Option<Content>) {
        let mut guard = self.lock();
        let (model, shown) = &mut *guard;
        shown.preview = preview;
        self.push(model, shown);
    }

    /// Pushes what should be on screen, if it differs from what is.
    fn push(&self, model: &OverlayModel, shown: &mut Shown) {
        let (content, visible) = match &shown.preview {
            Some(preview) => (Some(preview.clone()), true),
            None => (model.content.clone(), model.visible),
        };
        if content == shown.content && visible == shown.visible {
            return;
        }
        shown.seq += 1;
        self.surface.render(&View {
            seq: shown.seq,
            visible,
            content: content.clone(),
        });
        if visible != shown.visible {
            self.surface.set_visible(visible);
        }
        shown.content = content;
        shown.visible = visible;
    }

    /// What is on screen, for a page that has just loaded.
    pub fn view(&self) -> View {
        let guard = self.lock();
        View {
            seq: guard.1.seq,
            visible: guard.1.visible,
            content: guard.1.content.clone(),
        }
    }

    #[cfg(test)]
    pub fn surface(&self) -> &S {
        &self.surface
    }
}

/// The sample shown while the settings screen is open: a question, a few lines of answer and
/// the "Stage saved" note, so every colour and the text size can be judged.
pub fn preview_sample() -> Content {
    Content::Answer {
        question: "I just beat Skeletron, what should I do next?".into(),
        text: "Explore the Dungeon for a Water Bolt, Muramasa and Cobalt Shield.\n\
               Free the Mechanic and recruit the Clothier.\n\
               Fight Queen Bee in the Underground Jungle."
            .into(),
        gate: None,
        stage: Some("Pre-Hardmode, post-Skeletron".into()),
    }
}

/// A rectangle in physical pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

/// Where the overlay window goes on a monitor (`monitor` in physical pixels, `scale` its DPI
/// scale). Settings are in logical pixels. The window is `width` × `max_height`; the page anchors
/// its panel to the window's top or bottom edge to match the corner, so the transparent rest of
/// the window is never seen.
pub fn place(settings: &OverlaySettings, monitor: Rect, scale: f64) -> Rect {
    let px = |logical: f64| (logical * scale).round();
    let width = px(f64::from(settings.width)).clamp(1.0, f64::from(monitor.width)) as u32;
    let height = px(f64::from(settings.max_height)).clamp(1.0, f64::from(monitor.height)) as u32;
    let margin_x = px(f64::from(settings.margin_x)) as i32;
    let margin_y = px(f64::from(settings.margin_y)) as i32;

    let left = monitor.x + margin_x;
    let right = monitor.x + monitor.width as i32 - width as i32 - margin_x;
    let top = monitor.y + margin_y;
    let bottom = monitor.y + monitor.height as i32 - height as i32 - margin_y;
    let (x, y) = match settings.corner {
        Corner::TopLeft => (left, top),
        Corner::TopRight => (right, top),
        Corner::BottomLeft => (left, bottom),
        Corner::BottomRight => (right, bottom),
    };
    Rect {
        x,
        y,
        width,
        height,
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// Records what the overlay pushed to the window.
    #[derive(Default)]
    pub struct FakeSurface {
        pub renders: Mutex<Vec<View>>,
        pub visibility: Mutex<Vec<bool>>,
    }

    impl Surface for FakeSurface {
        fn render(&self, view: &View) {
            self.renders.lock().unwrap().push(view.clone());
        }
        fn set_visible(&self, visible: bool) {
            self.visibility.lock().unwrap().push(visible);
        }
    }

    fn answer(q: &str) -> Content {
        Content::Answer {
            question: q.into(),
            text: format!("answer to {q}"),
            gate: None,
            stage: None,
        }
    }

    #[test]
    fn starts_hidden_and_a_tap_with_nothing_to_show_does_nothing() {
        let mut m = OverlayModel::default();
        assert!(!m.visible());
        m.toggle();
        assert!(!m.visible());
        assert_eq!(m.content(), None);
    }

    #[test]
    fn question_flow_and_tap_toggle() {
        let mut m = OverlayModel::default();
        m.listening();
        assert_eq!(m.content(), Some(&Content::Listening));
        assert!(m.visible());

        let g = m.start_question();
        assert_eq!(m.content(), Some(&Content::Thinking { question: None }));
        m.update(g, answer("q1"));
        assert_eq!(m.content(), Some(&answer("q1")));
        assert!(m.visible());

        m.toggle();
        assert!(!m.visible());
        assert_eq!(m.content(), Some(&answer("q1")), "hiding keeps the answer");
        m.toggle();
        assert!(m.visible());
    }

    #[test]
    fn tap_racing_the_threshold_restores_what_was_shown() {
        let mut m = OverlayModel::default();
        let g = m.start_question();
        m.update(g, answer("q1"));
        m.toggle(); // hidden

        m.listening();
        m.cancel_listening();
        assert_eq!(m.content(), Some(&answer("q1")));
        assert!(!m.visible());
        m.toggle();
        assert!(m.visible());
    }

    #[test]
    fn results_for_an_older_question_are_dropped() {
        let mut m = OverlayModel::default();
        let first = m.start_question();
        let second = m.start_question();
        assert!(!m.is_current(first));
        assert!(m.is_current(second));
        assert_eq!(m.update(first, answer("old")), Placed::Stale);
        assert_eq!(m.content(), Some(&Content::Thinking { question: None }));
        assert_eq!(m.update(second, answer("new")), Placed::Shown);
        assert_eq!(m.content(), Some(&answer("new")));
        assert!(m.shows(second));
        assert!(!m.shows(first));
        m.toggle();
        assert!(!m.shows(second), "hidden");
        m.toggle();
        m.listening();
        assert!(!m.shows(second), "covered by \"Listening…\"");
        m.cancel_listening();
        assert!(m.shows(second));
    }

    #[test]
    fn result_arriving_while_listening_does_not_cover_listening() {
        let mut m = OverlayModel::default();
        let g = m.start_question();
        m.listening(); // user starts the next question before the answer came back
        assert_eq!(m.update(g, answer("q1")), Placed::BehindListening);
        assert_eq!(m.content(), Some(&Content::Listening));
        // If the press was a tap after all, the answer that arrived meanwhile is shown.
        m.cancel_listening();
        assert_eq!(m.content(), Some(&answer("q1")));
        assert!(m.visible());
    }

    #[test]
    fn abandoned_question_hides_and_restores_the_last_result() {
        let mut m = OverlayModel::default();
        let first = m.start_question();
        m.update(first, answer("q1"));
        let second = m.start_question();
        m.update(
            second,
            Content::Thinking {
                question: Some("q2".into()),
            },
        );

        m.abandon(first); // stale: ignored
        assert!(m.visible());
        m.abandon(second);
        assert!(!m.visible());
        assert_eq!(m.content(), Some(&answer("q1")), "no \"…\" left behind");
        m.toggle();
        assert!(m.visible());

        // With nothing answered before, a tap afterwards shows nothing.
        let mut m = OverlayModel::default();
        let g = m.start_question();
        m.abandon(g);
        assert!(!m.visible());
        assert_eq!(m.content(), None);
        m.toggle();
        assert!(!m.visible());
    }

    #[test]
    fn abandon_while_listening_only_changes_what_a_tap_restores() {
        let mut m = OverlayModel::default();
        let g = m.start_question();
        m.listening();
        m.abandon(g);
        assert_eq!(m.content(), Some(&Content::Listening));
        m.cancel_listening();
        assert_eq!(m.content(), None);
        assert!(!m.visible());
    }

    #[test]
    fn new_result_shows_even_if_hidden_while_thinking() {
        let mut m = OverlayModel::default();
        let g = m.start_question();
        m.toggle();
        assert!(!m.visible());
        m.update(g, answer("q1"));
        assert!(m.visible());
    }

    #[test]
    fn overlay_pushes_changes_only() {
        let overlay = Overlay::new(FakeSurface::default());
        overlay.with(|m| m.toggle()); // nothing to show: no change
        assert!(overlay.surface().renders.lock().unwrap().is_empty());

        overlay.with(|m| m.listening());
        overlay.with(|m| m.listening()); // same content again: no change
        let g = overlay.with(|m| m.start_question());
        overlay.with(|m| m.update(g, answer("q1")));
        overlay.with(|m| m.toggle());

        let renders = overlay.surface().renders.lock().unwrap();
        let seqs: Vec<u64> = renders.iter().map(|v| v.seq).collect();
        assert_eq!(seqs, vec![1, 2, 3, 4]);
        assert_eq!(renders[0].content, Some(Content::Listening));
        assert!(!renders[3].visible);
        assert_eq!(
            *overlay.surface().visibility.lock().unwrap(),
            vec![true, false]
        );
        assert_eq!(overlay.view().seq, 4);
    }

    #[test]
    fn a_preview_shows_over_a_hidden_overlay_and_closing_it_hides_it_again() {
        let overlay = Overlay::new(FakeSurface::default());
        overlay.set_preview(Some(preview_sample()));
        assert_eq!(overlay.view().content, Some(preview_sample()));
        assert!(overlay.view().visible);
        overlay.set_preview(None);
        assert_eq!(overlay.view().content, None);
        assert!(!overlay.view().visible);
        assert_eq!(
            *overlay.surface().visibility.lock().unwrap(),
            vec![true, false]
        );
    }

    #[test]
    fn closing_the_preview_puts_back_the_last_answer_hidden_or_shown() {
        for hidden in [false, true] {
            let overlay = Overlay::new(FakeSurface::default());
            overlay.with(|m| {
                let g = m.start_question();
                m.update(g, answer("q1"));
                if hidden {
                    m.toggle();
                }
            });
            overlay.set_preview(Some(preview_sample()));
            assert_eq!(overlay.view().content, Some(preview_sample()));
            overlay.set_preview(None);
            let view = overlay.view();
            assert_eq!(view.content, Some(answer("q1")));
            assert_eq!(view.visible, !hidden);
            // A tap afterwards works on the real answer.
            overlay.with(|m| m.toggle());
            assert_eq!(overlay.view().visible, hidden);
        }
    }

    #[test]
    fn real_activity_ends_the_preview() {
        let overlay = Overlay::new(FakeSurface::default());
        overlay.set_preview(Some(preview_sample()));
        // A tap with nothing to show changes nothing: the preview stays.
        overlay.with(|m| m.toggle());
        assert_eq!(overlay.view().content, Some(preview_sample()));
        // A hold: "Listening…" replaces the preview, which doesn't come back.
        overlay.with(|m| m.listening());
        assert_eq!(overlay.view().content, Some(Content::Listening));
        overlay.with(|m| m.cancel_listening());
        assert_eq!(overlay.view().content, None);
        assert!(!overlay.view().visible);
        let seqs: Vec<u64> = overlay
            .surface()
            .renders
            .lock()
            .unwrap()
            .iter()
            .map(|v| v.seq)
            .collect();
        assert_eq!(seqs, vec![1, 2, 3], "every change pushed once, in order");
    }

    #[test]
    fn content_serializes_with_a_kind_tag() {
        let json = serde_json::to_value(Content::Thinking {
            question: Some("q".into()),
        })
        .unwrap();
        assert_eq!(
            json,
            serde_json::json!({"kind": "thinking", "question": "q"})
        );
        assert_eq!(
            serde_json::to_value(Content::Listening).unwrap(),
            serde_json::json!({"kind": "listening"})
        );
        let answer = Content::Answer {
            question: "q".into(),
            text: "t".into(),
            gate: None,
            stage: Some("Pre-Hardmode, post-Skeletron".into()),
        };
        assert_eq!(
            serde_json::to_value(answer).unwrap(),
            serde_json::json!({
                "kind": "answer",
                "question": "q",
                "text": "t",
                "gate": null,
                "stage": "Pre-Hardmode, post-Skeletron"
            })
        );
    }

    const MONITOR: Rect = Rect {
        x: 0,
        y: 0,
        width: 2560,
        height: 1440,
    };

    #[test]
    fn default_placement_is_bottom_left() {
        let s = OverlaySettings::default();
        let r = place(&s, MONITOR, 1.0);
        assert_eq!(
            r,
            Rect {
                x: 24,
                y: 1440 - 320 - 24,
                width: 420,
                height: 320
            }
        );
    }

    #[test]
    fn placement_scales_and_handles_every_corner() {
        let mut s = OverlaySettings {
            margin_x: 10,
            margin_y: 20,
            width: 400,
            max_height: 300,
            ..OverlaySettings::default()
        };
        // A second monitor to the left of the primary, at 150 %.
        let m = Rect {
            x: -1920,
            y: 0,
            width: 1920,
            height: 1080,
        };
        let expect = [
            (Corner::TopLeft, (-1920 + 15, 30)),
            (Corner::TopRight, (-600 - 15, 30)),
            (Corner::BottomLeft, (-1920 + 15, 1080 - 450 - 30)),
            (Corner::BottomRight, (-600 - 15, 1080 - 450 - 30)),
        ];
        for (corner, (x, y)) in expect {
            s.corner = corner;
            let r = place(&s, m, 1.5);
            assert_eq!(
                (r.x, r.y, r.width, r.height),
                (x, y, 600, 450),
                "{corner:?}"
            );
        }
    }

    #[test]
    fn placement_never_exceeds_the_monitor() {
        let s = OverlaySettings {
            width: 5000,
            max_height: 0,
            ..OverlaySettings::default()
        };
        let r = place(&s, MONITOR, 1.0);
        assert_eq!((r.width, r.height), (2560, 1));
    }
}
