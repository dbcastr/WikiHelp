# WikiHelp

Voice-driven Terraria helper. Read `PLAN.md` for goals, decisions and the step list.

## Hard rules (all agents, including the lead)

- **No git writes.** Never run `git commit`, `push`, `add`, `merge`, `rebase`, `reset`, `checkout`,
  `stash`, `restore`, `clean` or `switch`. The user does all commits. Read-only git (`status`, `diff`,
  `log`, `show`) is fine. A hook enforces this.
- **No paid API calls.** Never run tests that call Claude or OpenAI. Those tests are marked
  `#[ignore = "live API"]` and the user runs them manually with `cargo test -- --ignored`.
  Never pass `--ignored` / `--include-ignored`. Never read `.env`.
- **API keys** come from environment variables (`ANTHROPIC_API_KEY`, `OPENAI_API_KEY`) in dev, the
  OS credential store in the app. Placeholders live in `.env.example`. Never hard-code keys or paths.
- **Data files are local only.** `*.zim`, `*.db`, `*.sqlite` and `data/` are gitignored. Never load
  the ZIM into your context; read it only through code. The fixture database is generated locally
  (`cargo run -p ingest -- --fixture`), not committed.
- **Stay in your folder.** Parallel agents share one checkout. Edit only the folders your agent owns
  (below). If you need a change elsewhere — especially in `crates/core` — stop and report what you
  need instead of editing it.

## Layout and ownership

| Path | Owner | Contents |
|---|---|---|
| `Cargo.toml`, `crates/core` | lead | Workspace, shared types and traits (the contract) |
| `crates/wiki`, `crates/ingest` | wiki-data | ZIM reader, HTML cleaning, recipes, SQLite build, ingest CLI |
| `crates/answer` | answering | Retrieval, Claude client, prompts, memory, cache, question set |
| `crates/voice` | voice | Mic capture, Whisper, OpenAI TTS |
| `app/` | desktop | Tauri app: overlay, tray, hotkey, settings UI |
| `PLAN.md`, `CLAUDE.md`, `.claude/` | lead | Plan and agent setup |

## Shared contract (`crates/core`, package `wikihelp-core`)

- Traits: `Recorder`, `Transcriber`, `Retriever` (sync, local work) and `Answerer`, `Speaker`
  (async via `async-trait`, network work). Types: `Answer`, `Excerpt`, `Stage`, `AudioClip`,
  `Recipe`, `Settings`, one `Error` enum (`Offline`, `MissingKey`, `Api`, …).
- **Database schema** is `crates/core/src/schema.sql` (`wikihelp_core::schema::SQL`,
  `SCHEMA_VERSION`). `ingest` creates it; `answer` and `voice` read it. Tests can build a tiny
  database from it without the ZIM.
- **Name matching:** every `*_norm` column and every question lookup uses
  `wikihelp_core::normalize_name`. Never write a second normalizer.
- **Dev data paths** (workspace root): `data/wiki.db` (full ingest), `data/fixture.db`
  (`ingest --fixture`), `data/models/` (Whisper). Installed app: `wikihelp_core::paths`.
- **Shared dependency versions** live in the root `[workspace.dependencies]`. `rusqlite` must be
  taken from there (`rusqlite.workspace = true`) because SQLite can only be linked once. Other
  crates may be added directly to your own crate's `Cargo.toml`.

## Commands

- Build / test one crate: `cargo test -p <crate>` (offline tests only). Package names:
  `wikihelp-core`, `wiki`, `ingest`, `answer`, `voice`, `wikihelp` (the app, `app/src-tauri`).
- Lint: `cargo clippy -p <crate> -- -D warnings`, format: `cargo fmt -p <crate>`
- Cargo shares one `target/` lock; if a build waits on the lock, another agent is building — just wait.
- Building `voice` (and so the whole workspace and the app once it links voice) compiles whisper.cpp
  with Vulkan: it needs `VULKAN_SDK` set and `glslc` (in `%VULKAN_SDK%\Bin`), CMake and Ninja on
  PATH; LLVM is found in its default folder. `.cargo/config.toml` sets the CMake generator and a
  short-path include. The first build of whisper.cpp takes a few minutes per profile. If a shell
  predates the SDK install, refresh `Path` and `VULKAN_SDK` from the registry for that command.

## Working style

- Each PLAN step ends with a *Check:*. Report the check result when you finish a step.
- Steps 9, 11 and 14 need Terraria running: stop and hand those checks to the user.
- Tests use mocks/fakes for Claude and OpenAI clients; live-API tests are `#[ignore]`d.
- Ask before making design/UX choices not settled in `PLAN.md`.
