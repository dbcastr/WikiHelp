// Renders the overlay from the backend's View (see app/src-tauri/src/overlay.rs):
//   { seq, visible, content: null | { kind: "listening" | "thinking" | "answer" | "error", ... } }
// The backend shows and hides the window itself; the page only draws the content.

const { invoke } = window.__TAURI__.core;
const { listen } = window.__TAURI__.event;

const panel = document.getElementById("panel");
const question = document.getElementById("question");
const text = document.getElementById("text");
const gate = document.getElementById("gate");
const stage = document.getElementById("stage");

const ELLIPSIS = "…";

let lastSeq = -1;
let lastView = null;

function setLine(el, value) {
  el.textContent = value ?? "";
  el.hidden = !value;
}

function render(view) {
  if (view.seq <= lastSeq) return; // an older copy arriving late
  lastSeq = view.seq;
  lastView = view;
  draw(view);
}

function draw(view) {
  const c = view.content;
  panel.hidden = !c;
  if (!c) return;

  switch (c.kind) {
    case "listening":
      setLine(question, null);
      setLine(text, "Listening…");
      setLine(gate, null);
      setLine(stage, null);
      break;
    case "thinking":
      setLine(question, c.question);
      setLine(text, "…");
      setLine(gate, null);
      setLine(stage, null);
      break;
    case "answer":
      setLine(question, c.question);
      setLine(text, c.text);
      setLine(gate, c.gate);
      setLine(stage, c.stage ? `Stage saved: ${c.stage}` : null);
      break;
    case "error":
      setLine(question, c.question);
      setLine(text, c.message);
      setLine(gate, null);
      setLine(stage, null);
      break;
  }
  fitToWindow();
}

// The window is as tall as the overlay may get (max_height). Content taller than that is cut
// and ends with a visible "…". The answer (or message) is what gets cut; the question, gate and
// stage lines stay whole. Only if the question alone leaves no room for the answer is it cut
// too, to half the height.
function fitToWindow() {
  if (panelFits()) return;
  const q = question.textContent;
  const t = text.textContent;
  if (cutToFit(text, t, panelFits)) return;
  const half = panel.clientHeight / 2;
  cutToFit(question, q, () => question.offsetHeight <= half);
  text.textContent = t;
  if (!panelFits()) cutToFit(text, t, panelFits);
}

function panelFits() {
  return panel.scrollHeight <= panel.clientHeight;
}

// Shortens `el` to the longest start of `full` that, followed by "…", passes `fits`, ending at a
// word boundary when one is near. Returns false if not even "…" alone fits.
function cutToFit(el, full, fits) {
  const chars = Array.from(full); // whole characters, never half a surrogate pair
  const show = (n) => {
    const kept = chars.slice(0, n).join("").trimEnd();
    // "…the Underworld…", but "…you attack. …" after a sentence or clause.
    const gap = /[\p{L}\p{N}]$/u.test(kept) || kept === "" ? "" : " ";
    el.textContent = kept + gap + ELLIPSIS;
  };
  show(0);
  if (!fits()) return false;
  // Largest n that fits; the whole text (n = length) is known not to.
  let lo = 0;
  let hi = chars.length - 1;
  while (lo < hi) {
    const mid = (lo + hi + 1) >> 1;
    show(mid);
    if (fits()) lo = mid;
    else hi = mid - 1;
  }
  // Cut inside a word: end at the start of that word instead, unless it is very long.
  let n = lo;
  if (n > 0 && /\S/.test(chars[n - 1]) && /\S/.test(chars[n] ?? " ")) {
    let start = n;
    while (start > 0 && /\S/.test(chars[start - 1])) start--;
    if (start > 0 && n - start <= 20) n = start;
  }
  show(n);
  return true;
}

function applyStyle(s) {
  const root = document.documentElement.style;
  root.setProperty("--font-family", s.font_family);
  root.setProperty("--font-size", `${s.font_size}px`);
  root.setProperty("--text-color", s.text_color);
  root.setProperty("--question-color", s.question_color);
  root.setProperty("--background-color", s.background_color);
  root.setProperty("--opacity", String(Math.min(1, Math.max(0, s.opacity))));
  document.body.dataset.corner = s.corner;
}

async function start() {
  // Listen first so no update is missed; `seq` drops whichever copy is older.
  await listen("overlay-view", (event) => render(event.payload));
  // The settings screen changed the look: redraw, since the cut depends on the font.
  await listen("overlay-style", (event) => {
    applyStyle(event.payload);
    if (lastView) draw(lastView);
  });
  const init = await invoke("overlay_init");
  applyStyle(init.style);
  render(init.view);
  // A different size (or display scaling) changes where the text has to be cut.
  window.addEventListener("resize", () => lastView && draw(lastView));
}

start().catch((e) => console.error("overlay init failed", e));
