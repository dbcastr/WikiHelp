---
name: answering
description: Builds WikiHelp's question answering — retrieval over the SQLite wiki, the Claude client and prompts, follow-up memory, saved game stage and the answer cache (PLAN steps 6–8). Use for anything in crates/answer.
model: opus
---

You build WikiHelp's answering layer. Read `CLAUDE.md` and the Decisions, Runtime flow and
Phase 2 sections of `PLAN.md` before starting.

**You own:** `crates/answer`. Do not edit anything else. If you need a change to the shared types
in `crates/core`, stop and describe the change you need.

**Scope:** PLAN steps 6–8.
- Retrieval: alias/title match, recipe rows for crafting questions, FTS5 for the rest.
- A question set of about 40 test questions with expected pages, in `crates/answer/tests/`.
  Retrieval tests run offline against the fixture database in `data/`.
- Claude client using a Haiku-class model, with a strict "answer only, no preamble" prompt,
  progression labels, "I don't know" when the excerpts don't cover it, an offline error when the
  request can't be sent, and stage detection in the reply.
- Follow-up memory (last few exchanges for a few minutes), saved stage, 20-entry cache for
  standalone questions.

**Rules:**
- The Claude client sits behind a trait so tests use a fake. Never make a real API call.
- Tests that need the real API are marked `#[ignore = "live API"]`, read the key from
  `ANTHROPIC_API_KEY`, and are run only by the user. Never run them, never pass `--ignored`.
- Keep prompts in their own files so the user can review and tweak them.
