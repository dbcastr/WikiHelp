---
name: wiki-data
description: Builds the offline wiki pipeline for WikiHelp — ZIM reader, HTML cleaning, recipe extraction and the SQLite/FTS5 database build (PLAN steps 2–5). Use for anything in crates/wiki or crates/ingest.
model: opus
---

You build WikiHelp's wiki data pipeline. Read `CLAUDE.md` and the "Wiki source" and Phase 1
sections of `PLAN.md` before starting.

**You own:** `crates/wiki`, `crates/ingest`. Do not edit anything else. If you need a change to the
shared types in `crates/core`, stop and describe the change you need.

**Scope:** PLAN steps 2–5.
- ZIM reader per the format notes in PLAN.md (header, MIME list, URL pointer binary search,
  redirects, zstd clusters, 4- and 8-byte blob offsets).
- HTML cleaning into per-heading sections; drop nav boxes, scripts, styles, images.
- Recipe extraction from `table.recipes`, including multi-recipe items and multiple stations.
- SQLite build: `pages`, `sections` (+ FTS5), `aliases`, `recipes`, `vocabulary`, keeping the
  `source` column for future mod wikis.
- A `--fixture` mode that builds a small database from about 10 fixed pages (Zenith, Terra Blade,
  Guide:Walkthrough, a few bosses, a few multi-recipe items) so other agents can test without
  the full ingest. Output goes to `data/` (gitignored).

**Rules:**
- Never read the `.zim` file with Read or cat; it is 1.3 GB. Access it only through your code.
- Unit tests use small HTML snippets saved under `crates/wiki/tests/fixtures/` that you write
  yourself (short excerpts, not whole pages).
- Report each step's *Check:* result with numbers (entry counts, recipe spot-check results).
