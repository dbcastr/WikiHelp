// First-run setup (backend: app/src-tauri/src/setup.rs). Steps: Claude key, OpenAI key
// (optional), wiki file (choose the .zim, the database builds), speech model (download), done.
// Each step that is already done is ticked; the window starts at the first essential one that
// isn't. Keys are saved exactly as in Settings (checked first, Credential Manager).

const { invoke } = window.__TAURI__.core;

const $ = (id) => document.getElementById(id);

const STEPS = ["claude", "openai", "wiki", "speech", "done"];

/** setup_status: what's missing, keys, the wiki build, the speech model. */
let view = null;
let current = null;
/** What the last "Choose .zim file" said about the file (null: nothing to say). */
let zimMessage = null;

function keyStatus(provider) {
  return view?.keys.find((k) => k.provider === provider);
}

function isDone(step) {
  if (!view) return false;
  const m = view.missing;
  switch (step) {
    case "claude":
      return !m.claude_key;
    case "openai":
      return keyStatus("open_ai")?.source !== "none";
    case "wiki":
      return !m.database;
    case "speech":
      return !m.speech_model;
    default:
      return !(m.claude_key || m.database || m.speech_model);
  }
}

/** The first essential step not done yet (the OpenAI key is optional). */
function firstStep() {
  return ["claude", "wiki", "speech"].find((s) => !isDone(s)) ?? "done";
}

/** The next step after `step` that isn't done (Done comes last). */
function nextStep(step) {
  return STEPS.slice(STEPS.indexOf(step) + 1).find((s) => s === "done" || !isDone(s)) ?? "done";
}

function show(step) {
  current = step;
  for (const section of document.querySelectorAll("main > section")) {
    section.hidden = section.id !== step;
  }
  render();
}

function problem(text) {
  $("problem").textContent = text ?? "";
  $("problem").hidden = !text;
}

// ---------------------------------------------------------------------------------------------
// Rendering

function render() {
  if (!view) return;
  for (const button of document.querySelectorAll(".steps button")) {
    const step = button.dataset.step;
    button.classList.toggle("done", isDone(step));
    if (step === current) button.setAttribute("aria-current", "page");
    else button.removeAttribute("aria-current");
  }
  const note = $("data-dir-note");
  note.hidden = !view.data_dir;
  note.textContent = view.data_dir
    ? `This run uses the data folder given with --data-dir (${view.data_dir}); setup fills that folder.`
    : "";
  for (const provider of ["claude", "open_ai"]) renderKey(provider);
  renderWiki();
  renderSpeech();
  renderDone();
  renderFooter();
}

function renderFooter() {
  const done = isDone(current);
  $("back").hidden = current === STEPS[0];
  $("skip").hidden = current === "done" || done;
  $("next").hidden = current !== "done" && !done;
  $("next").textContent = current === "done" ? "Close" : "Next";
}

// ---- Keys

const keyParts = {};
const keyReplacing = {};

function buildKey(card) {
  const provider = card.dataset.provider;
  const el = (tag, props = {}) => Object.assign(document.createElement(tag), props);
  const source = el("p", { className: "source" });
  const input = el("input", {
    type: "password",
    placeholder: "Paste your key here",
    autocomplete: "off",
    spellcheck: false,
  });
  input.setAttribute("aria-label", provider === "claude" ? "Claude API key" : "OpenAI API key");
  const save = el("button", { type: "button", className: "primary", textContent: "Save" });
  const replace = el("button", { type: "button", textContent: "Replace" });
  const entry = el("div", { className: "inline" });
  entry.append(input, save);
  const message = el("p", { className: "line" });
  card.append(source, entry, replace, message);
  keyParts[provider] = { source, input, save, replace, entry, message };
  save.addEventListener("click", () => saveKey(provider));
  input.addEventListener("keydown", (e) => {
    if (e.key === "Enter") saveKey(provider);
  });
  replace.addEventListener("click", () => {
    keyReplacing[provider] = true;
    renderKey(provider);
    input.focus();
  });
}

function renderKey(provider) {
  const parts = keyParts[provider];
  const s = keyStatus(provider);
  if (!parts || !s) return;
  const has = s.source !== "none";
  if (s.source === "saved") {
    parts.source.textContent = `Saved: ${s.masked}${keyMarkNote(s)?.text ?? ""}`;
  } else if (s.source === "environment") {
    parts.source.textContent = `Using ${s.env_var} from the environment.`;
  } else {
    parts.source.textContent = "No key yet.";
  }
  const editing = !has || keyReplacing[provider];
  parts.entry.hidden = !editing;
  parts.replace.hidden = editing;
}

async function saveKey(provider) {
  const parts = keyParts[provider];
  if (parts.save.disabled) return;
  parts.save.disabled = parts.input.disabled = true;
  tone(parts.message, { tone: "busy", text: "Checking…" });
  try {
    const reply = await invoke("key_save", { provider, key: parts.input.value });
    tone(parts.message, { tone: reply.tone, text: reply.message });
    if (reply.tone !== "error") {
      parts.input.value = "";
      keyReplacing[provider] = false;
    }
    await refresh();
  } catch (e) {
    tone(parts.message, { tone: "error", text: String(e) });
  } finally {
    parts.save.disabled = parts.input.disabled = false;
    renderKey(provider);
  }
}

// ---- Wiki

function renderWiki() {
  const build = view.wiki.build;
  const running = build.state === "running";
  $("wiki-choose").disabled = running;
  $("wiki-progress").hidden = !running;
  if (running) {
    $("wiki-bar").value = build.percent;
    $("wiki-percent").textContent = `${build.percent} %`;
    $("wiki-phase").textContent = `${build.label}…`;
  }
  let message = zimMessage;
  if (!message) {
    if (build.state === "done") {
      const n = (x) => x.toLocaleString();
      message = {
        tone: "ok",
        text:
          `Built: ${n(build.pages)} pages, ${n(build.recipes)} recipes, ${n(build.aliases)} other ` +
          `names, in ${Math.round(build.seconds)} s. You can delete the .zim file now.`,
      };
    } else if (build.state === "failed") {
      message = { tone: "error", text: build.message };
    } else if (build.state === "cancelled") {
      message = { tone: "warning", text: "Cancelled. The database is as it was." };
    } else if (!running && isDone("wiki")) {
      message = { tone: "ok", text: "The wiki database is ready." };
    }
  }
  tone($("wiki-message"), message);
  $("wiki-path").textContent = view.wiki.path ?? "";
  tone($("wiki-line"), running ? null : view.wiki.line);
}

async function chooseZim() {
  zimMessage = null;
  try {
    const chosen = await invoke("setup_choose_zim");
    if (!chosen) return; // the picker was cancelled
    zimMessage = chosen.error
      ? { tone: "error", text: chosen.error }
      : null;
    if (chosen.wiki) $("wiki-phase").textContent = `Building from ${chosen.wiki}…`;
  } catch (e) {
    zimMessage = { tone: "error", text: String(e) };
  }
  await refresh();
}

// ---- Speech model

function renderSpeech() {
  const s = view.speech;
  $("speech-model").textContent = s.model;
  $("speech-size").textContent = s.size_mb;
  const busy = s.line.tone === "busy";
  $("speech-download").hidden = s.done || busy;
  let line = s.line;
  if (!s.done && !busy && line.text.startsWith("Wiki database not found")) {
    // That's why it wasn't fetched by itself; here the user asks for it.
    line = { tone: "warning", text: "Not downloaded yet." };
  }
  tone($("speech-line"), line);
}

// ---- Done

function renderDone() {
  const m = view.missing;
  const ready = !(m.claude_key || m.database || m.speech_model);
  $("done-title").textContent = ready ? "WikiHelp is ready" : "Almost there";
  $("done-text").textContent = ready
    ? `Hold ${keyLabel(view.talk_key)} in Terraria to ask a question.`
    : "Still missing (WikiHelp opens this setup again at the next start, and it's in the tray " +
      "menu as Setup… until then):";
  const items = [];
  if (m.claude_key) items.push("the Claude key: WikiHelp can't answer without it");
  if (m.database) items.push("the wiki database");
  if (m.speech_model) items.push("the speech model");
  $("done-missing").replaceChildren(
    ...items.map((text) => Object.assign(document.createElement("li"), { textContent: text })),
  );
}

// ---------------------------------------------------------------------------------------------

let refreshing = false;

async function refresh() {
  if (refreshing) return;
  refreshing = true;
  try {
    view = await invoke("setup_status");
    if (current === null) show(firstStep());
    else render();
  } catch (e) {
    problem(String(e));
  } finally {
    refreshing = false;
  }
}

function bind() {
  for (const button of document.querySelectorAll(".steps button")) {
    button.addEventListener("click", () => show(button.dataset.step));
  }
  for (const card of document.querySelectorAll(".key")) buildKey(card);
  $("back").addEventListener("click", () => show(STEPS[Math.max(0, STEPS.indexOf(current) - 1)]));
  $("skip").addEventListener("click", () => show(nextStep(current)));
  $("next").addEventListener("click", () => {
    if (current === "done") invoke("setup_close").catch((e) => problem(String(e)));
    else show(nextStep(current));
  });
  $("wiki-get").addEventListener("click", () =>
    invoke("setup_open_wiki_page").catch((e) => problem(String(e))),
  );
  $("wiki-choose").addEventListener("click", chooseZim);
  $("wiki-cancel").addEventListener("click", () =>
    invoke("setup_cancel_build").catch((e) => problem(String(e))),
  );
  $("speech-download").addEventListener("click", async () => {
    $("speech-download").hidden = true;
    try {
      await invoke("setup_download_model");
    } catch (e) {
      problem(String(e));
    }
    await refresh();
  });
}

bind();
refresh();
setInterval(refresh, 500);
