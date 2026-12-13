// Shared by the settings and setup pages: status lines and key names.

/** Shows a status line ({ tone, text }, or null for none) in `el`, coloured by its tone. */
function tone(el, line) {
  el.textContent = line ? line.text : "";
  el.className = el.className.replace(/\btone-\w+/g, "").trim();
  if (line) el.classList.add(`tone-${line.tone}`);
}

const KEY_LABELS = {
  Backquote: "`",
  Minus: "-",
  Equal: "=",
  BracketLeft: "[",
  BracketRight: "]",
  Backslash: "\\",
  IntlBackslash: "\\ (next to Shift)",
  Semicolon: ";",
  Quote: "'",
  Comma: ",",
  Period: ".",
  Slash: "/",
  ArrowUp: "↑",
  ArrowDown: "↓",
  ArrowLeft: "←",
  ArrowRight: "→",
  NumpadMultiply: "Numpad *",
  NumpadSubtract: "Numpad -",
  NumpadAdd: "Numpad +",
  NumpadDivide: "Numpad /",
  NumpadDecimal: "Numpad .",
  ContextMenu: "Menu",
};

/** A `KeyboardEvent.code` as people know the key (US layout names). */
function keyLabel(code) {
  if (!code) return "";
  if (KEY_LABELS[code]) return KEY_LABELS[code];
  let m = code.match(/^Key([A-Z])$/) || code.match(/^Digit(\d)$/);
  if (m) return m[1];
  m = code.match(/^Numpad(\d)$/);
  if (m) return `Numpad ${m[1]}`;
  // "PageUp" -> "Page Up", "NumpadEnter" -> "Numpad Enter".
  return code.replace(/([a-z])([A-Z])/g, "$1 $2");
}

/** What a saved key's mark (keystore::Mark) says next to it, as a status line; null for none. */
function keyMarkNote(status) {
  if (status.checking) return { text: " (checking…)", tone: "busy" };
  return KEY_MARK_NOTES[status.mark] ?? null;
}

const KEY_MARK_NOTES = {
  not_checked: { text: " (not checked)", tone: "warning" },
  cant_check: { text: " (not checked: this key can't list models)", tone: "warning" },
  rejected: { text: " (rejected when checked; replace it)", tone: "error" },
};
