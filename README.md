# WikiHelp

A voice helper for Terraria. Hold `` ` `` in game, ask a question, and a short answer from the
offline Terraria wiki appears in an overlay on top of the game.

## Install and run

1. Run `WikiHelp_<version>_x64-setup.exe`. It installs for your user only, with no admin prompt.
2. Start WikiHelp from the Start menu. A setup window walks you through:
   - **Claude API key**: paste it in (required).
   - **OpenAI API key**: paste it in (optional, for spoken replies).
   - **Wiki file**: download the Terraria wiki `.zim` (about 1.1 GB) from
     [Terraria Wiki: Offline access](https://terraria.wiki.gg/wiki/Terraria_Wiki:Offline_access),
     then choose it. WikiHelp builds its database from it; you can delete the `.zim` afterwards.
   - **Speech model**: downloaded for you.
3. Run Terraria in **Borderless Windowed** (the overlay can't draw over exclusive fullscreen).

**Using it:** hold `` ` `` and ask, then let go. A quick tap hides or shows the answer.
Settings (talk key, overlay look, voice, keys) are in the tray icon's menu.

## Development

### Prerequisites (Windows)

- [Rust](https://rustup.rs)
- [Vulkan SDK](https://vulkan.lunarg.com) (sets `VULKAN_SDK`), [LLVM](https://llvm.org),
  [CMake](https://cmake.org) and [Ninja](https://ninja-build.org) on `PATH`
- For the installer only: `cargo install tauri-cli --version "^2" --locked`

The first build compiles whisper.cpp and takes a few minutes.

### Run it from source

```powershell
# 1. Build the wiki database into data\wiki.db (put the .zim in the repo root, or pass its path)
cargo run -p ingest --release -- terraria.wiki.gg_en_all_full_2026-10.zim

# 2. Start the app with the data folder
cargo run -p wikihelp -- --data-dir data
```

API keys: paste them in Settings, or set `ANTHROPIC_API_KEY` / `OPENAI_API_KEY` in your
environment. The Whisper model downloads on first use.

Useful app flags (after `--`):

| Flag | What it does |
|---|---|
| `--data-dir <folder>` | Where `wiki.db`, `models\` and `stage.json` live |
| `--demo` | Show one canned answer; no microphone or API calls |
| `--ask "<question>"` | Ask a typed question at start |
| `--tts openai\|piper\|off` | Spoken replies for this run only |

### Commands

| Task | Command |
|---|---|
| Small test database (`data\fixture.db`) | `cargo run -p ingest -- --fixture` |
| Test one crate | `cargo test -p <crate>` |
| Test everything | `cargo test --workspace` |
| Live API tests (cost money) | `cargo test -p <crate> -- --ignored` |
| Lint | `cargo clippy -p <crate> --all-targets -- -D warnings` |
| Format | `cargo fmt -p <crate>` |
| Ask a typed question, no UI (one paid call) | `cargo run -p answer --example ask -- "how do I craft the terra blade"` |
| Show the wiki excerpts only (free) | `cargo run -p answer --example ask -- --retrieve-only "<question>"` |
| Build the installer | `powershell -ExecutionPolicy Bypass -File app\scripts\package.ps1` |

Crates: `wikihelp-core`, `wiki`, `ingest`, `answer`, `voice`, `wikihelp` (the app).

The installer lands in
`target\package\x86_64-pc-windows-msvc\release\bundle\nsis\`.

### Project layout

| Path | Contents |
|---|---|
| `crates/core` | Shared types, traits and the database schema |
| `crates/wiki` | ZIM reader, HTML cleaning, recipes |
| `crates/ingest` | Builds `wiki.db` from the `.zim` (library + CLI) |
| `crates/answer` | Retrieval, Claude client, prompts, memory, cache |
| `crates/voice` | Microphone, Whisper, spoken replies (OpenAI / Piper) |
| `app/` | Tauri app: overlay, tray, hotkey, Settings, setup |

See `PLAN.md` for the design decisions.

## Notes

- The `.zim`, the database files and `data/` stay local (they are gitignored). Wiki text is
  CC BY-NC-SA, so each user supplies their own wiki file.
- Each user brings their own Claude and OpenAI keys. Keys are stored in Windows Credential
  Manager, never in a file.
