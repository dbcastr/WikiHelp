//! Writes the SQLite database (PLAN step 5): pages, sections (+ FTS5), aliases, recipes and
//! vocabulary, using the schema from `wikihelp_core::schema`.
//!
//! [`run`] writes a fresh database file; `lib.rs` points it at a temporary file and moves that
//! over the real one only when the build succeeds, so readers never see a half-built file.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, ErrorCode, params};
use wiki::{Entry, EntryKind, Page, Zim, display_title, parse_page, vocabulary_kind};
use wikihelp_core::schema::{SCHEMA_VERSION, SOURCE_TERRARIA, SQL};
use wikihelp_core::{Recipe, normalize_name};

use crate::BuildSummary;
use crate::corpus::{self, CONTENT_NS, Index, Parsed, for_each_page};
use crate::error::{BuildError, Result};
use crate::progress::{Phase, Reporter};

/// Pages of the fixture database, by wiki title. Other agents write tests against this list:
/// change it only together with them.
pub const FIXTURE_PAGES: &[&str] = &[
    "Zenith",
    "Terra Blade",
    "Night's Edge",
    "True Night's Edge",
    "Broken Hero Sword",
    "Hellstone Bar",
    "Molten Pickaxe",
    "Hermes Boots",
    "Wooden Arrow",
    "Torch",
    "Eye of Cthulhu",
    "Skeletron",
    "Wall of Flesh",
    "Plantera",
    "Moon Lord",
    "Guide:Walkthrough",
    "Hardmode",
    "The Dungeon",
    "Mythril Anvil",
    "Guide",
];

/// Longest chain of ZIM redirects plus soft (meta refresh) redirects followed for one name.
const MAX_HOPS: usize = 8;
/// Clusters decompressed and parsed in parallel per batch.
const CLUSTERS_PER_BATCH: usize = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Full,
    Fixture,
}

/// Steps of [`Phase::Finishing`]: full-text index, commit and statistics, moving the file.
pub(crate) const FINISH_STEPS: usize = 3;

/// Builds the database at `path` (a new file) from `zim`. Leaves the final
/// [`Phase::Finishing`] step (moving the file into place) to the caller. The summary's
/// `elapsed` is left at zero.
pub(crate) fn run(
    zim: &Zim,
    source_file: &str,
    path: &Path,
    mode: Mode,
    rep: &mut Reporter,
) -> Result<BuildSummary> {
    let mut notes = Vec::new();
    rep.start(Phase::Reading, zim.entry_count() as usize)?;
    let index = Index::read(zim, |done| rep.update(done))?;
    let cancel = rep.cancel_flag();
    let mut db = Db::create(path)?;

    // Soft redirects (HTML stubs with <meta refresh>) by their own path: target path.
    let mut soft: HashMap<String, String> = HashMap::new();
    // Titles of the soft redirect stubs, for aliases.
    let mut soft_titles: Vec<(String, String)> = Vec::new();

    // Pages are counted in clusters (see `corpus::for_each_page`).
    let clusters = corpus::cluster_count(&index.html);
    match mode {
        Mode::Full => {
            rep.start(Phase::Pages, clusters)?;
            let mut excluded: BTreeMap<&str, usize> = BTreeMap::new();
            for_each_page(
                zim,
                &index.html,
                CLUSTERS_PER_BATCH,
                corpus::all,
                cancel,
                |p| {
                    collect_soft(&p, &mut soft, &mut soft_titles);
                    match corpus::exclusion(&p.entry.path, &p.page) {
                        Some(why) => {
                            *excluded.entry(why).or_default() += 1;
                            Ok(())
                        }
                        None => db.add_page(&p.entry, &p.page),
                    }
                },
                |done| rep.update(done),
            )?;
            notes.push(format!(
                "{} HTML entries in {clusters} clusters: {} pages kept, left out {excluded:?}",
                index.html.len(),
                db.page_ids.len()
            ));
        }
        Mode::Fixture => {
            // The fixture pages (one unit each), then a scan of every cluster for soft
            // redirects (which can point at a fixture page from anywhere in the wiki).
            let fixed = FIXTURE_PAGES.len();
            rep.start(Phase::Pages, fixed + clusters)?;
            for (i, &title) in FIXTURE_PAGES.iter().enumerate() {
                rep.update(i)?;
                let (entry, page) = resolve_page(zim, title)?;
                let requested = title.replace(' ', "_");
                if entry.path != requested {
                    notes.push(format!(
                        "fixture: {title} -> {} (closest real page)",
                        display_title(&entry)
                    ));
                }
                if !db.page_ids.contains_key(&entry.path) {
                    db.add_page(&entry, &page)?;
                }
            }
            for_each_page(
                zim,
                &index.html,
                CLUSTERS_PER_BATCH,
                corpus::soft_redirect_stub,
                cancel,
                |p| {
                    collect_soft(&p, &mut soft, &mut soft_titles);
                    Ok(())
                },
                |done| rep.update(fixed + done),
            )?;
        }
    }
    rep.complete();

    // Aliases: ZIM redirects, then soft redirects, resolved to a page in the database; then
    // old names from Legacy: redirects (a second pass over the redirects) and History renames.
    rep.start(
        Phase::Aliases,
        2 * index.redirects.len() + soft_titles.len(),
    )?;
    let mut done = 0usize;
    let mut alias_misses = 0usize;
    for r in &index.redirects {
        done += 1;
        rep.update(done)?;
        match resolve_alias_target(zim, r.clone(), &soft)? {
            Some(path) => match db.page_ids.get(&path).copied() {
                Some(id) => {
                    db.add_alias(&display_title(r), id)?;
                }
                None => alias_misses += 1,
            },
            None => alias_misses += 1,
        }
    }
    for (title, path) in &soft_titles {
        done += 1;
        rep.update(done)?;
        let target = follow_soft(zim, path, &soft)?;
        match target.and_then(|t| db.page_ids.get(&t).copied()) {
            Some(id) => {
                db.add_alias(title, id)?;
                // Soft redirects to item pages are mostly items that share a page
                // ("Blue Torch" -> Torches), unlike ZIM redirects (misspellings, abbreviations).
                // Those to boss or NPC pages are often projectiles or body parts, so skip them.
                if db.page_kinds.get(&id) == Some(&Some("item")) && !title.contains('/') {
                    db.add_term(title, "item");
                }
            }
            None => alias_misses += 1,
        }
    }
    if mode == Mode::Full {
        notes.push(format!(
            "{alias_misses} redirects point outside the article set (skipped)"
        ));
    }
    let legacy = legacy_aliases(zim, &index, &mut db, rep, done)?;
    let renamed = db.history_aliases()?;
    notes.push(format!(
        "old names: {legacy} aliases from Legacy: redirects, {renamed} from History renames"
    ));
    rep.complete();

    let source_date = zim.metadata("Date")?.unwrap_or_default();
    let mut summary = db.finish(source_file, &source_date, rep)?;
    summary.notes = notes;
    Ok(summary)
}

/// Old names that survive only as redirects to an old-gen `Legacy:` page (left out of the
/// database). "Fiery Greatsword" redirects to `Legacy:Fiery_Greatsword`, and the legacy side
/// ties that page to the current article with its own `Legacy:Volcano` redirect. When the
/// names around one Legacy page (its title and everything redirecting to it, without the
/// prefix) match exactly one page in the database, the other names become its aliases.
/// Reports progress per redirect, counting on from `done`. Returns the number of aliases added.
fn legacy_aliases(
    zim: &Zim,
    index: &Index,
    db: &mut Db,
    rep: &mut Reporter,
    mut done: usize,
) -> Result<usize> {
    let mut groups: BTreeMap<String, Vec<&Entry>> = BTreeMap::new();
    for r in &index.redirects {
        done += 1;
        rep.update(done)?;
        if r.path.contains('/') {
            continue; // translations
        }
        let Ok(target) = zim.resolve(r.clone()) else {
            continue;
        };
        if target.path.starts_with(LEGACY) && !db.page_ids.contains_key(&target.path) {
            groups.entry(target.path).or_default().push(r);
        }
    }
    let mut added = 0;
    for (legacy, redirects) in &groups {
        let own = legacy.trim_start_matches(LEGACY);
        let mut matches: Vec<i64> = std::iter::once(own)
            .chain(redirects.iter().map(|r| r.path.trim_start_matches(LEGACY)))
            .filter_map(|p| db.page_ids.get(p).copied())
            .collect();
        matches.sort_unstable();
        matches.dedup();
        let [page] = matches[..] else {
            continue; // no current article, or ambiguous
        };
        let mut names = vec![own.replace('_', " ")];
        names.extend(
            redirects
                .iter()
                .filter(|r| !r.path.starts_with(LEGACY))
                .map(|r| display_title(r)),
        );
        for name in names {
            if db.add_alias(&name, page)? {
                added += 1;
            }
        }
    }
    Ok(added)
}

const LEGACY: &str = "Legacy:";

/// Whether a section heading is a History section ("History", "Notes > History").
fn is_history(heading: &str) -> bool {
    heading.rsplit(" > ").next() == Some("History")
}

/// Renames in History text: "Renamed from Fiery Greatsword to Volcano." gives
/// ("Fiery Greatsword", "Volcano"). Only short, capitalized names are taken.
fn renames(text: &str) -> Vec<(String, String)> {
    const MARKS: [&str; 2] = ["Renamed from ", "renamed from "];
    let clean = |s: &str| {
        s.trim()
            .trim_matches(|c| matches!(c, '"' | '\u{201c}' | '\u{201d}' | '\''))
            .trim()
            .to_string()
    };
    let plausible = |s: &str| {
        s.chars()
            .next()
            .is_some_and(|c| c.is_uppercase() || c.is_ascii_digit())
            && s.split_whitespace().count() <= 6
            && !s.contains(':')
    };
    let mut out = Vec::new();
    for line in text.lines() {
        let mut rest = line;
        while let Some((at, mark)) = MARKS
            .iter()
            .filter_map(|m| rest.find(m).map(|i| (i, m.len())))
            .min()
        {
            let after = &rest[at + mark..];
            let Some(to_at) = after.find(" to ") else {
                break;
            };
            let tail = &after[to_at + 4..];
            let end = tail.find(['.', ';', ',', '(']).unwrap_or(tail.len());
            let (from, to) = (clean(&after[..to_at]), clean(&tail[..end]));
            if plausible(&from) && plausible(&to) {
                out.push((from, to));
            }
            rest = &tail[end..];
        }
    }
    out
}

/// Moves the finished database over the old one. On Windows this fails while another program
/// has the old file open (e.g. a test run reading the fixture), so retry for a few seconds;
/// `cancel` stops the retries.
pub(crate) fn replace_file(tmp: &Path, out: &Path, cancel: &AtomicBool) -> Result<()> {
    let mut tries = 0;
    loop {
        match std::fs::rename(tmp, out) {
            Ok(()) => return Ok(()),
            Err(e) if tries >= 20 => {
                return Err(BuildError::Io(std::io::Error::new(
                    e.kind(),
                    format!(
                        "replacing {} (is it open in another program?): {e}",
                        out.display()
                    ),
                )));
            }
            Err(_) if cancel.load(Ordering::Relaxed) => return Err(BuildError::Cancelled),
            Err(_) => {
                tries += 1;
                std::thread::sleep(Duration::from_millis(250));
            }
        }
    }
}

/// Finds a page by title, following ZIM redirects and soft redirects. Returns the final
/// entry and its parsed page.
fn resolve_page(zim: &Zim, title: &str) -> Result<(Entry, Page)> {
    let mut path = title.replace(' ', "_");
    for _ in 0..MAX_HOPS {
        let entry = zim
            .find(CONTENT_NS, &path)?
            .ok_or_else(|| BuildError::Other(format!("no page {title:?} in the ZIM")))?;
        let entry = zim.resolve(entry)?;
        let html = String::from_utf8_lossy(&zim.content(&entry)?).into_owned();
        let page = parse_page(&html);
        match &page.soft_redirect {
            Some(target) => path = target.clone(),
            None => return Ok((entry, page)),
        }
    }
    Err(BuildError::Other(format!(
        "too many redirects for {title:?}"
    )))
}

/// Runs a (long) SQL statement that stops with `Cancelled` when `cancel` is set while it runs:
/// a watcher thread interrupts the connection.
fn interruptible<T>(
    conn: &Connection,
    cancel: &AtomicBool,
    f: impl FnOnce() -> rusqlite::Result<T>,
) -> Result<T> {
    if cancel.load(Ordering::Relaxed) {
        return Err(BuildError::Cancelled);
    }
    let handle = conn.get_interrupt_handle();
    let finished = AtomicBool::new(false);
    let result = std::thread::scope(|s| {
        let watcher = s.spawn(|| {
            while !finished.load(Ordering::Relaxed) {
                if cancel.load(Ordering::Relaxed) {
                    handle.interrupt();
                    return;
                }
                std::thread::park_timeout(Duration::from_millis(50));
            }
        });
        let result = f();
        finished.store(true, Ordering::Relaxed);
        watcher.thread().unpark();
        result
    });
    result.map_err(|e| match e.sqlite_error_code() {
        Some(ErrorCode::OperationInterrupted) => BuildError::Cancelled,
        _ => e.into(),
    })
}

fn collect_soft(
    p: &Parsed,
    soft: &mut HashMap<String, String>,
    soft_titles: &mut Vec<(String, String)>,
) {
    if let Some(target) = &p.page.soft_redirect {
        soft.insert(p.entry.path.clone(), target.clone());
        soft_titles.push((display_title(&p.entry), p.entry.path.clone()));
    }
}

/// Path of the article a ZIM redirect ends at, through soft redirects too.
fn resolve_alias_target(
    zim: &Zim,
    redirect: Entry,
    soft: &HashMap<String, String>,
) -> Result<Option<String>> {
    let target = match zim.resolve(redirect) {
        Ok(t) => t,
        Err(_) => return Ok(None),
    };
    if !matches!(target.kind, EntryKind::Content { .. }) || target.namespace != CONTENT_NS {
        return Ok(None);
    }
    if soft.contains_key(&target.path) {
        return follow_soft(zim, &target.path, soft);
    }
    Ok(Some(target.path))
}

/// Follows soft redirects (and ZIM redirects between them) from `path` to an article path.
fn follow_soft(zim: &Zim, path: &str, soft: &HashMap<String, String>) -> Result<Option<String>> {
    let mut current = path.to_string();
    for _ in 0..MAX_HOPS {
        let Some(next) = soft.get(&current) else {
            return Ok(Some(current));
        };
        let Some(entry) = zim.find(CONTENT_NS, next)? else {
            return Ok(None);
        };
        let Ok(entry) = zim.resolve(entry) else {
            return Ok(None);
        };
        current = entry.path;
    }
    Ok(None)
}

/// Categories of pages whose titles are not game terms (patch notes, ID tables,
/// disambiguation lists).
const NO_TERM_CATEGORIES: &[&str] = &["Disambiguations", "Patches", "Data IDs"];

/// Whether a page title goes into the vocabulary. Subpages ("Recipes/Work Bench"), list
/// pages and titles with a colon are left out, except that a colon is fine in a game term
/// ("Format:C" is a yoyo; "Guide:Walkthrough" has no item/NPC/... category).
fn is_term_page(title: &str, categories: &[String]) -> bool {
    (!title.contains(':') || vocabulary_kind(categories).is_some())
        && !title.contains('/')
        && !title.starts_with("List of ")
        && !title.contains("(disambiguation)")
        && !categories
            .iter()
            .any(|c| NO_TERM_CATEGORIES.contains(&c.as_str()))
}

/// Vocabulary kinds, most specific first; a term keeps the first kind it is given.
const KIND_RANK: &[&str] = &["boss", "event", "biome", "npc", "item", "other"];

fn kind_rank(kind: &str) -> usize {
    KIND_RANK
        .iter()
        .position(|k| *k == kind)
        .unwrap_or(KIND_RANK.len())
}

struct Db {
    conn: Connection,
    /// ZIM path -> pages.id
    page_ids: HashMap<String, i64>,
    page_title_norms: HashMap<i64, String>,
    /// pages.id -> vocabulary kind from its categories (None: no game-term category).
    page_kinds: HashMap<i64, Option<&'static str>>,
    /// Recipe identity (see `recipe_key`) -> recipes.id
    recipe_ids: HashMap<String, i64>,
    /// (alias_norm, page id) pairs already written.
    aliases: HashSet<(String, i64)>,
    /// (page id, old name, new name) from "Renamed from X to Y" lines in History sections.
    renames: Vec<(i64, String, String)>,
    vocabulary: HashMap<String, &'static str>,
    sections: usize,
    ingredients: usize,
}

impl Db {
    fn create(path: &Path) -> Result<Self> {
        let conn = Connection::open(path)?;
        conn.execute_batch(
            "PRAGMA journal_mode = OFF;
             PRAGMA synchronous = OFF;
             PRAGMA temp_store = MEMORY;
             PRAGMA cache_size = -200000;",
        )?;
        conn.execute_batch(SQL)?;
        conn.execute_batch("BEGIN")?;
        Ok(Self {
            conn,
            page_ids: HashMap::new(),
            page_title_norms: HashMap::new(),
            page_kinds: HashMap::new(),
            recipe_ids: HashMap::new(),
            aliases: Default::default(),
            renames: Vec::new(),
            vocabulary: HashMap::new(),
            sections: 0,
            ingredients: 0,
        })
    }

    fn add_page(&mut self, entry: &Entry, page: &Page) -> Result<()> {
        let title = display_title(entry);
        let title_norm = normalize_name(&title);
        self.conn
            .prepare_cached(
                "INSERT INTO pages (source, path, title, title_norm) VALUES (?1, ?2, ?3, ?4)",
            )?
            .execute(params![SOURCE_TERRARIA, entry.path, title, title_norm])?;
        let id = self.conn.last_insert_rowid();
        self.page_ids.insert(entry.path.clone(), id);
        self.page_title_norms.insert(id, title_norm);

        {
            let mut st = self.conn.prepare_cached(
                "INSERT INTO sections (page_id, ord, title, heading, text) VALUES (?1, ?2, ?3, ?4, ?5)",
            )?;
            for s in &page.sections {
                st.execute(params![id, s.ord, title, s.heading, s.text])?;
            }
        }
        self.sections += page.sections.len();

        for r in &page.recipes {
            self.add_recipe(r)?;
        }

        for s in page.sections.iter().filter(|s| is_history(&s.heading)) {
            for (from, to) in renames(&s.text) {
                self.renames.push((id, from, to));
            }
        }

        let kind = vocabulary_kind(&page.categories);
        self.page_kinds.insert(id, kind);
        if is_term_page(&title, &page.categories) {
            self.add_term(&title, kind.unwrap_or("other"));
        }
        Ok(())
    }

    fn add_recipe(&mut self, r: &Recipe) -> Result<()> {
        let key = recipe_key(r);
        if self.recipe_ids.contains_key(&key) {
            return Ok(());
        }
        self.conn
            .prepare_cached(
                "INSERT INTO recipes (source, result, result_norm, result_amount, station)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
            )?
            .execute(params![
                SOURCE_TERRARIA,
                r.result,
                normalize_name(&r.result),
                r.result_amount,
                r.station
            ])?;
        let id = self.conn.last_insert_rowid();
        self.recipe_ids.insert(key, id);
        let mut st = self.conn.prepare_cached(
            "INSERT INTO recipe_ingredients (recipe_id, ord, name, name_norm, amount)
             VALUES (?1, ?2, ?3, ?4, ?5)",
        )?;
        for (ord, i) in r.ingredients.iter().enumerate() {
            st.execute(params![
                id,
                ord as i64,
                i.name,
                normalize_name(&i.name),
                i.amount
            ])?;
        }
        self.ingredients += r.ingredients.len();
        drop(st);

        self.add_term(&r.result, "item");
        for i in &r.ingredients {
            // Recipe groups ("Any Wood") are not names anyone says.
            if !i.name.starts_with("Any ") {
                self.add_term(&i.name, "item");
            }
        }
        Ok(())
    }

    /// Adds an alias unless it equals the page title once normalized or is already there.
    /// Returns whether a row was written.
    fn add_alias(&mut self, alias: &str, page_id: i64) -> Result<bool> {
        let norm = normalize_name(alias);
        if norm.is_empty() || self.page_title_norms.get(&page_id) == Some(&norm) {
            return Ok(false); // same as the title once normalized
        }
        if !self.aliases.insert((norm.clone(), page_id)) {
            return Ok(false);
        }
        self.conn
            .prepare_cached("INSERT INTO aliases (alias, alias_norm, page_id) VALUES (?1, ?2, ?3)")?
            .execute(params![alias, norm, page_id])?;
        Ok(true)
    }

    /// Old names from History "Renamed from X to Y" lines, as aliases of the page, when Y is
    /// that page's title or one of its aliases and X does not already name another page.
    /// Returns the number of aliases added.
    fn history_aliases(&mut self) -> Result<usize> {
        let titles: HashSet<String> = self.page_title_norms.values().cloned().collect();
        let mut alias_pages: HashMap<String, HashSet<i64>> = HashMap::new();
        for (norm, id) in &self.aliases {
            alias_pages.entry(norm.clone()).or_default().insert(*id);
        }
        let mut added = 0;
        for (id, from, to) in std::mem::take(&mut self.renames) {
            let (from_norm, to_norm) = (normalize_name(&from), normalize_name(&to));
            let names_this_page = self.page_title_norms.get(&id) == Some(&to_norm)
                || self.aliases.contains(&(to_norm, id));
            let names_other_page = titles.contains(&from_norm)
                || alias_pages
                    .get(&from_norm)
                    .is_some_and(|ids| ids.iter().any(|&p| p != id));
            if names_this_page && !names_other_page && self.add_alias(&from, id)? {
                added += 1;
            }
        }
        Ok(added)
    }

    fn add_term(&mut self, term: &str, kind: &'static str) {
        let term = term.trim();
        if term.is_empty() {
            return;
        }
        match self.vocabulary.get_mut(term) {
            Some(k) if kind_rank(kind) < kind_rank(k) => *k = kind,
            Some(_) => {}
            None => {
                self.vocabulary.insert(term.to_string(), kind);
            }
        }
    }

    /// Writes vocabulary and meta, builds the full-text index, commits and closes the
    /// database. Reports [`Phase::Vocabulary`] and the first two [`Phase::Finishing`] steps.
    /// Returns the row counts (no notes, zero `elapsed`).
    fn finish(
        self,
        source_file: &str,
        source_date: &str,
        rep: &mut Reporter,
    ) -> Result<BuildSummary> {
        let mut terms: Vec<(&String, &&str)> = self.vocabulary.iter().collect();
        terms.sort();
        rep.start(Phase::Vocabulary, terms.len())?;
        {
            let mut st = self
                .conn
                .prepare_cached("INSERT INTO vocabulary (term, kind) VALUES (?1, ?2)")?;
            for (i, (term, kind)) in terms.iter().enumerate() {
                rep.update(i)?;
                st.execute(params![term, kind])?;
            }
        }
        rep.complete();
        let meta = [
            ("schema_version", SCHEMA_VERSION.to_string()),
            ("source", SOURCE_TERRARIA.to_string()),
            ("source_file", source_file.to_string()),
            ("source_date", source_date.to_string()),
            ("built_at", utc_now()),
        ];
        for (k, v) in &meta {
            self.conn.execute(
                "INSERT INTO meta (key, value) VALUES (?1, ?2)",
                params![k, v],
            )?;
        }

        rep.start(Phase::Finishing, FINISH_STEPS)?;
        let cancel = rep.cancel_flag();
        interruptible(&self.conn, cancel, || {
            self.conn.execute(
                "INSERT INTO sections_fts (sections_fts) VALUES ('rebuild')",
                [],
            )
        })?;
        rep.update(1)?;
        interruptible(&self.conn, cancel, || {
            self.conn.execute_batch("COMMIT; ANALYZE;")
        })?;
        rep.update(2)?;

        let count = |table: &str| -> Result<usize> {
            let n: i64 =
                self.conn
                    .query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))?;
            Ok(n as usize)
        };
        let summary = BuildSummary {
            pages: count("pages")?,
            sections: count("sections")?,
            aliases: count("aliases")?,
            recipes: count("recipes")?,
            recipe_ingredients: count("recipe_ingredients")?,
            vocabulary: count("vocabulary")?,
            elapsed: Duration::ZERO,
            notes: Vec::new(),
        };
        debug_assert_eq!(summary.sections, self.sections);
        debug_assert_eq!(summary.recipe_ingredients, self.ingredients);
        self.conn.close().map_err(|(_, e)| e)?;
        Ok(summary)
    }
}

/// Identity of a recipe for de-duplication: result, amount, station and the ingredient
/// multiset (order-insensitive, since pages list the same recipe in different orders).
fn recipe_key(r: &Recipe) -> String {
    let mut ings: Vec<String> = r
        .ingredients
        .iter()
        .map(|i| format!("{}\u{1}{}", i.name, i.amount))
        .collect();
    ings.sort();
    format!(
        "{}\u{2}{}\u{2}{}\u{2}{}",
        r.result,
        r.result_amount,
        r.station,
        ings.join("\u{3}")
    )
}

/// Current UTC time as `YYYY-MM-DDTHH:MM:SSZ`.
fn utc_now() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    format_utc(secs)
}

fn format_utc(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    // Civil-from-days (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use wikihelp_core::Ingredient;

    #[test]
    fn formats_utc() {
        assert_eq!(format_utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(format_utc(1_798_675_200), "2026-12-31T00:00:00Z");
        assert_eq!(format_utc(951_782_400 + 3_661), "2000-02-29T01:01:01Z");
    }

    #[test]
    fn recipe_key_ignores_ingredient_order() {
        let ing = |n: &str, a| Ingredient {
            name: n.into(),
            amount: a,
        };
        let a = Recipe {
            result: "Night's Edge".into(),
            result_amount: 1,
            ingredients: vec![ing("Light's Bane", 1), ing("Muramasa", 1)],
            station: "Demon Altar or Crimson Altar".into(),
        };
        let mut b = a.clone();
        b.ingredients.reverse();
        assert_eq!(recipe_key(&a), recipe_key(&b));
        b.station = "By Hand".into();
        assert_ne!(recipe_key(&a), recipe_key(&b));
    }

    #[test]
    fn finds_renames_in_history_text() {
        let text = "- Desktop 1.4.4:\n  - Sprite updated.\n  - Renamed from Fiery Greatsword to Volcano.\n\
                    - Desktop 1.3.0.1: Renamed from \u{201c}Zombie Eskimo\u{201d} to \u{201c}Frozen Zombie\u{201d}; damage increased.\n\
                    - Item renamed from the This is Canon Now painting to Brasilian Skies.\n\
                    - Tooltip renamed from something lowercase to Other.";
        assert_eq!(
            renames(text),
            [
                ("Fiery Greatsword".to_string(), "Volcano".to_string()),
                ("Zombie Eskimo".to_string(), "Frozen Zombie".to_string()),
            ]
        );
        assert!(is_history("History"));
        assert!(is_history("Weapon > History"));
        assert!(!is_history("Historical notes"));
    }

    #[test]
    fn term_pages() {
        let cats = |c: &[&str]| c.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(is_term_page("Terra Blade", &cats(&["Weapon items"])));
        assert!(is_term_page("Hardmode", &cats(&["Game mechanics"])));
        assert!(!is_term_page("Guide:Walkthrough", &cats(&["Guides"])));
        assert!(is_term_page("Format:C", &cats(&["Weapon items"])));
        assert!(!is_term_page("Recipes/Work Bench", &[]));
        assert!(!is_term_page("List of NPCs", &[]));
        assert!(!is_term_page("Hand", &cats(&["Disambiguations"])));
        assert!(!is_term_page("1.4.5.7", &cats(&["Patches"])));
    }

    fn entry(path: &str, title: &str) -> Entry {
        Entry {
            index: 0,
            namespace: 'C',
            path: path.into(),
            raw_title: title.into(),
            kind: EntryKind::Content {
                mime: 0,
                cluster: 0,
                blob: 0,
            },
        }
    }

    fn recipe_page(lead: &str, heading: &str, ingredients: &[&str], categories: &str) -> Page {
        let items: String = ingredients
            .iter()
            .map(|i| {
                format!("<li><span class=\"i\"><span><span><a>{i}</a></span></span></span></li>")
            })
            .collect();
        parse_page(&format!(
            r#"<html><body><div id="mw-content-text"><p>{lead}</p>
            <h2><span class="mw-headline">{heading}</span></h2>
            <table class="terraria recipes"><tbody>
            <tr><th class="result">Result</th><th class="ingredients">Ingredients</th><th class="station">Crafting station</th></tr>
            <tr><td class="result">Terra Blade</td><td class="ingredients"><ul>{items}</ul></td>
            <td class="station">Mythril Anvil<br><i><b>or</b></i><br>Orichalcum Anvil</td></tr>
            </tbody></table></div>
            <div id="mw-normal-catlinks"><ul><li><a>{categories}</a></li></ul></div></body></html>"#
        ))
    }

    #[test]
    fn writes_database() {
        let dir = std::env::temp_dir().join(format!("wikihelp-ingest-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("test.db");
        let _ = std::fs::remove_file(&path);

        let mut db = Db::create(&path).unwrap();
        let terra = recipe_page(
            "The Terra Blade is a Hardmode sword.",
            "Crafting",
            &["True Night's Edge", "Broken Hero Sword"],
            "Weapon items",
        );
        db.add_page(&entry("Terra_Blade", "Terra Blade"), &terra)
            .unwrap();
        // The same recipe on another page, ingredients in another order: stored once.
        let bhs = recipe_page(
            "A crafting material.",
            "Used in",
            &["Broken Hero Sword", "True Night's Edge"],
            "Crafting material items",
        );
        db.add_page(&entry("Broken_Hero_Sword", ""), &bhs).unwrap();
        let id = db.page_ids["Terra_Blade"];
        db.add_alias("Terrablade", id).unwrap();
        db.add_alias("Terrablade", id).unwrap(); // duplicate
        db.add_alias("Terra blade", id).unwrap(); // same as the title once normalized
        let cancel = AtomicBool::new(false);
        let mut rep = Reporter::new(&|_| {}, &cancel);
        let s = db.finish("test.zim", "2026-10-23", &mut rep).unwrap();
        assert_eq!(
            (
                s.pages,
                s.sections,
                s.aliases,
                s.recipes,
                s.recipe_ingredients,
                s.vocabulary
            ),
            (2, 4, 1, 1, 2, 3)
        );

        let conn = Connection::open(&path).unwrap();
        let meta: HashMap<String, String> = conn
            .prepare("SELECT key, value FROM meta")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(meta["schema_version"], SCHEMA_VERSION.to_string());
        assert_eq!(meta["source"], "terraria");
        assert_eq!(meta["source_file"], "test.zim");
        assert_eq!(meta["source_date"], "2026-10-23");
        assert!(meta["built_at"].ends_with('Z'));

        let title_norm: String = conn
            .query_row(
                "SELECT title_norm FROM pages WHERE path = 'Broken_Hero_Sword'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(title_norm, "broken hero sword");

        // Full-text search over the cleaned sections (porter stemming: "swords").
        let (title, heading, ord): (String, String, i64) = conn
            .query_row(
                "SELECT s.title, s.heading, s.ord FROM sections_fts f JOIN sections s ON s.id = f.rowid
                 WHERE sections_fts MATCH 'hardmode swords' ORDER BY bm25(sections_fts) LIMIT 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(
            (title.as_str(), heading.as_str(), ord),
            ("Terra Blade", "", 0)
        );

        let station: String = conn
            .query_row(
                "SELECT r.station FROM recipes r JOIN recipe_ingredients i ON i.recipe_id = r.id
                 WHERE r.result_norm = 'terra blade' AND i.name_norm = 'true nights edge'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(station, "Mythril Anvil or Orichalcum Anvil");

        let alias_page: String = conn
            .query_row(
                "SELECT p.title FROM aliases a JOIN pages p ON p.id = a.page_id WHERE a.alias_norm = 'terrablade'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(alias_page, "Terra Blade");

        // Page titles and recipe names; "Broken Hero Sword" is an item, not "other".
        let vocab: Vec<(String, String)> = conn
            .prepare("SELECT term, kind FROM vocabulary ORDER BY term")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        let expected = [
            ("Broken Hero Sword", "item"),
            ("Terra Blade", "item"),
            ("True Night's Edge", "item"),
        ];
        assert_eq!(vocab, expected.map(|(t, k)| (t.to_string(), k.to_string())));
        drop(conn);
        std::fs::remove_dir_all(&dir).ok();
    }
}
