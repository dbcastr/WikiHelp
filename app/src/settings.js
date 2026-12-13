// The settings window (backend: app/src-tauri/src/commands.rs).
//
// Every change applies at once: the whole settings object goes to `settings_set` with a growing
// sequence number, and the backend drops a change that arrives after a newer one. Sliders and
// text fields send at most every few hundred milliseconds while they move; the backend saves
// settings.json a moment after the last change. API keys have their own commands, and only
// their masked form ever comes back to this page.

const { invoke } = window.__TAURI__.core;

const $ = (id) => document.getElementById(id);

/** settings_get: lists, limits, flags and key status. */
let view = null;
/** The settings as last sent or received. */
let settings = null;
/** Sequence number of the last change sent. */
let seq = 0;
/** Speech models offered (null until known: finding the GPU can take a few seconds). */
let models = null;
/** Microphone names (null until listed). */
let microphones = null;
let microphoneError = null;
/** The latest settings_status. */
let status = null;

// ---------------------------------------------------------------------------------------------
// Sending changes

/** A change made but not sent yet (see `change`). */
let pending = null;

/** Applies `update` to the settings and sends them: now, or within `wait` ms (a slider that
 *  keeps moving sends at most once per `wait`, always ending with its last value). */
function change(update, wait = 0) {
  update(settings);
  if (wait === 0) {
    clearTimeout(pending);
    pending = null;
    send();
  } else if (pending === null) {
    pending = setTimeout(() => {
      pending = null;
      send();
    }, wait);
  }
}

/** Sends a change that is still waiting, now. */
function sendPending() {
  if (pending === null) return;
  clearTimeout(pending);
  pending = null;
  send();
}

async function send() {
  const mine = ++seq;
  try {
    const reply = await invoke("settings_set", { seq: mine, settings });
    // A newer change is on its way, or already applied: its reply will say what's in use.
    if (reply.seq !== mine || mine !== seq) return;
    // A change made since is waiting to be sent, in `settings`: taking the reply now would
    // drop it. Its own reply comes soon.
    if (pending !== null) return;
    settings = reply.settings;
    if (reply.refused.length) talkKeyMessage(reply.refused.join(" "), "error");
    render();
  } catch (e) {
    problem(`Couldn't apply the change: ${e}`);
  }
}

function problem(text) {
  const el = $("save-error");
  el.textContent = text;
  el.hidden = !text;
}

// ---------------------------------------------------------------------------------------------
// Sections

function showSection(id) {
  stopCapture();
  for (const section of document.querySelectorAll("main > section")) {
    section.hidden = section.id !== id;
  }
  for (const button of document.querySelectorAll(".sidebar button")) {
    if (button.dataset.section === id) button.setAttribute("aria-current", "page");
    else button.removeAttribute("aria-current");
  }
  // A microphone plugged in since the window opened shows up.
  if (id === "voice") loadMicrophones();
}

// ---------------------------------------------------------------------------------------------
// Rendering: every control from `settings`. A text field or slider the user is working in is
// left alone.

function isBusy(el) {
  return el === document.activeElement && ["text", "number", "range", "color"].includes(el.type);
}

function setValue(el, value) {
  if (!isBusy(el)) el.value = value;
}

function setOptions(select, options, selected) {
  select.replaceChildren(
    ...options.map(([value, label]) => {
      const option = document.createElement("option");
      option.value = value;
      option.textContent = label;
      return option;
    }),
  );
  select.value = selected;
}

function render() {
  renderTalk();
  renderOverlay();
  renderVoice();
  renderWiki();
}

function renderTalk() {
  const key = $("talk-key");
  if (!capturing) {
    key.textContent = keyLabel(settings.hotkey);
    key.title = settings.hotkey;
  }
  const hold = $("hold");
  hold.min = view.limits.hold_ms[0];
  hold.max = view.limits.hold_ms[1];
  setValue(hold, settings.hold_threshold_ms);
  $("hold-value").textContent = `${settings.hold_threshold_ms} ms`;
}

function renderOverlay() {
  const o = settings.overlay;
  const l = view.limits;
  $("corner").value = o.corner;
  for (const [id, value] of [
    ["margin-x", o.margin_x],
    ["margin-y", o.margin_y],
  ]) {
    const el = $(id);
    el.min = l.margin[0];
    el.max = l.margin[1];
    setValue(el, value);
  }
  range("width", o.width, l.width, `${o.width} px`);
  range("max-height", o.max_height, l.max_height, `${o.max_height} px`);
  range("opacity", Math.round(o.opacity * 100), [0, 100], `${Math.round(o.opacity * 100)} %`);
  range("font-size", o.font_size, l.font_size, `${o.font_size} px`);
  setValue($("font-family"), o.font_family);
  for (const box of document.querySelectorAll(".color")) {
    const value = o[box.dataset.color];
    const [picker, text] = box.querySelectorAll("input");
    // Either one in use (typing, or the picker open): it keeps the other up to date itself.
    if (isBusy(text) || isBusy(picker)) continue;
    text.value = value;
    text.classList.remove("invalid");
    picker.value = toHex(value);
  }
}

function range(id, value, [min, max], label) {
  const el = $(id);
  el.min = min;
  el.max = max;
  setValue(el, value);
  $(`${id}-value`).textContent = label;
}

function renderVoice() {
  const v = settings.voice;
  const off = !v.enabled;
  const piper = v.engine === "piper";
  $("voice-enabled").checked = v.enabled;
  for (const radio of document.querySelectorAll('input[name="engine"]')) {
    radio.checked = radio.value === v.engine;
    radio.disabled = off;
  }

  const openai = view.openai_voices.map((name) => [name, name]);
  if (!view.openai_voices.includes(v.voice)) openai.push([v.voice, `${v.voice} (unknown)`]);
  setOptions($("openai-voice"), openai, v.voice);
  $("openai-voice").disabled = off || piper;

  const chosen = v.piper_voice ?? view.default_piper_voice;
  const pipers = view.piper_voices.map((p) => [
    p.name,
    `${p.description}${p.installed ? "" : " (not downloaded)"}`,
  ]);
  if (!view.piper_voices.some((p) => p.name === chosen)) pipers.push([chosen, `${chosen} (unknown)`]);
  setOptions($("piper-voice"), pipers, chosen);
  $("piper-voice").disabled = off || (!piper && !v.fallback_to_piper);

  $("fallback").checked = v.fallback_to_piper;
  $("fallback").disabled = off || piper;

  const tts = view.flags.tts;
  const note = $("tts-note");
  note.hidden = !tts;
  note.textContent = tts ? TTS_NOTES[tts] : "";

  // Speech recognition.
  const current = settings.whisper.model;
  const offered = models ?? [current];
  const options = offered.map((m) => [m, MODEL_LABELS[m] ?? m]);
  if (!offered.includes(current)) options.push([current, `${current} (needs a GPU)`]);
  setOptions($("model"), options, current);
  $("model").disabled = models === null;
  $("model-hint").textContent =
    models === null
      ? "Checking for a GPU…"
      : models.includes("small.en")
        ? "small.en is more accurate and runs on your GPU."
        : "small.en is offered when a GPU is found.";
  $("force-cpu").checked = settings.whisper.force_cpu;

  // Microphone.
  const mics = [["", "System default"], ...(microphones ?? []).map((n) => [n, n])];
  const mic = settings.microphone ?? "";
  if (mic && microphones && !microphones.includes(mic)) mics.push([mic, `${mic} (not connected)`]);
  if (mic && !microphones) mics.push([mic, mic]);
  setOptions($("microphone"), mics, mic);
}

const TTS_NOTES = {
  openai:
    "This run was started with --tts openai: spoken replies are on, with OpenAI only (no Piper " +
    "fallback), whatever is set here. The voice you pick still applies; everything is saved for " +
    "the next start.",
  piper:
    "This run was started with --tts piper: spoken replies are on, with Piper, whatever is set " +
    "here. The Piper voice you pick still applies; everything is saved for the next start.",
  off:
    "This run was started with --tts off: spoken replies are off whatever is set here. Changes " +
    "are saved for the next start.",
};

const MODEL_LABELS = {
  "base.en": "base.en (fast, fine on the CPU)",
  "small.en": "small.en (more accurate, needs a GPU)",
};

function renderWiki() {
  const dataDir = view.flags.data_dir;
  const note = $("data-dir-note");
  note.hidden = !dataDir;
  if (dataDir) {
    note.textContent =
      `This run uses the database in the folder given with --data-dir (${dataDir}). ` +
      "A database chosen here is saved, and used when WikiHelp starts without --data-dir" +
      (settings.database_path ? `: ${settings.database_path}` : ".");
  }
  const path = status?.database_path ?? settings.database_path ?? view.default_database ?? "";
  const isDefault = !dataDir && !settings.database_path;
  $("database-path").textContent = path + (isDefault && path ? "  (default)" : "");
  // While setup builds the database, its path stays as it is.
  const building = !!status?.building;
  $("database-building").hidden = !building;
  $("database-default").disabled = building || !settings.database_path;
  $("database-choose").disabled = building || view.flags.demo;
}

// ---------------------------------------------------------------------------------------------
// Status, polled while the window is open

let polling = false;

async function poll() {
  if (polling || document.hidden) return;
  polling = true;
  try {
    status = await invoke("settings_status");
    tone($("speech-line"), status.speech);
    $("gpu-crash").hidden = !status.gpu_crash;
    tone($("database-line"), status.database);
    tone($("microphone-line"), status.microphone);
    const notes = $("voice-notes");
    notes.replaceChildren(
      ...status.voice.map((line) => {
        const li = document.createElement("li");
        tone(li, line);
        return li;
      }),
    );
    const stage = $("stage");
    stage.textContent = status.stage ?? "No stage saved.";
    stage.classList.toggle("none", !status.stage);
    $("stage-reset").disabled = !status.stage;
    updateKeyChecks(status.key_checks);
    if (status.save_error) problem(`Couldn't save the settings: ${status.save_error}`);
    else if ($("save-error").textContent.startsWith("Couldn't save")) problem("");
    renderWiki();
  } catch (e) {
    console.error("status", e);
  } finally {
    polling = false;
  }
}

async function loadModels() {
  try {
    models = await invoke("settings_models");
  } catch (e) {
    models = [settings.whisper.model];
    console.error("models", e);
  }
  renderVoice();
}

async function loadMicrophones() {
  try {
    const listed = await invoke("settings_microphones");
    microphones = listed.names;
    microphoneError = listed.error;
  } catch (e) {
    microphones = [];
    microphoneError = String(e);
  }
  renderVoice();
  if (microphoneError) tone($("microphone-line"), { tone: "error", text: microphoneError });
}

// ---------------------------------------------------------------------------------------------
// Talk key: "Change…", then press a key. Esc cancels; modifier keys alone are refused.

let capturing = false;

function startCapture() {
  capturing = true;
  const key = $("talk-key");
  key.textContent = "Press a key…";
  key.classList.add("capturing");
  $("talk-key-change").textContent = "Cancel";
  talkKeyMessage("Esc cancels.");
}

function stopCapture() {
  if (!capturing) return;
  capturing = false;
  $("talk-key").classList.remove("capturing");
  $("talk-key-change").textContent = "Change…";
  talkKeyMessage("");
  renderTalk();
}

function talkKeyMessage(text, kind) {
  const el = $("talk-key-message");
  el.textContent = text;
  el.className = kind ? `hint tone-${kind}` : "hint";
}

const MODIFIER = /^(Shift|Control|Alt|Meta|OS)(Left|Right)$/;

function onCaptureKey(event) {
  if (!capturing) return;
  event.preventDefault();
  event.stopPropagation();
  if (event.repeat) return;
  if (event.code === "Escape") {
    stopCapture();
    return;
  }
  if (MODIFIER.test(event.code)) {
    talkKeyMessage("Shift, Ctrl, Alt and the Windows key can't be the talk key on their own.", "error");
    return;
  }
  if (!view.talk_keys.includes(event.code)) {
    talkKeyMessage(`${keyLabel(event.code) || "That key"} can't be the talk key. Try another.`, "error");
    return;
  }
  stopCapture();
  change((s) => (s.hotkey = event.code));
  talkKeyMessage(`The talk key is now ${keyLabel(event.code)}.`, "ok");
}

// ---------------------------------------------------------------------------------------------
// Colours: a picker and a text field (any CSS colour) for each.

const canvas = document.createElement("canvas").getContext("2d");

/** "#rrggbb" for a CSS colour, for the picker (which takes no other form). */
function toHex(css) {
  canvas.fillStyle = "#000000";
  canvas.fillStyle = css;
  const value = canvas.fillStyle;
  if (/^#[0-9a-f]{6}$/i.test(value)) return value;
  const m = value.match(/rgba?\((\d+),\s*(\d+),\s*(\d+)/);
  if (!m) return "#000000";
  return `#${m
    .slice(1, 4)
    .map((n) => Number(n).toString(16).padStart(2, "0"))
    .join("")}`;
}

// ---------------------------------------------------------------------------------------------
// API keys

const keyModes = {}; // provider -> "view" | "edit" | "confirm"
const keyStatus = {}; // provider -> KeyStatus from the backend
const keyCards = {}; // provider -> elements

function buildKeyCard(card) {
  const provider = card.dataset.provider;
  const el = (tag, props = {}, ...children) => {
    const node = Object.assign(document.createElement(tag), props);
    node.append(...children);
    return node;
  };
  const source = el("p", { className: "source" });
  const replace = el("button", { type: "button", textContent: "Replace" });
  const remove = el("button", { type: "button", textContent: "Remove" });
  const actions = el("div", { className: "inline" }, replace, remove);
  const yes = el("button", { type: "button", className: "primary", textContent: "Remove" });
  const no = el("button", { type: "button", textContent: "Keep it" });
  const confirm = el("div", { className: "inline" }, el("span", { textContent: "Remove the saved key?" }), yes, no);
  const input = el("input", {
    type: "password",
    placeholder: "Paste your key here",
    autocomplete: "off",
    spellcheck: false,
  });
  input.setAttribute("aria-label", `${card.querySelector("h2").textContent} API key`);
  const save = el("button", { type: "button", className: "primary", textContent: "Save" });
  const cancel = el("button", { type: "button", textContent: "Cancel" });
  const entry = el("div", { className: "inline" }, input, save, cancel);
  const message = el("p", { className: "line" });
  card.append(source, actions, confirm, entry, message);
  keyCards[provider] = { source, actions, confirm, entry, input, save, cancel, message, remove, replace };
  keyModes[provider] = "view";

  replace.addEventListener("click", () => {
    keyModes[provider] = "edit";
    keyMessage(provider, null);
    renderKey(provider);
    input.focus();
  });
  remove.addEventListener("click", () => {
    keyModes[provider] = "confirm";
    renderKey(provider);
  });
  no.addEventListener("click", () => {
    keyModes[provider] = "view";
    renderKey(provider);
  });
  yes.addEventListener("click", () => removeKey(provider));
  cancel.addEventListener("click", () => {
    keyModes[provider] = "view";
    input.value = "";
    keyMessage(provider, null);
    renderKey(provider);
  });
  save.addEventListener("click", () => saveKey(provider));
  input.addEventListener("keydown", (e) => {
    if (e.key === "Enter") saveKey(provider);
  });
}

/** Mark changes from the status poll (a key saved offline, checked in the background). */
function updateKeyChecks(checks) {
  for (const check of checks) {
    const s = keyStatus[check.provider];
    if (!s) continue;
    const mark = s.source === "saved" ? check.mark : null;
    if (s.mark === mark && s.checking === check.checking) continue;
    s.mark = mark;
    s.checking = check.checking;
    renderKey(check.provider);
  }
}

function renderKey(provider) {
  const c = keyCards[provider];
  const s = keyStatus[provider];
  if (!s) {
    c.source.textContent = "Not available with --demo.";
    for (const part of [c.actions, c.confirm, c.entry]) part.hidden = true;
    return;
  }
  const saved = s.source === "saved";
  const mode = saved ? keyModes[provider] : "edit";
  c.source.replaceChildren();
  if (saved) {
    const masked = Object.assign(document.createElement("span"), {
      className: "masked",
      textContent: s.masked,
    });
    c.source.append("Saved: ", masked);
    const note = keyMarkNote(s);
    if (note) c.source.append(Object.assign(document.createElement("span"), { className: `tone-${note.tone}`, textContent: note.text }));
  } else if (s.source === "environment") {
    c.source.textContent = `Using ${s.env_var} from the environment.`;
  } else {
    c.source.textContent = "No key saved.";
  }
  if (s.error) {
    const error = Object.assign(document.createElement("span"), {
      className: "tone-error",
      textContent: ` ${s.error}`,
    });
    c.source.append(error);
  }
  c.actions.hidden = !(saved && mode === "view");
  c.confirm.hidden = !(saved && mode === "confirm");
  c.entry.hidden = mode !== "edit";
  c.cancel.hidden = !saved;
}

function keyMessage(provider, text, kind) {
  tone(keyCards[provider].message, text ? { text, tone: kind } : null);
}

async function saveKey(provider) {
  const c = keyCards[provider];
  if (c.save.disabled) return;
  c.save.disabled = c.input.disabled = true;
  keyMessage(provider, "Checking…", "busy");
  try {
    const reply = await invoke("key_save", { provider, key: c.input.value });
    keyStatus[provider] = reply.status;
    keyMessage(provider, reply.message, reply.tone);
    if (reply.tone !== "error") {
      c.input.value = "";
      keyModes[provider] = "view";
    }
  } catch (e) {
    keyMessage(provider, String(e), "error");
  } finally {
    c.save.disabled = c.input.disabled = false;
    renderKey(provider);
  }
}

async function removeKey(provider) {
  try {
    const reply = await invoke("key_remove", { provider });
    keyStatus[provider] = reply.status;
    keyMessage(provider, reply.message, reply.tone);
  } catch (e) {
    keyMessage(provider, String(e), "error");
  }
  keyModes[provider] = "view";
  renderKey(provider);
}

// ---------------------------------------------------------------------------------------------
// Wiring

function bind() {
  for (const button of document.querySelectorAll(".sidebar button")) {
    button.addEventListener("click", () => showSection(button.dataset.section));
  }

  // Talk.
  $("talk-key-change").addEventListener("click", () => (capturing ? stopCapture() : startCapture()));
  document.addEventListener("keydown", onCaptureKey, true);
  slider("hold", (s, v) => (s.hold_threshold_ms = v), (v) => `${v} ms`);

  // Overlay.
  $("corner").addEventListener("change", (e) => change((s) => (s.overlay.corner = e.target.value)));
  for (const [id, field] of [
    ["margin-x", "margin_x"],
    ["margin-y", "margin_y"],
  ]) {
    const el = $(id);
    const set = (wait) => {
      const value = Number.parseInt(el.value, 10);
      if (Number.isFinite(value)) change((s) => (s.overlay[field] = value), wait);
    };
    el.addEventListener("input", () => set(300));
    el.addEventListener("change", () => set(0));
  }
  slider("width", (s, v) => (s.overlay.width = v), (v) => `${v} px`);
  slider("max-height", (s, v) => (s.overlay.max_height = v), (v) => `${v} px`);
  slider("opacity", (s, v) => (s.overlay.opacity = v / 100), (v) => `${v} %`);
  slider("font-size", (s, v) => (s.overlay.font_size = v), (v) => `${v} px`);
  const font = $("font-family");
  font.addEventListener("input", () => {
    if (font.value.trim()) change((s) => (s.overlay.font_family = font.value), 300);
  });
  font.addEventListener("change", () => {
    if (font.value.trim()) change((s) => (s.overlay.font_family = font.value));
    else renderOverlay();
  });
  for (const box of document.querySelectorAll(".color")) {
    const field = box.dataset.color;
    const [picker, text] = box.querySelectorAll("input");
    const isColour = () => text.value.trim() !== "" && CSS.supports("color", text.value.trim());
    // While the picker moves or the text is typed, changes go out every so often; the final
    // colour (picker closed, Enter or leaving the field) goes out at once.
    picker.addEventListener("input", () => {
      text.value = picker.value;
      text.classList.remove("invalid");
      change((s) => (s.overlay[field] = picker.value), 50);
    });
    picker.addEventListener("change", () => {
      text.value = picker.value;
      change((s) => (s.overlay[field] = picker.value));
    });
    text.addEventListener("input", () => {
      text.classList.toggle("invalid", !isColour());
      if (isColour()) {
        picker.value = toHex(text.value.trim());
        change((s) => (s.overlay[field] = text.value.trim()), 300);
      }
    });
    text.addEventListener("change", () => {
      if (isColour()) change((s) => (s.overlay[field] = text.value.trim()));
    });
    // Leaving a field that isn't a colour puts back the colour in use.
    text.addEventListener("blur", () => renderOverlay());
  }

  // Voice.
  $("voice-enabled").addEventListener("change", (e) => change((s) => (s.voice.enabled = e.target.checked)));
  for (const radio of document.querySelectorAll('input[name="engine"]')) {
    radio.addEventListener("change", () => change((s) => (s.voice.engine = radio.value)));
  }
  $("openai-voice").addEventListener("change", (e) => change((s) => (s.voice.voice = e.target.value)));
  $("piper-voice").addEventListener("change", (e) => change((s) => (s.voice.piper_voice = e.target.value)));
  $("fallback").addEventListener("change", (e) => change((s) => (s.voice.fallback_to_piper = e.target.checked)));
  $("model").addEventListener("change", (e) => change((s) => (s.whisper.model = e.target.value)));
  $("force-cpu").addEventListener("change", (e) => change((s) => (s.whisper.force_cpu = e.target.checked)));
  $("gpu-try").addEventListener("click", async () => {
    $("gpu-try").disabled = true;
    try {
      await invoke("settings_try_gpu");
    } catch (e) {
      problem(String(e));
    }
    $("gpu-try").disabled = false;
    poll();
  });
  $("microphone").addEventListener("change", (e) => change((s) => (s.microphone = e.target.value || null)));

  // API keys.
  for (const card of document.querySelectorAll(".key")) {
    buildKeyCard(card);
  }
  for (const s of view.keys) keyStatus[s.provider] = s;
  for (const provider of Object.keys(keyCards)) renderKey(provider);

  // Wiki & stage.
  $("database-choose").addEventListener("click", async () => {
    try {
      const path = await invoke("database_pick");
      if (path) change((s) => (s.database_path = path));
    } catch (e) {
      problem(`Couldn't open the file picker: ${e}`);
    }
  });
  $("database-default").addEventListener("click", () => change((s) => (s.database_path = null)));
  $("stage-reset").addEventListener("click", async () => {
    try {
      await invoke("stage_reset");
    } catch (e) {
      problem(String(e));
    }
    poll();
  });
}

/** A range input with a value label; sends while it moves, and once more on release. */
function slider(id, set, label) {
  const el = $(id);
  const read = () => Number(el.value);
  el.addEventListener("input", () => {
    $(`${id}-value`).textContent = label(read());
    change((s) => set(s, read()), 50);
  });
  el.addEventListener("change", () => change((s) => set(s, read())));
}

async function start() {
  view = await invoke("settings_get");
  settings = view.settings;
  seq = view.seq;
  if (view.flags.demo) {
    const banner = $("banner");
    banner.textContent =
      "Started with --demo: the services are stand-ins. Talk and Overlay changes apply now; " +
      "the rest are saved for the next normal start.";
    banner.hidden = false;
  }
  bind();
  // Closing the window with a change still waiting: send it (the backend saves on close).
  window.addEventListener("pagehide", sendPending);
  render();
  showSection("talk");
  poll();
  setInterval(poll, 1000);
  loadModels();
}

start().catch((e) => problem(`Settings couldn't load: ${e}`));
