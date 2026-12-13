//! Live checks against the real Claude API (PLAN steps 7, 8 and 16). Most cost money, so they are
//! ignored by default and only run by hand:
//!
//! ```text
//! cargo test -p answer --test live_api -- --ignored --nocapture
//! ```
//!
//! They need `ANTHROPIC_API_KEY` and the fixture database (`cargo run -p ingest -- --fixture`);
//! set `WIKIHELP_DB` to use another database. Each answer test makes one to three Haiku calls;
//! the key check uses the free list-models endpoint (step 16).

use std::path::{Path, PathBuf};
use std::sync::Arc;

use answer::{AnswererConfig, ClaudeConfig, HttpClaude, WikiAnswerer, WikiRetriever};
use wikihelp_core::paths::{DEV_DATA_DIR, FIXTURE_DB_FILE};
use wikihelp_core::{Answerer, Error, QuestionKind};

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join("..")
}

fn answerer(name: &str) -> WikiAnswerer {
    assert!(
        std::env::var("ANTHROPIC_API_KEY").is_ok_and(|k| !k.trim().is_empty()),
        "set ANTHROPIC_API_KEY to run the live tests"
    );
    let db = match std::env::var_os("WIKIHELP_DB") {
        Some(p) if Path::new(&p).is_absolute() => PathBuf::from(p),
        Some(p) => workspace_root().join(p),
        None => workspace_root().join(DEV_DATA_DIR).join(FIXTURE_DB_FILE),
    };
    let retriever = Arc::new(WikiRetriever::open(&db).expect("wiki database"));
    let claude = Arc::new(HttpClaude::from_env(ClaudeConfig::default()).unwrap());
    let stage_dir =
        std::env::temp_dir().join(format!("wikihelp-live-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&stage_dir);
    WikiAnswerer::new(
        retriever,
        claude,
        stage_dir.join("stage.json"),
        AnswererConfig::default(),
    )
    .unwrap()
}

#[tokio::test]
#[ignore = "live API"]
async fn recipe_answer_is_ingredients_and_station_only() {
    let a = answerer("recipe");
    let answer = a.ask("How do I craft the Terra Blade?").await.unwrap();
    println!("{answer:#?}");
    assert!(answer.found);
    assert_eq!(answer.kind, QuestionKind::Recipe);
    let text = answer.text.to_lowercase();
    assert!(text.contains("broken hero sword"), "{}", answer.text);
    assert!(text.contains("anvil"), "{}", answer.text);
    assert!(
        answer.text.lines().count() <= 3,
        "too long: {}",
        answer.text
    );
    assert!(
        answer.gate.is_some(),
        "a Terra Blade has a progression gate"
    );
}

#[tokio::test]
#[ignore = "live API"]
async fn follow_up_and_cache() {
    let a = answerer("follow-up");
    let first = a.ask("What are Hermes Boots?").await.unwrap();
    println!("{first:#?}");
    let follow = a.ask("where do I find that?").await.unwrap();
    println!("{follow:#?}");
    assert!(follow.found, "{}", follow.text);
    assert!(
        follow.text.to_lowercase().contains("chest"),
        "{}",
        follow.text
    );

    let again = a.ask("what are hermes boots").await.unwrap();
    assert!(again.from_cache);
}

#[tokio::test]
#[ignore = "live API"]
async fn stage_is_detected_and_used_for_what_next() {
    let a = answerer("stage");
    let said = a.ask("I just beat Skeletron").await.unwrap();
    println!("{said:#?}");
    let stage = said.stage_update.expect("stage detected");
    assert!(
        stage.label.to_lowercase().contains("skeletron"),
        "{}",
        stage.label
    );
    assert_eq!(a.stage(), Some(stage));

    let next = a.ask("What should I do next?").await.unwrap();
    println!("{next:#?}");
    assert_eq!(next.kind, QuestionKind::WhatNext);
    assert!(next.found);
    assert!(!next.from_cache);
}

#[tokio::test]
#[ignore = "live API"]
async fn says_it_does_not_know() {
    let a = answerer("dont-know");
    let answer = a
        .ask("What is the airspeed velocity of an unladen swallow?")
        .await
        .unwrap();
    println!("{answer:#?}");
    assert!(!answer.found);
    assert!(answer.sources.is_empty());
}

#[tokio::test]
#[ignore = "live API"]
async fn key_check_accepts_the_real_key_and_rejects_a_bogus_one() {
    let key =
        std::env::var("ANTHROPIC_API_KEY").expect("set ANTHROPIC_API_KEY to run the live tests");
    // No stored key: check_key uses only the key it is given.
    let claude = HttpClaude::new(ClaudeConfig::default(), None).unwrap();
    claude.check_key(&key).await.unwrap();

    let err = claude
        .check_key("sk-ant-api03-not-a-real-key")
        .await
        .unwrap_err();
    println!("{err:?}");
    assert!(matches!(err, Error::Api { status: 401, .. }), "{err:?}");
}
