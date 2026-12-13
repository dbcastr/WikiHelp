//! Builds the WikiHelp wiki database from the Terraria wiki ZIM (PLAN steps 2–5).
//!
//! ```text
//! ingest <zim> [--out data/wiki.db]        full build
//! ingest --fixture [<zim>] [--out PATH]    small test database (data/fixture.db)
//! ingest <zim> --stats                     header, metadata and entry counts
//! ingest <zim> --dump <path>               raw HTML of a page
//! ingest <zim> --show <path>               cleaned sections and recipes of a page
//! ingest <zim> --survey                    parse every page, report cleaning/recipe stats
//! ```
//!
//! Relative `--out` paths and the defaults are resolved against the workspace root (the
//! nearest parent folder whose Cargo.toml has a `[workspace]` table), so `cargo run -p ingest`
//! writes to `<workspace>/data/` from any folder.
//!
//! The builds run through the library ([`ingest::build_database`]); this tool only prints its
//! progress reports and summary.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use clap::Parser;
use ingest::{BuildSummary, Phase, Progress, inspect};
use wiki::Zim;
use wikihelp_core::paths::{DB_FILE, DEV_DATA_DIR, FIXTURE_DB_FILE};

#[derive(Parser)]
#[command(about = "Builds the WikiHelp SQLite database from the Terraria wiki ZIM")]
struct Cli {
    /// Path to the wiki ZIM file. Optional with --fixture when the workspace root holds
    /// exactly one .zim file.
    zim: Option<PathBuf>,

    /// Output database. Defaults to data/wiki.db, or data/fixture.db with --fixture.
    #[arg(long, value_name = "PATH")]
    out: Option<PathBuf>,

    /// Build the small fixture database from a fixed list of pages.
    #[arg(long)]
    fixture: bool,

    /// Print the ZIM header, metadata and entry counts.
    #[arg(long, conflicts_with_all = ["fixture", "dump", "show", "survey"])]
    stats: bool,

    /// Print the raw HTML of a page (ZIM path, e.g. Terra_Blade).
    #[arg(long, value_name = "PATH", conflicts_with_all = ["fixture", "show", "survey"])]
    dump: Option<String>,

    /// Print the cleaned sections and recipes of a page (ZIM path).
    #[arg(long, value_name = "PATH", conflicts_with_all = ["fixture", "survey"])]
    show: Option<String>,

    /// Parse every page and print cleaning and recipe statistics.
    #[arg(long, conflicts_with = "fixture")]
    survey: bool,

    /// List every HTML page and redirect (path and title).
    #[arg(long, conflicts_with_all = ["fixture", "dump", "show", "survey", "stats"])]
    list: bool,
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let root = workspace_root();

    let zim_path = match (&cli.zim, cli.fixture) {
        (Some(p), _) => p.clone(),
        (None, true) => find_zim(&root)?,
        (None, false) => bail!("give the path to the wiki .zim file (see --help)"),
    };

    if cli.stats || cli.dump.is_some() || cli.show.is_some() || cli.survey || cli.list {
        let zim =
            Zim::open(&zim_path).with_context(|| format!("opening {}", zim_path.display()))?;
        return if cli.stats {
            inspect::stats(&zim)
        } else if let Some(p) = &cli.dump {
            inspect::dump(&zim, p)
        } else if let Some(p) = &cli.show {
            inspect::show(&zim, p)
        } else if cli.survey {
            inspect::survey(&zim)
        } else {
            inspect::list(&zim)
        };
    }

    let default_name = if cli.fixture {
        FIXTURE_DB_FILE
    } else {
        DB_FILE
    };
    let out = match cli.out {
        Some(p) if p.is_absolute() => p,
        Some(p) => root.join(p),
        None => root.join(DEV_DATA_DIR).join(default_name),
    };
    let build = if cli.fixture {
        ingest::build_fixture_database
    } else {
        ingest::build_database
    };
    let printer = ProgressPrinter::new();
    let never = AtomicBool::new(false);
    let summary = build(&zim_path, &out, &|p| printer.print(p), &never)?;
    print_summary(&out, &summary);
    Ok(())
}

/// Prints progress to stderr: each phase as it starts, then a line every few seconds.
struct ProgressPrinter {
    start: Instant,
    /// Phase and time of the last line printed.
    last: Mutex<Option<(Phase, Instant)>>,
}

impl ProgressPrinter {
    const EVERY: Duration = Duration::from_secs(2);

    fn new() -> Self {
        Self {
            start: Instant::now(),
            last: Mutex::new(None),
        }
    }

    fn print(&self, p: Progress) {
        let mut last = self.last.lock().unwrap_or_else(|e| e.into_inner());
        let due = match *last {
            Some((phase, at)) => phase != p.phase || at.elapsed() >= Self::EVERY,
            None => true,
        };
        if due {
            eprintln!(
                "  {:>3}%  {:<32} {:>6}/{:<6} ({:.1}s)",
                p.percent(),
                p.phase.label(),
                p.done,
                p.total,
                self.start.elapsed().as_secs_f64()
            );
            *last = Some((p.phase, Instant::now()));
        }
    }
}

fn print_summary(out: &Path, s: &BuildSummary) {
    for note in &s.notes {
        eprintln!("  {note}");
    }
    let size = std::fs::metadata(out).map(|m| m.len()).unwrap_or(0);
    println!(
        "wrote {} in {:.1}s ({:.1} MB)",
        out.display(),
        s.elapsed.as_secs_f64(),
        size as f64 / 1e6
    );
    for (table, n) in [
        ("pages", s.pages),
        ("sections", s.sections),
        ("aliases", s.aliases),
        ("recipes", s.recipes),
        ("recipe_ingredients", s.recipe_ingredients),
        ("vocabulary", s.vocabulary),
    ] {
        println!("{n:>9}  {table}");
    }
}

/// The nearest folder at or above the current one whose Cargo.toml declares a workspace;
/// the current folder if there is none.
fn workspace_root() -> PathBuf {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    for dir in cwd.ancestors() {
        let manifest = dir.join("Cargo.toml");
        if std::fs::read_to_string(&manifest).is_ok_and(|s| s.contains("[workspace]")) {
            return dir.to_path_buf();
        }
    }
    cwd
}

/// The single .zim file in `dir`.
fn find_zim(dir: &Path) -> Result<PathBuf> {
    let mut found: Vec<PathBuf> = std::fs::read_dir(dir)?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|x| x.eq_ignore_ascii_case("zim")))
        .collect();
    match found.len() {
        1 => Ok(found.remove(0)),
        0 => bail!("no .zim file in {}; pass its path", dir.display()),
        _ => bail!("several .zim files in {}; pass one", dir.display()),
    }
}
