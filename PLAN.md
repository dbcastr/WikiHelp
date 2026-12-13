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

### Settled during the build (2026-12-12)

| Area | Decision |
|---|---|
| Whisper bindings | whisper-rs with the `vulkan` feature; one binary, GPU with automatic CPU fallback, `use_gpu(!force_cpu)`. Build needs Vulkan SDK, LLVM (libclang), CMake, Ninja; `CMAKE_GENERATOR=Ninja` is set in `.cargo/config.toml` |
| Whisper vocabulary | A hand-picked list of bosses, NPCs, biomes, events and often-misheard items (prompt holds ~224 tokens); misheard names are also corrected in answering's retrieval |
| No Vulkan loader | Accepted for now (app won't start on PCs without `vulkan-1.dll`); revisit at step 17 |
| Talk key scope | `` ` `` is taken only while Terraria is the foreground window and only without Shift/Ctrl/Alt; otherwise it passes through |
| Recording start | The mic opens on key-down; a press shorter than the hold threshold is a tap and its audio is discarded, so a tap never produces a question and no speech is lost |
| Overlay messages | "…" while waiting, "Offline: couldn't reach Claude.", "No Claude API key is set.", "Didn't catch that."; other errors show their text |
| Long answers | Cut at the maximum height with a visible "…" |
| Stage feedback | A small "Stage saved: …" line when the user's question set a stage |
| Monitor | Primary monitor |
| Instances | Single instance; `--demo` stays |
| Small behaviours | A tap before any question does nothing; a new answer shows even if the overlay was hidden while thinking; a simple app-made tray icon |
| Wiki exclusions | Legacy (old-gen/3DS), translated subpages, Category:, template fragments and housekeeping pages are left out |
| Recipes | Desktop recipes only; Shimmer and Extractinator conversions stored as recipes, ranked after real crafting |
| Vocabulary | Kinds from wiki categories; ZIM redirects are not Whisper vocabulary; legacy-only variant names alias to their base page |
| Claude thinking | Stays on (step 7 live timing was acceptable) |
| Speech gating | Silero voice-activity model kept (optional at runtime); loudness gate lowered to about −54 dBFS since the VAD rejects noise (measured: normal speech peaks −33 dBFS on the user's headset) |
| Recording cap | A recording that reaches 30 s is discarded, never sent; the overlay says "Recording too long — try again." |
| Memory / cache | Last 3 exchanges, 5 minutes each; cache in memory only; "I don't know" answers cached |
| Stage question | Asked once per session and again after a reset, without an API call |
| Retrieval details | "farm/farming" never name a page; list/guide pages (incl. Fishing) step back behind the thing asked about; Eye of Cthulhu questions also carry the yoyo's lead |
| Acknowledgements | "thanks"/"ok" answered locally with `prompts/acknowledge.txt` ("You're welcome!") |
| Overlay defaults | Bottom-left, 420 px, 75 % background opacity, Segoe UI 16 px, white on black, grey question |
| Default voice | `alloy` |
| Large sections | Kept whole in the database; answering trims them and uses History sections only for change questions |
| Spoken replies | Long guide and "what next" answers are read in full |
| Speech engine | OpenAI Speech API (`gpt-4o-mini-tts`) is the default engine; Piper (local neural voice) is a configurable alternative and the automatic fallback when OpenAI can't be used (no key, offline, API error). Settings: `voice.engine`, `voice.piper_voice`, `voice.fallback_to_piper`. OpenAI's Speech API models shut down on 2027-01-06; after that, replies come from Piper. The app's `--tts openai|piper|off` flag overrides the settings for one run: `openai` is OpenAI only (no fallback), `piper` is Piper only, `off` is silent |
| Piper route | `piper.exe` from the archived MIT `rhasspy/piper` 2023.11.14-2 Windows release, run as a separate process (text on stdin, raw audio on stdout), downloaded on first use with pinned SHA-256; never linked, because its phonemizer espeak-ng is GPL-3.0. Default voice `en_US-ljspeech-medium` (public-domain data, MIT model repo). If step 17 ever bundles the engine, include espeak-ng's GPL text and a source offer. Agents never execute the downloaded `piper.exe`; its real-synthesis tests are `#[ignore]` and run by the user |
| Packaging (step 17) | Bundle the VC++ redistributable; build for generic x86-64 with AVX2 (`GGML_NATIVE=OFF`); don't ship `vulkan-1.dll` |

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
    re-shows the answer. *Check:* works while Terraria has focus; taps never produce a question.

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
    *Carry-over from the step 9–11 review:* in `hook.rs`, skip the watchdog check while a press
    is being swallowed (twin keys like Enter/NumpadEnter cause false reinstalls); clear the
    swallowing state and send a reset in `set_key`; settings commands must be async or always
    post window work (`run_on_main_thread` runs inline on the main thread and can reorder
    show/hide); keep Tauri's `tracing` feature off (it makes webview updates block on the main
    thread and can deadlock against `overlay_init`). Call `voice::gpus()` / `offered_models()`
    off the UI thread: they wait behind any model load in progress (native-setup lock).
    *Carry-over from the step 12–13 review (voice, do with step 15):* `tests/transcribe.rs:207`
    builds a `WhisperContext` outside the native-setup lock; add a lock-taking helper (e.g.
    `prompt_token_count`) and use it. Document `silence_native_logs()` as "call once at start-up".
17. **First-run setup.** Guide a new user through keys, the wiki file and the ingest, so the app
    can be shared later.
    *Open:* a GPU driver that throws during Vulkan device creation aborts the process (C++
    exception; Rust cannot catch it). Planned guard: a `gpu-check.pending` marker written before
    the GPU load and removed after warm-up; if present at start, use the CPU and warn. To decide:
    when the marker is cleared (driver/app version change, or turning "force CPU" off).

## Risks and notes

- Overlays cannot draw over exclusive fullscreen; the game must be Borderless Windowed.
- `` ` `` as a global hotkey must not be swallowed from the game or typed into chat boxes.
- Tap vs hold needs a threshold (about 300 ms). The mic opens on key-down so no speech is lost;
  a tap's audio is discarded, so short taps never produce a question.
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
