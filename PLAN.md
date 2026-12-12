# WikiHelp — Plan

A voice-driven Terraria helper. Hold a hotkey, ask what you're stuck on, and a short answer
appears in a translucent overlay on top of the game.

## Goals

- Hold-to-talk question, answer on screen in about 2–3 seconds.
- Answers are short and direct. "How do I craft X" shows only the ingredients and station.
- Text overlay is always available; spoken replies are an optional toggle.
- Wiki knowledge comes from the local offline wiki, not from live web lookups.
- Can recommend what to do next, based on the stage the user has told it.

## Decisions

| Area | Decision |
|---|---|
| App stack | Tauri (Rust backend, HTML/CSS overlay) |
| Answering | Claude API, Haiku-class model, given local wiki excerpts |
| Speech to text | Local Whisper (whisper.cpp), portable across hardware |
| Text to speech | OpenAI TTS, optional toggle, plays after the text is shown |
| Talk hotkey | Hold `` ` `` to record; user-customizable |
| Dismiss | Quick tap of the same key hides / re-shows the answer |
| Overlay | Bottom-left by default; size and position user-customizable; click-through; stays until dismissed |
| Item icons | Not for now (text only) |
| Follow-ups | Short memory: last few exchanges for a few minutes |
| Progress | Remembers the stage the user mentions ("I just beat Skeletron"); asks once if unknown |
| Progress labels | Answers state any gate, e.g. "Hardmode, post-Plantera" |
| Cache | Last 20 standalone questions; follow-ups are not cached |
| Heard text | The transcribed question is shown above the answer |
| Recording indicator | Overlay shows "Listening…" while the key is held |
| No answer found | Says it doesn't know; never guesses beyond the wiki excerpts |
| No internet | Reports that it is offline (no local fallback for now) |
| Overlay look | Font, colours and opacity are customizable |
| Answer length | Set by the app per question type, not a user setting: recipes are ingredients and station only; guides and "what next" suggestions may be longer |
| Startup | Opens only when the user starts it (no launch at login) |
| Voice | OpenAI voice is user-selectable |
| App presence | Runs as a tray icon with a menu (settings, quit) |
| Game | Vanilla PC in Borderless Windowed; modded content is a possible later feature |
| Audience | Built for one user now; no hard-coded keys or paths so it can be shared later |

## Wiki source

`terraria.wiki.gg_en_all_full_2026-10.zim` — snapshot dated 2026-10-23, 1.3 GB, ZIM v6.3.

- 45,888 entries: 10,669 HTML pages, 7,641 redirects, ~26,500 images, 898 sounds.
- Clusters are zstd-compressed.
- The built-in full-text index is Xapian and is not used; we build our own.

### Reading the ZIM

1. **Header (80 bytes, little-endian):** entry count (offset 24), cluster count (28), URL pointer
   list position (32), cluster pointer list position (48), MIME list position (56), main page (64),
   checksum position (72).
2. **Entry lookup:** the URL pointer list holds one 8-byte offset per entry, sorted by
   namespace + path. Binary-search it for `C/<Page_name>`. Namespaces: `C` content, `M` metadata,
   `X` indexes.
3. **Entry (dirent):** MIME index (u16), parameter length (u8), namespace (char), revision (u32),
   then either a redirect target index (MIME = 0xFFFF) or cluster number + blob number, followed by
   null-terminated path and title.
4. **Content:** read the cluster from its pointer to the next pointer. First byte: low 4 bits are
   compression (1 none, 5 zstd), bit 0x10 means 8-byte offsets. After decompression the cluster
   starts with an offset table; blob *n* is the bytes between offset *n* and *n+1*.

This was verified with a throwaway Node script against Zenith, Terra Blade and Guide:Walkthrough.

### Ingest (one-time, ZIM → SQLite)

The ZIM is not read at runtime; pages are 300–700 KB of HTML each. An ingest tool produces a
small SQLite database:

- `pages` — title, path, `source` (so another wiki can be added for mods later).
- `sections` — cleaned text per heading, with a full-text (FTS5) index.
- `aliases` — the redirects, for name resolution and misheard names.
- `recipes` — parsed from tables with class `recipes`: result, ingredients with amounts, station.
- `vocabulary` — item / NPC / boss names, used to bias Whisper toward Terraria terms.

Navigation boxes, scripts, styles and images are dropped.

## Runtime flow

1. Hold hotkey → record microphone. Release → transcribe with local Whisper.
2. A tap shorter than the recording threshold toggles the overlay instead.
3. Normalize the question; on a cache hit, show the stored answer.
4. Otherwise retrieve: alias/title match first, recipe rows for crafting questions, then
   full-text search for the top few sections.
5. Send question + excerpts + recent exchanges + saved stage to Claude with a strict
   "answer only, no preamble" prompt. The reply also reports any stage the user mentioned,
   which is saved.
6. Show the answer in the overlay. If voice is on, send it to OpenAI TTS and play it.

## Whisper across hardware

- Use whisper.cpp through Rust bindings.
- Ship a Vulkan GPU build (works on NVIDIA, AMD and Intel) with automatic CPU fallback, rather
  than a CUDA-only build that would require NVIDIA libraries.
- Model is a setting: `base.en` default (fine on CPU), `small.en` offered when a GPU is found.
- Questions are a few seconds long, so even CPU transcription stays near a second.
- To verify during build: Vulkan support in the chosen bindings on Windows.

## Settings

Talk hotkey, overlay position / size / opacity / font / colours, voice on/off and voice choice, Whisper model,
microphone, Claude and OpenAI API keys (stored in the OS credential store, never in the repo),
path to the wiki database, saved game stage (view / reset).

## Implementation steps

Each step ends with something that can be run and checked on its own.

### Phase 1 — Wiki data

1. **Project skeleton.** Rust workspace with a shared core library, an ingest command-line tool,
   and a placeholder for the Tauri app. Add `.gitignore` entries for the ZIM and the database.
2. **ZIM reader.** Header, MIME list, entry lookup by path, redirect following, zstd cluster
   decoding. *Check:* prints the HTML of `Zenith` and the entry counts match the probe
   (45,888 entries, 10,669 HTML pages).
3. **HTML cleaning.** Strip scripts, styles, navigation boxes and images; split each page into
   sections by heading. *Check:* readable text for a weapon page, a boss page and a guide page.
4. **Recipe extraction.** Parse `recipes` tables into result, ingredients with amounts, and
   station. *Check:* spot-check about 30 items against the wiki, including multi-recipe items.
5. **Database build.** Write pages, sections (with full-text index), aliases, recipes and
   vocabulary to SQLite. *Check:* one command builds the database from the ZIM end to end.

### Phase 2 — Answering (typed questions, no UI)

6. **Retrieval.** Alias/title match, recipe lookup for crafting questions, full-text search for
   the rest. *Check:* a list of about 40 test questions returns the right page in the top results.
7. **Claude answering.** Prompt for short, direct answers with progression labels; "I don't know"
   when the excerpts don't cover it; an offline error when the request can't be sent.
   *Check:* the same test questions give correct, short answers from the command line.
8. **Memory and cache.** Short follow-up memory, saved stage (detected from what the user says),
   and the 20-entry cache for standalone questions. *Check:* "where do I find that?" works after
   an item question; a repeated question returns without an API call; "what next" uses the stage.

### Phase 3 — Overlay

9. **Overlay window.** Transparent, always-on-top, click-through Tauri window at bottom-left,
   showing the heard question and the answer. *Check:* visible over Terraria in Borderless
   Windowed without stealing focus or clicks.
10. **Tray icon.** Tray menu with settings and quit; no taskbar window.
11. **Hotkey.** Global hold/tap detection on `` ` ``: hold shows "Listening…", tap hides or
    re-shows the answer. *Check:* works while Terraria has focus; taps never start a recording.

### Phase 4 — Voice in

12. **Microphone capture.** Record while the key is held, at the format Whisper expects.
13. **Whisper.** Local transcription with GPU (Vulkan) and CPU fallback, biased with the
    vocabulary list; model download on first run. *Check:* Terraria names transcribe correctly;
    forcing CPU mode still works.
14. **End to end.** Speech → transcript → answer → overlay. *Check:* total time from key release
    to answer, measured on a set of spoken questions.

### Phase 5 — Voice out and settings

15. **OpenAI TTS.** Optional spoken reply after the text appears, with selectable voice; stops
    when the answer is dismissed or a new question starts.
16. **Settings screen.** Hotkey, overlay position / size / opacity / font / colours, voice,
    Whisper model, microphone, API keys (OS credential store), database path, saved stage.
17. **First-run setup.** Guide a new user through keys, the wiki file and the ingest, so the app
    can be shared later.

### Open details

- Whether the longer guide / "what next" answers are read in full or shortened when spoken
  (assumed: read in full). To settle at step 15.

## Risks and notes

- Overlays cannot draw over exclusive fullscreen; the game must be Borderless Windowed.
- `` ` `` as a global hotkey must not be swallowed from the game or typed into chat boxes.
- Tap vs hold needs a threshold (about 300 ms) so short taps never start a recording.
- Recipe tables vary between pages; extraction needs testing across many item pages.
- Wiki text is CC BY-NC-SA. If the app is shared, users supply their own ZIM and run the ingest
  rather than receiving a prebuilt database.
- Each user supplies their own Claude and OpenAI keys.

## Later

- Modded content (tModLoader / Calamity) through additional wiki sources.
- Item icons in recipes.

## Multi-agent development

Rules and folder ownership live in `CLAUDE.md`; agent definitions in `.claude/agents/`.

| Agent | Model | Owns | Steps |
|---|---|---|---|
| Lead (main session) | Opus | `Cargo.toml`, `crates/core`, `PLAN.md`, `CLAUDE.md`, `.claude/` | 1, 14, 17, coordination |
| wiki-data | Opus | `crates/wiki`, `crates/ingest` | 2–5 |
| answering | Opus | `crates/answer` | 6–8 |
| desktop | Opus | `app/` | 9–11, 16 |
| voice | Opus | `crates/voice` | 12, 13, 15 |
| reviewer | Opus (read-only) | — | Reviews each finished step |

- **Parallel in one checkout.** All four coding agents run at once in the main working tree, each
  editing only its own folders. Only the lead changes the shared contract in `crates/core`.
- **Step 1 comes first.** It sets up the workspace plus the shared types and traits
  (`Transcriber`, `Retriever`, `Answerer`, `Speaker`, `Excerpt`, `Answer`, `Stage`, `Settings`),
  so the tracks can build against them in parallel.
- **Fixture database.** wiki-data provides `ingest --fixture`, building a small database from
  about 10 pages into `data/` (gitignored), so answering can test before the full ingest exists.
- **Only the user commits.** A `PreToolUse` hook (`.claude/hooks/guard.mjs`) blocks git writes for
  every agent. Flow: agent finishes a step → reviewer checks it → user reviews and commits.
- **No API spend by agents.** Claude and OpenAI clients sit behind traits with fakes for tests.
  Live tests are `#[ignore = "live API"]`, read keys from `.env` (template: `.env.example`), and
  the user runs them with `cargo test -- --ignored`. The hook blocks `--ignored` and `.env` for
  agents.
- **Hands-on checks.** Steps 9, 11 and 14 need Terraria running; agents stop there and hand the
  check to the user.
