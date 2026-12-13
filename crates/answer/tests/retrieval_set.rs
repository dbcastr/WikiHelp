//! Retrieval check for PLAN step 6: each question must bring back an expected page among the
//! first excerpts. Two sets:
//! - `questions.txt`: written against the fixture's 20 pages.
//! - `questions_heldout.txt`: the reviewer's held-out questions, mostly about pages outside
//!   the fixture.
//!
//! A question counts only when one of its expected pages is in the database being tested, so
//! the held-out set is mostly "not applicable" on the fixture.
//!
//! Runs offline against `data/fixture.db` (build it with `cargo run -p ingest -- --fixture`).
//! To run it against another database, set `WIKIHELP_DB` (relative paths are taken from the
//! workspace root):
//!
//! ```text
//! WIKIHELP_DB=data/wiki.db cargo test -p answer --test retrieval_set -- --nocapture
//! ```
//!
//! When the database is missing the tests print why and pass without checking anything.

use std::io::Write;
use std::path::{Path, PathBuf};

use answer::prompt::kind_name;
use answer::{WikiRetriever, classify, follow_up_query};
use rusqlite::{Connection, OpenFlags, params};
use wikihelp_core::Retriever;
use wikihelp_core::paths::{DEV_DATA_DIR, FIXTURE_DB_FILE};

/// Excerpts retrieved per question (the answerer's default).
const LIMIT: usize = 6;
/// A question passes when an expected page is among this many first excerpts.
const TOP: usize = 3;
const MIN_KIND_RATE: f64 = 0.9;
const KINDS: &[&str] = &["recipe", "fact", "guide", "what_next", "other"];

const MAIN_SET: (&str, &str) = ("questions.txt", include_str!("questions.txt"));
const HELDOUT_SET: (&str, &str) = (
    "questions_heldout.txt",
    include_str!("questions_heldout.txt"),
);

struct Case {
    line: usize,
    kind: Option<String>,
    question: String,
    expected: Vec<String>,
    topic: Option<String>,
}

fn cases((file, text): (&str, &str)) -> Vec<Case> {
    text.lines()
        .enumerate()
        .filter(|(_, l)| !l.trim().is_empty() && !l.trim_start().starts_with('#'))
        .map(|(i, l)| {
            let f: Vec<&str> = l.split('|').map(str::trim).collect();
            assert!(
                f.len() == 3 || f.len() == 4,
                "{file} line {}: expected 3 or 4 fields",
                i + 1
            );
            Case {
                line: i + 1,
                kind: (f[0] != "-").then(|| f[0].to_owned()),
                question: f[1].to_owned(),
                expected: f[2]
                    .split(';')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .collect(),
                topic: f.get(3).filter(|s| !s.is_empty()).map(|s| (*s).to_owned()),
            }
        })
        .collect()
}

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join("..")
}

fn database() -> Result<PathBuf, String> {
    let path = match std::env::var_os("WIKIHELP_DB") {
        Some(p) => {
            let p = PathBuf::from(p);
            if p.is_absolute() {
                p
            } else {
                workspace_root().join(p)
            }
        }
        None => workspace_root().join(DEV_DATA_DIR).join(FIXTURE_DB_FILE),
    };
    if path.is_file() {
        Ok(path)
    } else {
        Err(format!(
            "{} not found (build it with `cargo run -p ingest -- --fixture`, or set WIKIHELP_DB)",
            path.display()
        ))
    }
}

/// Writes straight to stderr so the message shows even when test output is captured.
fn say(msg: &str) {
    let _ = writeln!(std::io::stderr(), "{msg}");
}

fn check_well_formed(set: (&str, &str), min: usize) {
    let cases = cases(set);
    assert!(
        cases.len() >= min,
        "{}: only {} questions",
        set.0,
        cases.len()
    );
    for c in &cases {
        assert!(!c.question.is_empty(), "{} line {}", set.0, c.line);
        assert!(
            !c.expected.is_empty(),
            "{} line {}: no expected page",
            set.0,
            c.line
        );
        if let Some(kind) = &c.kind {
            assert!(
                KINDS.contains(&kind.as_str()),
                "{} line {}: kind {kind}",
                set.0,
                c.line
            );
        }
    }
}

#[test]
fn question_files_are_well_formed() {
    check_well_formed(MAIN_SET, 40);
    check_well_formed(HELDOUT_SET, 40);
}

/// Runs one set and checks the hit rate among the questions whose pages the database has.
fn run_set(set: (&str, &str), min_hit_rate: f64) {
    let db = match database() {
        Ok(p) => p,
        Err(why) => {
            say(&format!("SKIPPED {}: {why}", set.0));
            return;
        }
    };
    let retriever = WikiRetriever::open(&db).expect("open the wiki database");
    let pages_db = Connection::open_with_flags(&db, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .expect("open the wiki database");
    let has_page = |title: &str| {
        pages_db
            .query_row(
                "SELECT 1 FROM pages WHERE title = ?1",
                params![title],
                |_| Ok(()),
            )
            .is_ok()
    };

    let cases = cases(set);
    let (mut n, mut first, mut top, mut any, mut kind_ok, mut kind_total) = (0, 0, 0, 0, 0, 0);
    let mut misses = Vec::new();

    for c in &cases {
        if let Some(kind) = &c.kind {
            kind_total += 1;
            let got = kind_name(classify(&c.question));
            if got == kind {
                kind_ok += 1;
            } else {
                misses.push(format!("kind {got}, expected {kind}: {}", c.question));
            }
        }
        if !c.expected.iter().any(|p| has_page(p)) {
            println!("n/a  {}", c.question);
            continue;
        }
        n += 1;
        let query = match &c.topic {
            Some(topic) => follow_up_query(&c.question, "", topic),
            None => c.question.clone(),
        };
        let excerpts = retriever.retrieve(&query, LIMIT).expect("retrieve");
        let pages: Vec<&str> = excerpts.iter().map(|e| e.page.as_str()).collect();
        let hit = |n: usize| {
            pages
                .iter()
                .take(n)
                .any(|p| c.expected.iter().any(|e| e == p))
        };
        first += usize::from(hit(1));
        any += usize::from(hit(LIMIT));
        let ok = hit(TOP);
        top += usize::from(ok);

        let mut unique: Vec<&str> = Vec::new();
        for p in &pages {
            if !unique.contains(p) {
                unique.push(p);
            }
        }
        let line = format!("{:<44} -> {}", c.question, unique.join(", "));
        println!("{} {line}", if ok { "ok  " } else { "MISS" });
        if !ok {
            misses.push(format!("{line}   (expected {})", c.expected.join(" or ")));
        }
    }

    let rate = |k: usize, of: usize| k as f64 / of.max(1) as f64;
    say(&format!(
        "{} on {}: {top}/{n} in top {TOP} ({:.0}%), {first}/{n} first, {any}/{n} in top {LIMIT}; {} not applicable; kinds {kind_ok}/{kind_total}",
        set.0,
        db.display(),
        100.0 * rate(top, n),
        cases.len() - n,
    ));
    for m in &misses {
        say(&format!("  {m}"));
    }
    assert!(
        rate(top, n) >= min_hit_rate,
        "{}: hit rate {top}/{n} is below {min_hit_rate}",
        set.0
    );
    assert!(
        rate(kind_ok, kind_total) >= MIN_KIND_RATE,
        "{}: kind accuracy {kind_ok}/{kind_total} is below {MIN_KIND_RATE}",
        set.0
    );
}

#[test]
fn question_set_finds_expected_pages() {
    run_set(MAIN_SET, 0.9);
}

#[test]
fn heldout_set_finds_expected_pages() {
    run_set(HELDOUT_SET, 0.85);
}
