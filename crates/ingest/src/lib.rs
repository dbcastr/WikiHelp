//! Builds the WikiHelp wiki database (SQLite) from the Terraria wiki ZIM (PLAN steps 2–5).
//!
//! The desktop app calls [`build_database`] on a background thread during first-run setup; the
//! `ingest` command-line tool (feature `cli`, on by default) calls the same function. The
//! library never prints: everything it has to say comes back as [`Progress`] reports, a
//! [`BuildSummary`] or a [`wikihelp_core::Error`].
//!
//! ```no_run
//! use std::sync::atomic::AtomicBool;
//! # fn main() -> wikihelp_core::Result<()> {
//! let cancel = AtomicBool::new(false); // set it from another thread to stop the build
//! let summary = ingest::build_database(
//!     "terraria.wiki.gg_en_all_full_2026-10.zim".as_ref(),
//!     "data/wiki.db".as_ref(),
//!     &|p: ingest::Progress| println!("{:>3}% {}", p.percent(), p.phase.label()),
//!     &cancel,
//! )?;
//! println!("{} pages in {:?}", summary.pages, summary.elapsed);
//! # Ok(()) }
//! ```

mod build;
mod corpus;
mod error;
#[cfg(feature = "cli")]
#[doc(hidden)]
pub mod inspect;
mod progress;
mod source;

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

pub use build::FIXTURE_PAGES;
pub use progress::{Phase, Progress};
pub use source::ZimInfo;

use build::Mode;
use error::{BuildError, io_context};
use progress::Reporter;

/// What a finished build wrote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildSummary {
    /// Rows in each table.
    pub pages: usize,
    pub sections: usize,
    pub aliases: usize,
    pub recipes: usize,
    pub recipe_ingredients: usize,
    pub vocabulary: usize,
    /// Wall-clock time of the whole build.
    pub elapsed: Duration,
    /// Details for a log, one line each: pages left out by reason, redirects that lead
    /// outside the database, old names found.
    pub notes: Vec<String>,
}

/// Builds the wiki database at `out` from the Terraria wiki ZIM at `zim`.
///
/// **Checks first.** The file must be the English Terraria wiki from terraria.wiki.gg (any
/// snapshot date), judged by its ZIM metadata; see [`check_zim`] for the errors.
///
/// **Progress.** `progress` is called on the calling thread, at the start of each [`Phase`]
/// and then at most every 250 ms, and once more at 100 % when the build has succeeded. Turn a
/// report into one bar with [`Progress::fraction`] or [`Progress::percent`]. A full build of
/// the 2026-10 wiki takes about 6 s in a release build on a 12-thread desktop PC (about 80 s
/// in a debug build); nearly all of it is parsing pages, which uses every core.
///
/// One build per `out` at a time (two would share the temporary file).
///
/// **Cancel.** Setting `cancel` (from any thread) stops the build within a fraction of a
/// second, in every phase including the parallel page parsing and the final SQL statements;
/// the build then returns [`wikihelp_core::Error::Cancelled`]. Clearing the flag later has no
/// effect on a build that already stopped.
///
/// **Files.** The database is written to `<out>.tmp` (e.g. `wiki.db.tmp`) next to `out`,
/// creating the folder if needed, and moved over `out` only once complete. On failure or
/// cancel an existing `out` is untouched and the temporary file is removed. On Windows the
/// move fails while another program (or this one) has `out` open: close it first; the build
/// retries for about five seconds and then fails with an `Io` error.
///
/// **Errors** ([`wikihelp_core::Error`]):
/// - `Io`: `zim` is missing or unreadable, or `out` can't be written or replaced.
/// - `Other`: `zim` isn't a ZIM file, isn't the English Terraria wiki, is cut short or damaged.
///   The message is written for the user, e.g. `This file isn't the Terraria wiki (it's
///   "Wikipedia").`
/// - `Database`: SQLite failed (e.g. the disk is full).
/// - `Cancelled`: `cancel` was set.
///
/// Uses the global rayon thread pool for parsing; never prints.
pub fn build_database(
    zim: &Path,
    out: &Path,
    progress: &(dyn Fn(Progress) + Sync),
    cancel: &AtomicBool,
) -> wikihelp_core::Result<BuildSummary> {
    build(zim, out, Mode::Full, progress, cancel).map_err(Into::into)
}

/// Builds the small fixture database (the [`FIXTURE_PAGES`], their recipes and every alias
/// that leads to them) for tests. Same contract as [`build_database`]. Development only: the
/// app does not use it.
pub fn build_fixture_database(
    zim: &Path,
    out: &Path,
    progress: &(dyn Fn(Progress) + Sync),
    cancel: &AtomicBool,
) -> wikihelp_core::Result<BuildSummary> {
    build(zim, out, Mode::Fixture, progress, cancel).map_err(Into::into)
}

/// Checks that `zim` is the English Terraria wiki without building anything (it reads only
/// the header and metadata, so it is quick). The same check starts [`build_database`].
///
/// Errors: `Io` when the file is missing or unreadable; `Other` with a message for the user
/// when it isn't a ZIM file ("This file isn't a ZIM file."), isn't the Terraria wiki
/// ("This file isn't the Terraria wiki (it's \"…\")."), is another Terraria wiki or language,
/// is the "mini" version that keeps only the start of each page, or is cut short ("The wiki
/// file is incomplete; the download may not have finished.").
pub fn check_zim(zim: &Path) -> wikihelp_core::Result<ZimInfo> {
    Ok(source::open_wiki(zim)?.1)
}

fn build(
    zim_path: &Path,
    out: &Path,
    mode: Mode,
    progress: &(dyn Fn(Progress) + Sync),
    cancel: &AtomicBool,
) -> Result<BuildSummary, BuildError> {
    let t0 = Instant::now();
    let mut rep = Reporter::new(progress, cancel);
    rep.check()?;
    let (zim, _) = source::open_wiki(zim_path)?;
    let source_file = zim_path
        .file_name()
        .map(|f| f.to_string_lossy().into_owned())
        .unwrap_or_default();

    let tmp = temp_path(out)?;
    if let Some(dir) = out.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir)
            .map_err(|e| io_context(e, format_args!("creating {}", dir.display())))?;
    }
    // A leftover from a build that was killed.
    match std::fs::remove_file(&tmp) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            return Err(io_context(
                e,
                format_args!("removing the old {}", tmp.display()),
            ));
        }
        _ => {}
    }
    // Removes the temporary file on every way out, errors and panics included (after the
    // build has closed it). After a successful move there is nothing left to remove.
    let _cleanup = RemoveOnDrop(&tmp);

    let mut summary = build::run(&zim, &source_file, &tmp, mode, &mut rep)?;
    rep.check()?;
    build::replace_file(&tmp, out, cancel)?;
    rep.complete();
    summary.elapsed = t0.elapsed();
    Ok(summary)
}

/// `<out>.tmp`, next to `out`.
fn temp_path(out: &Path) -> Result<PathBuf, BuildError> {
    let name = out.file_name().ok_or_else(|| {
        BuildError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("{}: not a file path", out.display()),
        ))
    })?;
    let mut tmp = name.to_os_string();
    tmp.push(".tmp");
    Ok(out.with_file_name(tmp))
}

struct RemoveOnDrop<'a>(&'a Path);

impl Drop for RemoveOnDrop<'_> {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(self.0);
    }
}
