//! Title sweeps: retrieval gates that apply a question template to every page title in the
//! database and count the titles that go wrong. Each template is its own test with a
//! failure threshold, so a change that fixes some questions but breaks others is caught.
//!
//! Runs against `data/fixture.db` by default (a quick smoke run over its 20 pages). The real
//! gate is the full wiki, best run in release mode:
//!
//! ```text
//! WIKIHELP_DB=data/wiki.db cargo test --release -p answer --test title_sweeps -- --nocapture
//! ```
//!
//! Titles left out everywhere: "may refer to" pages, titles shared by two pages or used as
//! another page's alias (they can't name one page), titles made only of generic words, and
//! titles longer than six words (the longest name retrieval looks for).

use std::io::Write;
use std::path::{Path, PathBuf};

use answer::WikiRetriever;
use answer::text::{is_entity_stop_word, tokens};
use rusqlite::{Connection, OpenFlags};
use wikihelp_core::Retriever;
use wikihelp_core::paths::{DEV_DATA_DIR, FIXTURE_DB_FILE};

const MAX_NAME_WORDS: usize = 6;

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join("..")
}

fn database() -> Option<PathBuf> {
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
        Some(path)
    } else {
        say(&format!(
            "SKIPPED title sweeps: {} not found (build it with `cargo run -p ingest -- --fixture`, or set WIKIHELP_DB)",
            path.display()
        ));
        None
    }
}

fn say(msg: &str) {
    let _ = writeln!(std::io::stderr(), "{msg}");
}

/// Titles that can name exactly one page. `kinds` limits them to vocabulary kinds (boss,
/// event, biome) when given.
fn titles(db: &Path, kinds: Option<&[&str]>) -> Vec<String> {
    let conn = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let kind_filter = match kinds {
        Some(kinds) => format!(
            "AND p.title IN (SELECT term FROM vocabulary WHERE kind IN ({}))",
            kinds
                .iter()
                .map(|k| format!("'{k}'"))
                .collect::<Vec<_>>()
                .join(",")
        ),
        None => String::new(),
    };
    let sql = format!(
        "SELECT p.title FROM pages p JOIN sections s ON s.page_id = p.id AND s.ord = 0
         WHERE instr(substr(s.text, 1, 200), 'may refer to') = 0
           AND p.title NOT LIKE '%(disambiguation)'
           AND p.title_norm NOT IN (SELECT title_norm FROM pages GROUP BY title_norm HAVING count(*) > 1)
           AND p.title_norm NOT IN (SELECT alias_norm FROM aliases a WHERE a.page_id <> p.id)
           {kind_filter}
         ORDER BY p.title"
    );
    let mut stmt = conn.prepare(&sql).unwrap();
    let all: Vec<String> = stmt
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    all.into_iter()
        .filter(|t| {
            let words = tokens(t);
            !words.is_empty()
                && words.len() <= MAX_NAME_WORDS
                && !words.iter().all(|w| is_entity_stop_word(w))
        })
        .collect()
}

/// Applies `check` to every title (except `skip`) and fails when more than `max_rate` of
/// them go wrong. `check` returns `None` when fine, or what came back instead.
fn sweep(
    name: &str,
    kinds: Option<&[&str]>,
    skip: &[&str],
    max_rate: f64,
    check: impl Fn(&WikiRetriever, &str) -> Option<String>,
) {
    let Some(db) = database() else { return };
    let retriever = WikiRetriever::open(&db).expect("open the wiki database");
    let mut checked = 0;
    let mut failed = Vec::new();
    for title in titles(&db, kinds) {
        if skip.contains(&title.as_str()) {
            continue;
        }
        checked += 1;
        if let Some(got) = check(&retriever, &title) {
            failed.push(format!("{title} -> {got}"));
        }
    }
    say(&format!(
        "sweep \"{name}\" on {}: {} of {checked} titles failed",
        db.display(),
        failed.len()
    ));
    for f in &failed {
        say(&format!("  {f}"));
    }
    assert!(
        failed.len() as f64 <= max_rate * checked as f64,
        "sweep \"{name}\": {} of {checked} titles failed (allowed {:.1}%)",
        failed.len(),
        max_rate * 100.0
    );
}

fn pages(retriever: &WikiRetriever, question: &str, top: usize) -> Vec<String> {
    retriever
        .retrieve(question, 6)
        .unwrap()
        .into_iter()
        .take(top)
        .map(|e| e.page)
        .collect()
}

/// A trailing everyday word must not turn a name into another ("wall of flesh fast" once
/// became Wall of Flesh Mask): the page must be among the excerpts.
#[test]
fn sweep_get_title_fast() {
    sweep("how do I get {t} fast", None, &[], 0.0, |r, t| {
        let got = pages(r, &format!("how do I get {t} fast"), 6);
        (!got.iter().any(|p| p == t)).then(|| format!("{got:?}"))
    });
}

/// A correct name followed by a short word keeps its page ("Soul of Flight vs zenith" once
/// gave Soul of Light).
#[test]
fn sweep_title_vs_zenith() {
    sweep("{t} vs zenith", None, &["Zenith"], 0.001, |r, t| {
        let named = r.named_pages(&format!("{t} vs zenith")).unwrap();
        (named.first().map(String::as_str) != Some(t)).then(|| format!("{named:?}"))
    });
}

/// A correct name at the end of a question keeps its page.
#[test]
fn sweep_zenith_vs_title() {
    sweep("zenith vs {t}", None, &["Zenith"], 0.001, |r, t| {
        let named = r.named_pages(&format!("zenith vs {t}")).unwrap();
        (!named.iter().any(|n| n == t)).then(|| format!("{named:?}"))
    });
}

/// A boss, event or biome stays the subject when a weapon is named after it.
#[test]
fn sweep_beat_title_with_a_minishark() {
    sweep(
        "how do I beat {t} with a minishark",
        Some(&["boss", "event", "biome"]),
        &["Minishark"],
        0.0,
        |r, t| {
            let got = pages(r, &format!("how do I beat {t} with a minishark"), 2);
            (!got.iter().any(|p| p == t)).then(|| format!("{got:?}"))
        },
    );
}

/// "Farming X" is about X, not the farming guide.
#[test]
fn sweep_farming_title() {
    sweep("farming {t}", None, &[], 0.001, |r, t| {
        let got = pages(r, &format!("farming {t}"), 2);
        (!got.iter().any(|p| p == t)).then(|| format!("{got:?}"))
    });
}
