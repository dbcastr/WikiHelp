//! Builds the WikiHelp wiki database from the Terraria wiki ZIM (PLAN steps 2–5).
//!
//! ```text
//! ingest <zim> [--out data/wiki.db]        full build
//! ingest --fixture [<zim>] [--out PATH]    small test database (data/fixture.db)
//! ingest <zim> --stats                     header and entry counts
//! ingest <zim> --dump <path>               raw HTML of a page
//! ingest <zim> --show <path>               cleaned sections and recipes of a page
//! ingest <zim> --survey                    parse every page, report cleaning/recipe stats
//! ```
//!
//! Relative `--out` paths and the defaults are resolved against the workspace root (the
//! nearest parent folder whose Cargo.toml has a `[workspace]` table), so `cargo run -p ingest`
//! writes to `<workspace>/data/` from any folder.

mod build;
mod corpus;
mod inspect;

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use clap::Parser;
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

    /// Print the ZIM header and entry counts.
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
    let zim = Zim::open(&zim_path).with_context(|| format!("opening {}", zim_path.display()))?;

    if cli.stats {
        return inspect::stats(&zim);
    }
    if let Some(p) = &cli.dump {
        return inspect::dump(&zim, p);
    }
    if let Some(p) = &cli.show {
        return inspect::show(&zim, p);
    }
    if cli.survey {
        return inspect::survey(&zim);
    }
    if cli.list {
        return inspect::list(&zim);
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
    let source_file = zim_path
        .file_name()
        .map(|f| f.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mode = if cli.fixture {
        build::Mode::Fixture
    } else {
        build::Mode::Full
    };
    build::run(&zim, &source_file, &out, mode)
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
