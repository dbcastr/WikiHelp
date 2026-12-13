//! Ask WikiHelp typed questions from the command line (PLAN step 7 and 8 checks).
//!
//! ```text
//! cargo run -p answer --example ask -- "how do I craft the terra blade"
//! cargo run -p answer --example ask                  # one question per line; follow-ups work
//! cargo run -p answer --example ask -- --retrieve-only "where do I find hermes boots"
//! ```
//!
//! Options:
//! - `--db PATH`          wiki database (default `data/wiki.db`, else `data/fixture.db`)
//! - `--stage-file PATH`  saved stage (default `data/stage.json`)
//! - `--retrieve-only`    print the excerpts and skip Claude (free, no key needed)
//! - `--limit N`          excerpts per question (default 6)
//!
//! Interactive commands: `:stage` shows the saved stage, `:stage <label>` sets it,
//! `:stage clear` resets it, `:quit` exits.
//!
//! Needs `ANTHROPIC_API_KEY` in the environment unless `--retrieve-only` is given. Every
//! question that is not answered from the cache is one paid API call (Haiku).

use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use answer::prompt::kind_name;
use answer::{AnswererConfig, ClaudeConfig, HttpClaude, WikiAnswerer, WikiRetriever, classify};
use wikihelp_core::paths::{DB_FILE, DEV_DATA_DIR, FIXTURE_DB_FILE};
use wikihelp_core::{Answerer, Retriever, Stage};

struct Options {
    db: Option<PathBuf>,
    stage_file: Option<PathBuf>,
    retrieve_only: bool,
    limit: usize,
    question: Vec<String>,
}

fn parse_args() -> Result<Options, String> {
    let mut o = Options {
        db: None,
        stage_file: None,
        retrieve_only: false,
        limit: AnswererConfig::default().excerpt_limit,
        question: Vec::new(),
    };
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--db" => o.db = Some(args.next().ok_or("--db needs a path")?.into()),
            "--stage-file" => {
                o.stage_file = Some(args.next().ok_or("--stage-file needs a path")?.into())
            }
            "--retrieve-only" => o.retrieve_only = true,
            "--limit" => {
                o.limit = args
                    .next()
                    .and_then(|n| n.parse().ok())
                    .ok_or("--limit needs a number")?
            }
            "-h" | "--help" => return Err(String::new()),
            _ => o.question.push(a),
        }
    }
    Ok(o)
}

fn dev_data() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join(DEV_DATA_DIR)
}

fn default_db() -> PathBuf {
    let full = dev_data().join(DB_FILE);
    if full.is_file() {
        full
    } else {
        dev_data().join(FIXTURE_DB_FILE)
    }
}

const USAGE: &str =
    "usage: ask [--db PATH] [--stage-file PATH] [--retrieve-only] [--limit N] [question]";

#[tokio::main]
async fn main() {
    let o = match parse_args() {
        Ok(o) => o,
        Err(msg) => {
            if !msg.is_empty() {
                eprintln!("{msg}");
            }
            eprintln!("{USAGE}");
            std::process::exit(2);
        }
    };
    let db = o.db.clone().unwrap_or_else(default_db);
    let retriever = match WikiRetriever::open(&db) {
        Ok(r) => Arc::new(r),
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(1);
        }
    };
    eprintln!("wiki database: {}", db.display());

    let one_shot = (!o.question.is_empty()).then(|| o.question.join(" "));
    if o.retrieve_only {
        match one_shot {
            Some(q) => show_excerpts(retriever.as_ref(), &q, o.limit),
            None => for_each_line(|q| {
                show_excerpts(retriever.as_ref(), q, o.limit);
                true
            }),
        }
        return;
    }

    let claude = match HttpClaude::from_env(ClaudeConfig::default()) {
        Ok(c) => Arc::new(c),
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(1);
        }
    };
    let stage_file = o
        .stage_file
        .clone()
        .unwrap_or_else(|| dev_data().join("stage.json"));
    let config = AnswererConfig {
        excerpt_limit: o.limit,
        ..AnswererConfig::default()
    };
    let answerer = match WikiAnswerer::new(retriever, claude, &stage_file, config) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(1);
        }
    };
    eprintln!("saved stage file: {}", stage_file.display());

    match one_shot {
        Some(q) => ask(&answerer, &q).await,
        None => {
            let stdin = std::io::stdin();
            loop {
                print!("> ");
                let _ = std::io::stdout().flush();
                let mut line = String::new();
                if stdin.lock().read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                let q = line.trim();
                match q {
                    "" => continue,
                    ":quit" | ":q" => break,
                    ":stage" => println!("stage: {}", stage_label(answerer.stage())),
                    ":stage clear" => {
                        report(answerer.set_stage(None));
                        println!("stage cleared");
                    }
                    _ if q.starts_with(":stage ") => {
                        let label = q[":stage ".len()..].trim().to_owned();
                        report(answerer.set_stage(Some(Stage { label })));
                        println!("stage: {}", stage_label(answerer.stage()));
                    }
                    _ => ask(&answerer, q).await,
                }
            }
        }
    }
}

fn report(r: wikihelp_core::Result<()>) {
    if let Err(e) = r {
        eprintln!("error: {e}");
    }
}

fn stage_label(stage: Option<Stage>) -> String {
    stage.map_or_else(|| "(none)".into(), |s| s.label)
}

fn for_each_line(mut f: impl FnMut(&str) -> bool) {
    let stdin = std::io::stdin();
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        let q = line.trim();
        if q.is_empty() {
            continue;
        }
        if q == ":quit" || !f(q) {
            break;
        }
    }
}

fn show_excerpts(retriever: &dyn Retriever, question: &str, limit: usize) {
    println!("Q: {question}  [{}]", kind_name(classify(question)));
    match retriever.retrieve(question, limit) {
        Ok(excerpts) if excerpts.is_empty() => println!("   (no excerpts)"),
        Ok(excerpts) => {
            for (i, e) in excerpts.iter().enumerate() {
                let text: String = e.text.chars().take(160).collect();
                println!(
                    "  {}. [{:?}] {} / {}: {}",
                    i + 1,
                    e.kind,
                    e.page,
                    e.heading.as_deref().unwrap_or("-"),
                    text.replace('\n', " / ")
                );
            }
        }
        Err(e) => println!("   error: {e}"),
    }
    println!();
}

async fn ask(answerer: &WikiAnswerer, question: &str) {
    let started = Instant::now();
    match answerer.ask(question).await {
        Ok(a) => {
            println!("{}", a.text);
            println!(
                "   [{} | gate: {} | found: {} | sources: {} | {} | {:.2} s]",
                kind_name(a.kind),
                a.gate.as_deref().unwrap_or("-"),
                if a.found { "yes" } else { "no" },
                if a.sources.is_empty() {
                    "-".to_owned()
                } else {
                    a.sources.join(", ")
                },
                if a.from_cache { "cached" } else { "API" },
                started.elapsed().as_secs_f32()
            );
            if let Some(stage) = a.stage_update {
                println!("   [stage saved: {}]", stage.label);
            }
        }
        Err(e) => println!("error: {e}"),
    }
    println!();
}
