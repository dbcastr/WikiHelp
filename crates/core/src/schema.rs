//! The SQLite schema of the wiki database. `ingest` creates it with [`SQL`]; readers check
//! `meta.schema_version` against [`SCHEMA_VERSION`] and refuse a mismatch with
//! `Error::Database`. Tests in any crate can build a tiny database from [`SQL`] without the ZIM.

/// Version stored in `meta` under the `schema_version` key.
pub const SCHEMA_VERSION: u32 = 1;

/// Statements that create every table and index. Run with `Connection::execute_batch`.
pub const SQL: &str = include_str!("schema.sql");

/// Wiki id used in `source` columns for the Terraria wiki.
pub const SOURCE_TERRARIA: &str = "terraria";

/// Allowed values of `vocabulary.kind`.
pub const VOCABULARY_KINDS: &[&str] = &["item", "npc", "boss", "biome", "event", "other"];

#[cfg(test)]
mod tests {
    use super::*;
    use crate::normalize_name;
    use rusqlite::{Connection, params};

    /// The schema builds, FTS5 is available, and the documented queries work.
    #[test]
    fn schema_builds_and_searches() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(SQL).unwrap();
        db.execute(
            "INSERT INTO meta (key, value) VALUES ('schema_version', ?1)",
            params![SCHEMA_VERSION.to_string()],
        )
        .unwrap();

        db.execute(
            "INSERT INTO pages (id, source, path, title, title_norm) VALUES (1, ?1, 'Terra_Blade', 'Terra Blade', ?2)",
            params![SOURCE_TERRARIA, normalize_name("Terra Blade")],
        )
        .unwrap();
        db.execute(
            "INSERT INTO sections (page_id, ord, title, heading, text) VALUES
                (1, 0, 'Terra Blade', '', 'The Terra Blade is a Hardmode sword.'),
                (1, 1, 'Terra Blade', 'Crafting', 'Crafted at a Mythril Anvil.')",
            [],
        )
        .unwrap();
        db.execute(
            "INSERT INTO sections_fts (sections_fts) VALUES ('rebuild')",
            [],
        )
        .unwrap();
        db.execute(
            "INSERT INTO aliases (alias, alias_norm, page_id) VALUES ('Terrablade', ?1, 1)",
            params![normalize_name("Terrablade")],
        )
        .unwrap();
        db.execute(
            "INSERT INTO recipes (id, source, result, result_norm, station) VALUES (1, ?1, 'Terra Blade', ?2, 'Mythril Anvil or Orichalcum Anvil')",
            params![SOURCE_TERRARIA, normalize_name("Terra Blade")],
        )
        .unwrap();
        db.execute(
            "INSERT INTO recipe_ingredients (recipe_id, ord, name, name_norm, amount) VALUES (1, 0, 'Broken Hero Sword', ?1, 1)",
            params![normalize_name("Broken Hero Sword")],
        )
        .unwrap();
        db.execute(
            "INSERT INTO vocabulary (term, kind) VALUES ('Terra Blade', 'item')",
            [],
        )
        .unwrap();

        // Porter stemming: "crafting" matches "Crafted".
        let heading: String = db
            .query_row(
                "SELECT s.heading FROM sections_fts f JOIN sections s ON s.id = f.rowid
                 WHERE sections_fts MATCH 'crafting' ORDER BY bm25(sections_fts) LIMIT 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(heading, "Crafting");

        let title: String = db
            .query_row(
                "SELECT p.title FROM aliases a JOIN pages p ON p.id = a.page_id WHERE a.alias_norm = 'terrablade'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(title, "Terra Blade");

        let station: String = db
            .query_row(
                "SELECT r.station FROM recipes r JOIN recipe_ingredients i ON i.recipe_id = r.id
                 WHERE i.name_norm = 'broken hero sword'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(station, "Mythril Anvil or Orichalcum Anvil");
    }
}
