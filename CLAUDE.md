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

## Commands

- Build / test one crate: `cargo test -p <crate>` (offline tests only)
- Lint: `cargo clippy -p <crate> -- -D warnings`, format: `cargo fmt -p <crate>`
- Cargo shares one `target/` lock; if a build waits on the lock, another agent is building — just wait.

## Working style

- Each PLAN step ends with a *Check:*. Report the check result when you finish a step.
- Steps 9, 11 and 14 need Terraria running: stop and hand those checks to the user.
- Tests use mocks/fakes for Claude and OpenAI clients; live-API tests are `#[ignore]`d.
- Ask before making design/UX choices not settled in `PLAN.md`.
