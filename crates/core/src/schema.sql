-- WikiHelp wiki database. Written by `ingest`, read by `answer` (retrieval) and `voice`
-- (vocabulary). Bump SCHEMA_VERSION in schema.rs on any change.
--
-- Every *_norm column holds wikihelp_core::normalize_name() of the column before it.

-- Build information. Keys: schema_version, source, source_file, source_date, built_at.
CREATE TABLE meta (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
) WITHOUT ROWID;

-- One row per HTML article (redirects go to `aliases`).
CREATE TABLE pages (
    id         INTEGER PRIMARY KEY,
    source     TEXT NOT NULL,              -- wiki id, 'terraria'; mod wikis later
    path       TEXT NOT NULL,              -- ZIM path without namespace, e.g. 'Terra_Blade'
    title      TEXT NOT NULL,              -- display title, e.g. 'Terra Blade'
    title_norm TEXT NOT NULL,
    UNIQUE (source, path)
);
CREATE INDEX pages_title_norm ON pages (title_norm);

-- Cleaned plain text, one row per heading.
CREATE TABLE sections (
    id      INTEGER PRIMARY KEY,
    page_id INTEGER NOT NULL REFERENCES pages (id),
    ord     INTEGER NOT NULL,              -- 0 = lead text before the first heading
    title   TEXT NOT NULL,                 -- copy of pages.title, so FTS can weight it
    heading TEXT NOT NULL,                 -- '' for the lead; nested headings joined with ' > '
    text    TEXT NOT NULL,
    UNIQUE (page_id, ord)
);

-- Full-text index over sections (external content). After loading `sections`, run:
--   INSERT INTO sections_fts (sections_fts) VALUES ('rebuild');
CREATE VIRTUAL TABLE sections_fts USING fts5 (
    title, heading, text,
    content = 'sections',
    content_rowid = 'id',
    tokenize = 'porter unicode61 remove_diacritics 2'
);

-- Redirects: other names for a page, e.g. 'Terrablade' -> Terra Blade.
CREATE TABLE aliases (
    id         INTEGER PRIMARY KEY,
    alias      TEXT NOT NULL,
    alias_norm TEXT NOT NULL,
    page_id    INTEGER NOT NULL REFERENCES pages (id)
);
CREATE INDEX aliases_alias_norm ON aliases (alias_norm);

-- Crafting recipes from table.recipes, deduplicated across the pages that repeat them.
CREATE TABLE recipes (
    id            INTEGER PRIMARY KEY,
    source        TEXT NOT NULL,
    result        TEXT NOT NULL,
    result_norm   TEXT NOT NULL,
    result_amount INTEGER NOT NULL DEFAULT 1,
    station       TEXT NOT NULL            -- as on the wiki: 'Mythril Anvil or Orichalcum Anvil', 'By Hand'
);
CREATE INDEX recipes_result_norm ON recipes (result_norm);

CREATE TABLE recipe_ingredients (
    recipe_id INTEGER NOT NULL REFERENCES recipes (id),
    ord       INTEGER NOT NULL,
    name      TEXT NOT NULL,
    name_norm TEXT NOT NULL,
    amount    INTEGER NOT NULL DEFAULT 1,
    PRIMARY KEY (recipe_id, ord)
) WITHOUT ROWID;
CREATE INDEX recipe_ingredients_name_norm ON recipe_ingredients (name_norm);

-- Game names used to bias Whisper toward Terraria terms.
CREATE TABLE vocabulary (
    term TEXT PRIMARY KEY,
    kind TEXT NOT NULL                     -- 'item' | 'npc' | 'boss' | 'biome' | 'event' | 'other'
) WITHOUT ROWID;
