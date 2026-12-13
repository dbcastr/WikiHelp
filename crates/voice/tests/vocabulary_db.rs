//! Every name in vocabulary.txt must be a term in the wiki database's `vocabulary` table, so
//! the prompt only teaches Whisper real game names, spelled the wiki's way.
//!
//! Reads `data/wiki.db` (override with `WIKIHELP_DB`); skips with a message if it is missing.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use rusqlite::{Connection, OpenFlags};
use wikihelp_core::normalize_name;
use wikihelp_core::paths::{DB_FILE, DEV_DATA_DIR};

#[test]
fn every_listed_name_is_in_the_wiki_vocabulary() {
    let path = std::env::var_os("WIKIHELP_DB").map_or_else(
        || {
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../..")
                .join(DEV_DATA_DIR)
                .join(DB_FILE)
        },
        PathBuf::from,
    );
    if !path.is_file() {
        eprintln!(
            "skipping: {} not found; build it with `cargo run -p ingest -- <zim>`",
            path.display()
        );
        return;
    }
    let db = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let mut stmt = db.prepare("SELECT term FROM vocabulary").unwrap();
    let terms: HashSet<String> = stmt
        .query_map([], |r| r.get::<_, String>(0))
        .unwrap()
        .map(|t| normalize_name(&t.unwrap()))
        .collect();
    assert!(
        !terms.is_empty(),
        "{}: empty vocabulary table",
        path.display()
    );

    let missing: Vec<&str> = voice::vocabulary::names()
        .into_iter()
        .filter(|name| !terms.contains(&normalize_name(name)))
        .collect();
    assert!(
        missing.is_empty(),
        "not in {}'s vocabulary table: {missing:?}",
        path.display()
    );
}
