//! Retrieval over the wiki database (PLAN step 6).
//!
//! For a question, in this order:
//! 1. "What next" questions: the best-matching sections of the walkthrough guide.
//! 2. Pages the question names (title, alias, or a close spelling): the lead text, then recipe
//!    rows for crafting questions, then the page's sections that best match the question.
//! 3. Full-text (FTS5) search over all sections to fill the remaining slots.

use std::collections::HashSet;
use std::path::Path;
use std::sync::{Mutex, MutexGuard};

use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use wikihelp_core::schema::SCHEMA_VERSION;
use wikihelp_core::{Error, Excerpt, ExcerptKind, QuestionKind, Result, Retriever, normalize_name};

use crate::names::{EntityMatch, NameIndex, Target};
use crate::text;

/// Tuning knobs for [`WikiRetriever`].
#[derive(Debug, Clone)]
pub struct RetrievalOptions {
    /// Longest excerpt text, in characters. Longer sections are cut to their most relevant
    /// lines.
    pub max_excerpt_chars: usize,
    /// Longest lead text, in characters. Leads hold the infobox (drops, damage, sell price),
    /// so they get more room.
    pub max_lead_chars: usize,
    /// Most pages taken from names in one question.
    pub max_entities: usize,
    /// Title of the progression guide used for "what next" questions.
    pub walkthrough_title: String,
    /// Sections never used as excerpts, by top-level heading.
    pub skip_headings: Vec<String>,
    /// Patch-note sections, used only when the question asks about versions or changes. A
    /// top-level heading matches when it starts or ends with one of these words.
    pub history_headings: Vec<String>,
}

impl Default for RetrievalOptions {
    fn default() -> Self {
        Self {
            max_excerpt_chars: 1800,
            max_lead_chars: 3200,
            max_entities: 3,
            walkthrough_title: "Guide:Walkthrough".into(),
            skip_headings: ["Trivia", "Gallery", "See also", "References", "Footnotes"]
                .map(String::from)
                .to_vec(),
            history_headings: ["History", "Changelog", "Patch notes"]
                .map(String::from)
                .to_vec(),
        }
    }
}

impl RetrievalOptions {
    /// Whether a section is left out. History sections stay in when `history` is true.
    fn skips(&self, heading: &str, history: bool) -> bool {
        let top = heading
            .split(" > ")
            .next()
            .unwrap_or("")
            .trim()
            .to_lowercase();
        let is = |h: &String| top == h.to_lowercase();
        if self.skip_headings.iter().any(is) {
            return true;
        }
        let changelog = self.history_headings.iter().any(|h| {
            let h = h.to_lowercase();
            top.starts_with(&h) || top.ends_with(&h)
        });
        changelog && !history
    }
}

/// [`Retriever`] over the SQLite wiki database built by `ingest`.
pub struct WikiRetriever {
    conn: Mutex<Connection>,
    names: NameIndex,
    /// The walkthrough guide and its subpages ("Guide:Walkthrough/Hardmode"), main page first.
    walkthrough: Vec<PageRef>,
    /// List and category pages ("Armor", "Guide:Arena"): named in passing, they come after the
    /// things a question names.
    lists: HashSet<i64>,
    options: RetrievalOptions,
}

/// A page: id, source, title.
#[derive(Debug, Clone)]
struct PageRef {
    id: i64,
    source: String,
    title: String,
}

fn db_err(e: rusqlite::Error) -> Error {
    Error::Database(e.to_string())
}

/// Column weights for bm25: title, heading, text.
const BM25: &str = "bm25(sections_fts, 4.0, 2.0, 1.0)";

impl WikiRetriever {
    /// Opens the database read-only and checks its schema version.
    pub fn open(path: &Path) -> Result<Self> {
        Self::open_with(path, RetrievalOptions::default())
    }

    pub fn open_with(path: &Path, options: RetrievalOptions) -> Result<Self> {
        if !path.is_file() {
            return Err(Error::Database(format!(
                "wiki database not found: {}",
                path.display()
            )));
        }
        let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(|e| Error::Database(format!("{}: {e}", path.display())))?;
        Self::from_connection(conn, options)
    }

    /// Uses an already open connection (tests build one in memory from `schema::SQL`).
    pub fn from_connection(conn: Connection, options: RetrievalOptions) -> Result<Self> {
        check_schema(&conn)?;
        let names = load_names(&conn)?;
        let lists = load_lists(&conn)?;
        let base = normalize_name(&options.walkthrough_title);
        let walkthrough = if base.is_empty() {
            Vec::new()
        } else {
            let mut stmt = conn
                .prepare(
                    "SELECT id, source, title FROM pages WHERE title_norm = ?1 OR title_norm LIKE ?2
                     ORDER BY length(title_norm), id LIMIT 8",
                )
                .map_err(db_err)?;
            stmt.query_map(params![base, format!("{base} %")], |r| {
                Ok(PageRef {
                    id: r.get(0)?,
                    source: r.get(1)?,
                    title: r.get(2)?,
                })
            })
            .map_err(db_err)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(db_err)?
        };
        Ok(Self {
            conn: Mutex::new(conn),
            names,
            walkthrough,
            lists,
            options,
        })
    }

    /// The pages and recipe results a question names (titles, aliases, close spellings), in
    /// question order. Retrieval starts from these.
    pub fn named_pages(&self, question: &str) -> Result<Vec<String>> {
        let conn = self.lock()?;
        let run = Run {
            conn: &conn,
            options: &self.options,
            names: &self.names,
            query: Query::new(question),
        };
        let mut is_rare = |token: &str| run.is_rare(token);
        let found = self.names.find(
            &run.query.tokens,
            &text::is_entity_stop_word,
            &mut is_rare,
            self.options.max_entities,
        );
        Ok(found
            .into_iter()
            .map(|m| m.target.name().to_owned())
            .collect())
    }

    fn lock(&self) -> Result<MutexGuard<'_, Connection>> {
        self.conn
            .lock()
            .map_err(|_| Error::Database("retriever lock poisoned".into()))
    }
}

fn check_schema(conn: &Connection) -> Result<()> {
    let version: Option<String> = conn
        .query_row(
            "SELECT value FROM meta WHERE key = 'schema_version'",
            [],
            |r| r.get(0),
        )
        .optional()
        .map_err(db_err)?;
    match version {
        Some(v) if v.trim() == SCHEMA_VERSION.to_string() => Ok(()),
        Some(v) => Err(Error::Database(format!(
            "wiki database has schema version {v}, this build needs {SCHEMA_VERSION}; rebuild it with the ingest tool"
        ))),
        None => Err(Error::Database(
            "wiki database has no schema_version; rebuild it with the ingest tool".into(),
        )),
    }
}

/// Pages about a category rather than a thing: guides ("Guide:Arena"), lists ("List of ..."),
/// and item-class pages such as "Armor" or "Weapons": vocabulary items whose lead has no
/// infobox. Bosses, NPCs, biomes, events and game mechanics ("Dungeon", "Blood Moon",
/// "Hardmode") are not lists.
fn load_lists(conn: &Connection) -> Result<HashSet<i64>> {
    let mut stmt = conn
        .prepare(
            "SELECT p.id FROM pages p JOIN sections s ON s.page_id = p.id AND s.ord = 0
             WHERE p.title LIKE 'Guide:%'
                OR p.title LIKE 'List of %'
                OR (p.title IN (SELECT term FROM vocabulary WHERE kind = 'item')
                    AND instr(substr(s.text, 1, 300), 'Statistics') = 0)",
        )
        .map_err(db_err)?;
    let ids = stmt
        .query_map([], |r| r.get::<_, i64>(0))
        .map_err(db_err)?
        .collect::<rusqlite::Result<HashSet<_>>>()
        .map_err(db_err)?;
    Ok(ids)
}

fn load_names(conn: &Connection) -> Result<NameIndex> {
    let mut names = NameIndex::default();
    // "Chlorophyte may refer to: ..." pages, recognised by their opening words.
    let mut stmt = conn
        .prepare(
            "SELECT p.id FROM pages p JOIN sections s ON s.page_id = p.id AND s.ord = 0
             WHERE instr(substr(s.text, 1, 200), 'may refer to') > 0
                OR p.title LIKE '%(disambiguation)'",
        )
        .map_err(db_err)?;
    let ids = stmt
        .query_map([], |r| r.get::<_, i64>(0))
        .map_err(db_err)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(db_err)?;
    names.mark_disambiguation(ids);

    let mut stmt = conn
        .prepare("SELECT id, source, title FROM pages ORDER BY id")
        .map_err(db_err)?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })
        .map_err(db_err)?;
    for row in rows {
        let (id, source, title) = row.map_err(db_err)?;
        names.add_page(id, &source, &title);
    }

    let mut stmt = conn
        .prepare(
            "SELECT a.alias, p.id, p.source, p.title FROM aliases a JOIN pages p ON p.id = a.page_id ORDER BY a.id",
        )
        .map_err(db_err)?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
            ))
        })
        .map_err(db_err)?;
    for row in rows {
        let (alias, id, source, title) = row.map_err(db_err)?;
        names.add_alias(&alias, id, &source, &title);
    }

    let mut stmt = conn
        .prepare("SELECT source, result FROM recipes GROUP BY result_norm ORDER BY result")
        .map_err(db_err)?;
    let rows = stmt
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
        .map_err(db_err)?;
    for row in rows {
        let (source, result) = row.map_err(db_err)?;
        names.add_recipe_result(&source, &result);
    }
    Ok(names)
}

impl Retriever for WikiRetriever {
    fn retrieve(&self, question: &str, limit: usize) -> Result<Vec<Excerpt>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let conn = self.lock()?;
        let run = Run {
            conn: &conn,
            options: &self.options,
            names: &self.names,
            query: Query::new(question),
        };
        let mut out = Collector::new(limit);

        let mut is_rare = |token: &str| run.is_rare(token);
        let mut entities = self.names.find(
            &run.query.tokens,
            &text::is_entity_stop_word,
            &mut is_rare,
            self.options.max_entities,
        );
        if run.query.kind == QuestionKind::WhatNext {
            // "Pre-Hardmode" in a stage label says where the player is; the Hardmode page
            // itself is no help with what to do next.
            entities.retain(|e| {
                !run.query.tokens[e.start..e.end]
                    .iter()
                    .all(|t| is_stage_word(t))
            });
        }
        let entities = self.expand_disambiguation(&run, entities)?;

        if run.query.kind == QuestionKind::WhatNext && !self.walkthrough.is_empty() {
            run.add_walkthrough(&self.walkthrough, &mut out)?;
        }
        // Question order, except that list pages ("Armor", "List of ...") and then guides
        // ("Guide:Arena", "Guide:Farming resources") named on the way come after the things,
        // bosses, events and places named: "what armor should I use against the Brain of
        // Cthulhu" is about the boss. The first page leads and gets the extra sections.
        // Pages expanded from one "may refer to" name share its place and keep their order.
        let first_named = entities.iter().map(|e| e.start).min();
        let tier = |e: &EntityMatch| match &e.target {
            Target::Page { id, title, .. } if self.lists.contains(id) => {
                if title.starts_with("Guide:") { 2 } else { 1 }
            }
            _ => 0,
        };
        let mut by_weight: Vec<&EntityMatch> = entities.iter().collect();
        by_weight.sort_by_key(|e| {
            let group = entities
                .iter()
                .filter(|o| o.start == e.start)
                .map(tier)
                .min()
                .unwrap_or(0);
            (group, e.start)
        });
        // "How do I beat X": the strategy guide of the first page that has one.
        let mut strategy = None;
        if run.query.kind == QuestionKind::Guide {
            for (i, e) in by_weight.iter().enumerate() {
                if let Target::Page { title, .. } = &e.target
                    && run.page_by_title(&strategy_title(title))?.is_some()
                {
                    strategy = Some(i);
                    break;
                }
            }
        }
        for (i, entity) in by_weight.into_iter().enumerate() {
            let named_first = Some(entity.start) == first_named;
            run.add_entity(entity, i, named_first, strategy == Some(i), &mut out)?;
        }
        let what_next = run.query.kind == QuestionKind::WhatNext;
        let named_nothing = entities.is_empty() && !what_next;
        let fill = if named_nothing {
            limit
        } else if what_next && !self.walkthrough.is_empty() {
            // The walkthrough is the evidence; a stray search hit would only mislead.
            0
        } else {
            2
        };
        let terms = search_terms_with_names(&run.query.tokens, &entities);
        run.add_search(&terms, fill, named_nothing, &mut out)?;
        Ok(out.finish())
    }
}

impl WikiRetriever {
    /// Replaces a "X may refer to" page with the (up to two) pages it lists, those whose
    /// description fits the question first: "where do I find chlorophyte" reads Chlorophyte
    /// Ore and Chlorophyte Bar rather than the list itself.
    fn expand_disambiguation(
        &self,
        run: &Run<'_>,
        entities: Vec<EntityMatch>,
    ) -> Result<Vec<EntityMatch>> {
        let mut out: Vec<EntityMatch> = Vec::new();
        for entity in entities {
            let Target::Page { id, .. } = &entity.target else {
                out.push(entity);
                continue;
            };
            if !self.names.is_disambiguation(*id) {
                out.push(entity);
                continue;
            }
            let lead = run
                .sections_from(*id, -1, 1)?
                .into_iter()
                .next()
                .map(|s| s.text)
                .unwrap_or_default();
            // Only the question's own content words pick a meaning: not the name itself (every
            // line has it) and not verbs or intent words ("summon" would pick "a summon
            // weapon" over the boss). With nothing to go on, the list order stands.
            let named = &run.query.tokens[entity.start..entity.end];
            let terms: Vec<String> = run
                .query
                .terms
                .iter()
                .filter(|t| !text::is_entity_stop_word(t) && !named.contains(t))
                .cloned()
                .collect();
            let mut options: Vec<(usize, usize, Target)> = Vec::new();
            for (order, line) in lead
                .lines()
                .filter_map(|l| l.trim().strip_prefix("- "))
                .enumerate()
            {
                let name = line.split(',').next().unwrap_or("").trim();
                let Some(target) = self.names.lookup(name) else {
                    continue;
                };
                let is_list =
                    matches!(&target, Target::Page { id, .. } if self.names.is_disambiguation(*id));
                if is_list || out.iter().any(|e| e.target == target) {
                    continue;
                }
                let fit = line_score(line, &terms);
                options.push((fit, order, target));
            }
            if options.is_empty() {
                out.push(entity);
                continue;
            }
            options.sort_by_key(|(fit, order, _)| (std::cmp::Reverse(*fit), *order));
            for (_, _, target) in options.into_iter().take(2) {
                out.push(EntityMatch {
                    name: normalize_name(target.name()),
                    target,
                    ..entity.clone()
                });
            }
        }
        out.truncate(self.options.max_entities.max(1));
        Ok(out)
    }
}

/// How many of the terms a line mentions (by word stem).
fn line_score(line: &str, terms: &[String]) -> usize {
    let lower = line.to_lowercase();
    terms
        .iter()
        .filter(|t| lower.contains(stem(t).as_str()))
        .count()
}

/// The first letters of a word that its inflections share: "found" -> "foun", "obtained" ->
/// "obtain".
fn stem(term: &str) -> String {
    let n = term.chars().count();
    term.chars().take(n.saturating_sub(2).max(4)).collect()
}

/// Title of the wiki's strategy guide for a boss or event: "Guide:Golem strategies".
fn strategy_title(title: &str) -> String {
    format!("Guide:{title} strategies")
}

/// Words of a stage label ("Pre-Hardmode, post-Skeletron") that say where in the game the
/// player is rather than what they ask about.
fn is_stage_word(token: &str) -> bool {
    matches!(token, "pre" | "post" | "hardmode" | "prehardmode")
}

/// Search terms where each name the question matched is spelled as its title, so a misheard
/// "moonlord" searches for "moon lord".
fn search_terms_with_names(tokens: &[String], entities: &[EntityMatch]) -> Vec<String> {
    let mut words: Vec<String> = Vec::new();
    let mut i = 0;
    while i < tokens.len() {
        match entities.iter().find(|e| e.start == i) {
            Some(e) => {
                words.extend(text::tokens(e.target.name()));
                i = e.end;
            }
            None => {
                words.push(tokens[i].clone());
                i += 1;
            }
        }
    }
    text::search_terms(&words)
}

/// A question prepared for retrieval.
struct Query {
    tokens: Vec<String>,
    kind: QuestionKind,
    /// The kind of a "make" question whose thing has no recipe ("make an arena": guide).
    without_make: QuestionKind,
    /// Only "make" made this a recipe question, so only the first thing named is looked up
    /// for recipes ("make an arena with wood platforms" is not about platforms).
    weak_recipe: bool,
    terms: Vec<String>,
    /// The question asks about versions, so patch-note sections may be used.
    history: bool,
}

impl Query {
    fn new(question: &str) -> Self {
        let tokens = text::tokens(question);
        let terms = text::search_terms(&tokens);
        let classified = text::classify_detail(question);
        Self {
            kind: classified.kind,
            without_make: if classified.weak_recipe {
                classified.without_make().kind
            } else {
                classified.kind
            },
            weak_recipe: classified.weak_recipe,
            history: text::asks_about_changes(&tokens),
            tokens,
            terms,
        }
    }

    fn has(&self, words: &[&str]) -> bool {
        self.tokens.iter().any(|t| words.contains(&t.as_str()))
    }

    /// Extra words that find the right section of a page for this kind of question: wiki
    /// text says "found in" and "dropped by" where questions say "where" and "get".
    fn intent_terms(&self, kind: QuestionKind) -> Vec<&'static str> {
        let mut out: Vec<&'static str> = Vec::new();
        match kind {
            QuestionKind::Recipe => out.extend(["crafting", "recipe", "ingredients", "crafted"]),
            QuestionKind::Guide => out.extend([
                "tips",
                "strategy",
                "arena",
                "preparation",
                "summon",
                "weapons",
                "armor",
            ]),
            QuestionKind::WhatNext => {}
            QuestionKind::Fact | QuestionKind::Other => {
                if self.has(&[
                    "where", "wheres", "find", "found", "obtain", "get", "location",
                ]) {
                    out.extend([
                        "found", "obtained", "dropped", "chest", "sold", "spawn", "biome",
                    ]);
                }
                if self.has(&["drop", "drops", "dropped", "loot"]) {
                    out.extend(["drops", "dropped", "loot", "chance"]);
                }
                if self.has(&["sell", "sells", "sold", "buy", "cost", "price", "worth"]) {
                    out.extend(["sold", "sell", "value", "buy", "coins"]);
                }
                if self.has(&["summon", "summons", "spawn", "spawns", "fight"]) {
                    out.extend(["summon", "summoned", "spawn", "spawns"]);
                }
                if self.has(&["damage", "stats", "strong", "dps"]) {
                    out.extend(["damage", "knockback", "critical"]);
                }
            }
        }
        out
    }
}

/// How a crafting question relates to the item it names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RecipeMode {
    /// "How do I craft X": recipes that make X.
    Result,
    /// "What can I make with X": recipes that use X.
    Ingredient,
    /// "What can I craft at X": recipes made at the X station.
    Station,
}

fn recipe_mode(tokens: &[String], start: usize) -> RecipeMode {
    let before = tokens[..start]
        .iter()
        .rev()
        .find(|t| !matches!(t.as_str(), "the" | "a" | "an" | "some" | "my" | "your"));
    match before.map(String::as_str) {
        Some("with" | "using" | "use" | "uses" | "from") => RecipeMode::Ingredient,
        Some("at" | "on") => RecipeMode::Station,
        _ => RecipeMode::Result,
    }
}

/// Collects excerpts up to the limit, without repeating a section.
struct Collector {
    items: Vec<Excerpt>,
    sections: HashSet<i64>,
    limit: usize,
}

impl Collector {
    fn new(limit: usize) -> Self {
        Self {
            items: Vec::new(),
            sections: HashSet::new(),
            limit,
        }
    }

    fn full(&self) -> bool {
        self.items.len() >= self.limit
    }

    fn push(&mut self, excerpt: Excerpt) -> bool {
        if self.full() {
            return false;
        }
        self.items.push(excerpt);
        true
    }

    fn push_section(&mut self, id: i64, excerpt: Excerpt) -> bool {
        if self.full() || self.sections.contains(&id) {
            return false;
        }
        self.sections.insert(id);
        self.items.push(excerpt);
        true
    }

    /// Best first; scores count down from the number of excerpts.
    fn finish(self) -> Vec<Excerpt> {
        let n = self.items.len();
        self.items
            .into_iter()
            .enumerate()
            .map(|(i, mut e)| {
                e.score = (n - i) as f32;
                e
            })
            .collect()
    }
}

/// A section row.
struct Section {
    id: i64,
    ord: i64,
    heading: String,
    text: String,
}

fn section_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Section> {
    Ok(Section {
        id: r.get(0)?,
        ord: r.get(1)?,
        heading: r.get(2)?,
        text: r.get(3)?,
    })
}

/// One retrieval call: the connection, options and prepared question.
struct Run<'a> {
    conn: &'a Connection,
    options: &'a RetrievalOptions,
    names: &'a NameIndex,
    query: Query,
}

impl Run<'_> {
    /// True when a word appears in fewer than three sections: likely a misheard name.
    fn is_rare(&self, token: &str) -> bool {
        let Some(q) = fts_query([token]) else {
            return false;
        };
        self.conn
            .query_row(
                "SELECT count(*) FROM (SELECT rowid FROM sections_fts WHERE sections_fts MATCH ?1 LIMIT 3)",
                params![q],
                |r| r.get::<_, i64>(0),
            )
            .map(|n| n < 3)
            .unwrap_or(false)
    }

    fn excerpt(
        &self,
        source: &str,
        page: &str,
        section: &Section,
        kind: ExcerptKind,
        terms: &[String],
    ) -> Excerpt {
        let lead = section.heading.is_empty();
        let max = if lead {
            self.options.max_lead_chars
        } else {
            self.options.max_excerpt_chars
        };
        // A lead's progression wording ("a Hardmode, post-Plantera broadsword") gives the
        // answer's gate, so it is kept when a long lead is cut.
        let mut terms = terms.to_vec();
        if lead {
            terms.extend(["hardmode".to_owned(), "post".to_owned()]);
        }
        Excerpt {
            source: source.to_owned(),
            page: page.to_owned(),
            heading: (!lead).then(|| section.heading.clone()),
            text: trim_text(&section.text, &terms, max),
            kind,
            score: 0.0,
        }
    }

    /// Normalized names to look recipes up by, best first: the name that matched (an alias
    /// such as "mythril anvil" is more precise than its page "Hardmode Anvils"), the words
    /// the player used, the page title, and singular forms of each ("torches" -> "torch").
    fn name_candidates(&self, entity: &EntityMatch) -> Vec<String> {
        let said = self.query.tokens[entity.start..entity.end].join(" ");
        let mut out: Vec<String> = Vec::new();
        for name in [
            entity.name.clone(),
            said,
            normalize_name(entity.target.name()),
        ] {
            let singular = [name.strip_suffix('s'), name.strip_suffix("es")];
            for v in std::iter::once(name.as_str()).chain(singular.into_iter().flatten()) {
                if v.len() > 2 && !out.iter().any(|o| o == v) {
                    out.push(v.to_owned());
                }
            }
        }
        out
    }

    /// The walkthrough section that best matches the player's stage and the two sections
    /// after it (what comes next). A pre-Hardmode stage reads the main page, a Hardmode stage
    /// the Hardmode subpage when there is one; with nothing to go on, the start of the guide.
    fn add_walkthrough(&self, pages: &[PageRef], out: &mut Collector) -> Result<()> {
        let toks = &self.query.tokens;
        let pre = toks.iter().any(|t| t == "prehardmode")
            || toks.windows(2).any(|w| w[0] == "pre" && w[1] == "hardmode");
        let hard = !pre && toks.iter().any(|t| t == "hardmode");
        let is_hard_page = |p: &PageRef| normalize_name(&p.title).contains("hardmode");
        let mut chosen: Vec<&PageRef> = match (pre, hard) {
            (true, _) => pages.iter().filter(|p| !is_hard_page(p)).collect(),
            (_, true) => pages.iter().filter(|p| is_hard_page(p)).collect(),
            _ => pages.iter().collect(),
        };
        if chosen.is_empty() {
            chosen = pages.iter().collect();
        }
        let pages = chosen;
        // Stage words pick the page; the rest ("skeletron", "plantera") pick the section.
        let terms: Vec<String> = self
            .query
            .terms
            .iter()
            .filter(|t| !is_stage_word(t))
            .cloned()
            .collect();

        let best: Vec<(Section, i64)> = match fts_query(&terms) {
            Some(q) => {
                let ids: Vec<String> = pages.iter().map(|p| p.id.to_string()).collect();
                let sql = format!(
                    "SELECT s.id, s.ord, s.heading, s.text, s.page_id
                     FROM sections_fts JOIN sections s ON s.id = sections_fts.rowid
                     WHERE sections_fts MATCH ?1 AND s.page_id IN ({}) AND length(s.text) > 0
                     ORDER BY {BM25} LIMIT 10",
                    ids.join(",")
                );
                let mut stmt = self.conn.prepare_cached(&sql).map_err(db_err)?;
                stmt.query_map(params![q], |r| Ok((section_row(r)?, r.get::<_, i64>(4)?)))
                    .map_err(db_err)?
                    .collect::<rusqlite::Result<Vec<_>>>()
                    .map_err(db_err)?
                    .into_iter()
                    .find(|(s, _)| !self.skips(&s.heading))
                    .into_iter()
                    .collect()
            }
            None => Vec::new(),
        };
        let mut picks: Vec<(Section, i64)> = Vec::new();
        match best.into_iter().next() {
            Some((first, page_id)) => {
                let ord = first.ord;
                picks.push((first, page_id));
                // What comes after the player's stage is in the following sections.
                let next = self.sections_from(page_id, ord, 2)?;
                picks.extend(next.into_iter().map(|s| (s, page_id)));
            }
            None => {
                let start = pages[0].id;
                picks.extend(
                    self.sections_from(start, -1, 2)?
                        .into_iter()
                        .map(|s| (s, start)),
                );
            }
        }
        for (s, page_id) in picks.into_iter().take(3) {
            if let Some(page) = pages.iter().find(|p| p.id == page_id) {
                let e = self.excerpt(&page.source, &page.title, &s, ExcerptKind::Search, &terms);
                out.push_section(s.id, e);
            }
        }
        Ok(())
    }

    fn page_by_title(&self, title: &str) -> Result<Option<PageRef>> {
        self.conn
            .query_row(
                "SELECT id, source, title FROM pages WHERE title_norm = ?1 ORDER BY id LIMIT 1",
                params![normalize_name(title)],
                |r| {
                    Ok(PageRef {
                        id: r.get(0)?,
                        source: r.get(1)?,
                        title: r.get(2)?,
                    })
                },
            )
            .optional()
            .map_err(db_err)
    }

    /// For "how do I beat X": up to two sections of the wiki's "Guide:X strategies" page.
    /// Returns whether any were added.
    fn add_strategy_guide(
        &self,
        title: &str,
        terms: &[String],
        out: &mut Collector,
    ) -> Result<bool> {
        let Some(guide) = self.page_by_title(&strategy_title(title))? else {
            return Ok(false);
        };
        let mut sections = self.page_sections(guide.id, terms, 2)?;
        if sections.is_empty() {
            sections = self.sections_from(guide.id, -1, 2)?;
        }
        let mut added = false;
        for s in sections {
            let e = self.excerpt(&guide.source, &guide.title, &s, ExcerptKind::Page, terms);
            added |= out.push_section(s.id, e);
        }
        Ok(added)
    }

    /// Section-finding words for one named page: the question's other words plus the
    /// kind's intent words.
    fn page_terms(&self, entity: &EntityMatch, kind: QuestionKind) -> Vec<String> {
        let entity_tokens: HashSet<&str> = self.query.tokens[entity.start..entity.end]
            .iter()
            .map(String::as_str)
            .collect();
        let mut terms: Vec<String> = self
            .query
            .terms
            .iter()
            .filter(|t| !entity_tokens.contains(t.as_str()))
            .cloned()
            .collect();
        for t in self.query.intent_terms(kind) {
            if !terms.iter().any(|x| x == t) {
                terms.push(t.to_owned());
            }
        }
        if self.query.history {
            // "When was it nerfed?": the patch notes are in the History section.
            terms.push("history".to_owned());
        }
        terms
    }

    /// Excerpts for one named page. `index` is its rank (0 leads and gets extra sections);
    /// `first_named` says it comes first in the question.
    fn add_entity(
        &self,
        entity: &EntityMatch,
        index: usize,
        first_named: bool,
        strategy: bool,
        out: &mut Collector,
    ) -> Result<()> {
        let recipe_wanted =
            self.query.kind == QuestionKind::Recipe && (first_named || !self.query.weak_recipe);
        let names = self.name_candidates(entity);
        match &entity.target {
            Target::Page { id, source, title } => {
                let lead = self.sections_from(*id, -1, 1)?.into_iter().next();
                let mut has_recipe = false;
                let mut recipe = None;
                if recipe_wanted {
                    let mode = recipe_mode(&self.query.tokens, entity.start);
                    recipe = self.recipe_excerpt(source, title, &names, mode)?;
                }
                // "Make" without a recipe ("make an arena for the Wall of Flesh") is read as
                // the question it is without "make".
                let kind = if self.query.kind == QuestionKind::Recipe && recipe.is_none() {
                    self.query.without_make
                } else {
                    self.query.kind
                };
                let page_terms = self.page_terms(entity, kind);
                let mut trim_terms = self.query.terms.clone();
                trim_terms.extend(self.query.intent_terms(kind).into_iter().map(String::from));

                if let Some(lead) = lead {
                    let e = self.excerpt(source, title, &lead, ExcerptKind::Page, &trim_terms);
                    out.push_section(lead.id, e);
                }
                if let Some(e) = recipe {
                    has_recipe = out.push(e);
                }
                let has_guide = kind == QuestionKind::Guide
                    && strategy
                    && self.add_strategy_guide(title, &page_terms, out)?;
                let extra = if has_recipe || kind == QuestionKind::WhatNext {
                    // A recipe row says it all; for "what next" the walkthrough leads.
                    0
                } else if index == 0 && !has_guide {
                    2
                } else if index == 0 {
                    1
                } else {
                    // Named besides the main thing: its lead is enough.
                    0
                };
                if extra > 0 {
                    let mut added = 0;
                    for s in self.page_sections(*id, &page_terms, extra + 1)? {
                        if added == extra {
                            break;
                        }
                        let e = self.excerpt(source, title, &s, ExcerptKind::Page, &trim_terms);
                        if out.push_section(s.id, e) {
                            added += 1;
                        }
                    }
                }
            }
            Target::RecipeResult { source, result } => {
                if self.query.weak_recipe && !first_named {
                    // Its recipe is all there is, and this "make" question is not about it.
                    return Ok(());
                }
                let mode = if recipe_wanted {
                    recipe_mode(&self.query.tokens, entity.start)
                } else {
                    RecipeMode::Result
                };
                if let Some(e) = self.recipe_excerpt(source, result, &names, mode)? {
                    out.push(e);
                }
            }
        }
        Ok(())
    }

    /// Full-text search over all sections, adding up to `fill` excerpts from pages not used
    /// yet. Takes one section per page, two when the question named nothing.
    fn add_search(
        &self,
        terms: &[String],
        fill: usize,
        named_nothing: bool,
        out: &mut Collector,
    ) -> Result<()> {
        let Some(q) = fts_query(terms) else {
            return Ok(());
        };
        let skip_pages: Vec<String> = out.items.iter().map(|e| e.page.clone()).collect();
        let per_page = if named_nothing { 2 } else { 1 };
        let sql = format!(
            "SELECT s.id, s.ord, s.heading, s.text, p.title, p.source, p.id
             FROM sections_fts JOIN sections s ON s.id = sections_fts.rowid
             JOIN pages p ON p.id = s.page_id
             WHERE sections_fts MATCH ?1 ORDER BY {BM25} LIMIT ?2"
        );
        let mut stmt = self.conn.prepare_cached(&sql).map_err(db_err)?;
        let rows = stmt
            .query_map(params![q, (fill * 6) as i64], |r| {
                Ok((
                    section_row(r)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, String>(5)?,
                    r.get::<_, i64>(6)?,
                ))
            })
            .map_err(db_err)?;
        let mut added = 0;
        let mut per: Vec<(String, usize)> = Vec::new();
        for row in rows {
            if added >= fill || out.full() {
                break;
            }
            let (s, title, source, page_id) = row.map_err(db_err)?;
            // A "may refer to" list is never better evidence than the pages it lists.
            if skip_pages.contains(&title)
                || out.sections.contains(&s.id)
                || self.skips(&s.heading)
                || self.names.is_disambiguation(page_id)
            {
                continue;
            }
            let slot = match per.iter().position(|(t, _)| *t == title) {
                Some(i) => i,
                None => {
                    per.push((title.clone(), 0));
                    per.len() - 1
                }
            };
            if per[slot].1 >= per_page {
                continue;
            }
            let e = self.excerpt(&source, &title, &s, ExcerptKind::Search, terms);
            if out.push_section(s.id, e) {
                per[slot].1 += 1;
                added += 1;
            }
        }
        Ok(())
    }

    /// Whether a section is left out (Trivia, ...; History unless the question asks about
    /// changes).
    fn skips(&self, heading: &str) -> bool {
        self.options.skips(heading, self.query.history)
    }

    /// Sections of one page that match any of the terms. Sections whose heading names one of
    /// the terms come first ("Items sold" for a "sell" question, ahead of NPC quotes that
    /// happen to say "sell" a lot), then the rest by full-text rank.
    fn page_sections(&self, page_id: i64, terms: &[String], limit: usize) -> Result<Vec<Section>> {
        let Some(fts) = fts_query(terms) else {
            return Ok(Vec::new());
        };
        let sql = format!(
            "SELECT s.id, s.ord, s.heading, s.text
             FROM sections_fts JOIN sections s ON s.id = sections_fts.rowid
             WHERE sections_fts MATCH ?1 AND s.page_id = ?2 AND length(s.text) > 0
             ORDER BY {BM25} LIMIT ?3"
        );
        let mut stmt = self.conn.prepare_cached(&sql).map_err(db_err)?;
        let rows = stmt
            .query_map(params![fts, page_id, (limit + 12) as i64], section_row)
            .map_err(db_err)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(db_err)?;
        let stems: Vec<String> = terms.iter().map(|t| stem(t)).collect();
        let named = |s: &Section| {
            text::tokens(&s.heading)
                .iter()
                .any(|h| stems.iter().any(|st| h.starts_with(st.as_str())))
        };
        let (mut first, rest): (Vec<Section>, Vec<Section>) = rows.into_iter().partition(named);
        first.extend(rest);
        Ok(self.keep(first, limit))
    }

    /// Non-empty sections of a page after section `ord`, in page order.
    fn sections_from(&self, page_id: i64, ord: i64, limit: usize) -> Result<Vec<Section>> {
        let mut stmt = self
            .conn
            .prepare_cached(
                "SELECT id, ord, heading, text FROM sections
                 WHERE page_id = ?1 AND ord > ?2 AND length(text) > 0 ORDER BY ord LIMIT ?3",
            )
            .map_err(db_err)?;
        let rows = stmt
            .query_map(params![page_id, ord, (limit + 8) as i64], section_row)
            .map_err(db_err)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(db_err)?;
        Ok(self.keep(rows, limit))
    }

    /// Drops skipped sections (History, Trivia, ...) and keeps the first `limit`.
    fn keep(&self, rows: Vec<Section>, limit: usize) -> Vec<Section> {
        rows.into_iter()
            .filter(|s| !self.skips(&s.heading))
            .take(limit)
            .collect()
    }

    /// A recipe excerpt for the page or recipe result `page`, looked up by the first of
    /// `names` that has recipes. `None` when none has.
    fn recipe_excerpt(
        &self,
        source: &str,
        page: &str,
        names: &[String],
        mode: RecipeMode,
    ) -> Result<Option<Excerpt>> {
        let mut text = String::new();
        for norm in names {
            text = match mode {
                RecipeMode::Result => self.recipes_making(norm)?,
                RecipeMode::Ingredient => self.recipes_using(norm)?,
                RecipeMode::Station => self.recipes_at(norm)?,
            };
            if !text.is_empty() {
                break;
            }
        }
        if text.is_empty() {
            return Ok(None);
        }
        Ok(Some(Excerpt {
            source: source.to_owned(),
            page: page.to_owned(),
            heading: None,
            text,
            kind: ExcerptKind::Recipe,
            score: 0.0,
        }))
    }

    /// Recipes that make the item, one per line.
    fn recipes_making(&self, norm: &str) -> Result<String> {
        let recipes = self.recipes(
            "SELECT id, result, result_amount, station FROM recipes
             WHERE result_norm = ?1 ORDER BY station IN ('Shimmer', 'Chlorophyte Extractinator'), id
             LIMIT 6",
            norm,
        )?;
        Ok(recipes
            .iter()
            .map(RecipeRow::render)
            .collect::<Vec<_>>()
            .join("\n"))
    }

    /// Recipes that use the item as an ingredient.
    fn recipes_using(&self, norm: &str) -> Result<String> {
        let recipes = self.recipes(
            "SELECT DISTINCT r.id, r.result, r.result_amount, r.station FROM recipes r
             JOIN recipe_ingredients i ON i.recipe_id = r.id
             WHERE i.name_norm = ?1
             ORDER BY r.station IN ('Shimmer', 'Chlorophyte Extractinator'), r.result LIMIT 12",
            norm,
        )?;
        if recipes.is_empty() {
            return Ok(String::new());
        }
        let name: String = self
            .conn
            .query_row(
                "SELECT name FROM recipe_ingredients WHERE name_norm = ?1 LIMIT 1",
                params![norm],
                |r| r.get(0),
            )
            .map_err(db_err)?;
        let lines: Vec<String> = recipes.iter().map(RecipeRow::render).collect();
        Ok(format!("Recipes that use {name}:\n{}", lines.join("\n")))
    }

    /// Items crafted at a station, grouped by the station text that names it ("Mythril Anvil
    /// or Orichalcum Anvil").
    fn recipes_at(&self, norm: &str) -> Result<String> {
        let needle = format!(" {norm} ");
        let mut stmt = self
            .conn
            .prepare_cached("SELECT DISTINCT station FROM recipes ORDER BY station")
            .map_err(db_err)?;
        let stations: Vec<String> = stmt
            .query_map([], |r| r.get::<_, String>(0))
            .map_err(db_err)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(db_err)?
            .into_iter()
            .filter(|s| format!(" {} ", normalize_name(s)).contains(&needle))
            .take(3)
            .collect();
        let mut by_station = self
            .conn
            .prepare_cached(
                "SELECT result FROM recipes WHERE station = ?1 GROUP BY result_norm ORDER BY result",
            )
            .map_err(db_err)?;
        let mut lines = Vec::new();
        for station in stations {
            let results: Vec<String> = by_station
                .query_map(params![station], |r| r.get::<_, String>(0))
                .map_err(db_err)?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(db_err)?;
            const SHOWN: usize = 30;
            let more = results.len().saturating_sub(SHOWN);
            let mut line = format!(
                "Crafted at {station}: {}",
                results
                    .iter()
                    .take(SHOWN)
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ")
            );
            if more > 0 {
                line.push_str(&format!(" (and {more} more)"));
            }
            lines.push(line);
        }
        Ok(lines.join("\n"))
    }

    fn recipes(&self, sql: &str, norm: &str) -> Result<Vec<RecipeRow>> {
        let mut stmt = self.conn.prepare_cached(sql).map_err(db_err)?;
        let heads = stmt
            .query_map(params![norm], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, String>(3)?,
                ))
            })
            .map_err(db_err)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(db_err)?;
        let mut ing = self
            .conn
            .prepare_cached(
                "SELECT name, amount FROM recipe_ingredients WHERE recipe_id = ?1 ORDER BY ord",
            )
            .map_err(db_err)?;
        let mut out = Vec::new();
        for (id, result, amount, station) in heads {
            let ingredients = ing
                .query_map(params![id], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
                })
                .map_err(db_err)?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(db_err)?;
            out.push(RecipeRow {
                result,
                amount,
                station,
                ingredients,
            });
        }
        Ok(out)
    }
}

struct RecipeRow {
    result: String,
    amount: i64,
    station: String,
    ingredients: Vec<(String, i64)>,
}

impl RecipeRow {
    /// "Terra Blade: True Night's Edge (1), True Excalibur (1), Broken Hero Sword (1) @ Mythril
    /// Anvil or Orichalcum Anvil"; a stack result reads "Torch (makes 3): ...".
    fn render(&self) -> String {
        let items: Vec<String> = self
            .ingredients
            .iter()
            .map(|(name, n)| format!("{name} ({n})"))
            .collect();
        let made = if self.amount > 1 {
            format!(" (makes {})", self.amount)
        } else {
            String::new()
        };
        format!(
            "{}{made}: {} @ {}",
            self.result,
            items.join(", "),
            self.station
        )
    }
}

/// An FTS5 query that matches any of the terms, or `None` when there are none.
fn fts_query<I, S>(terms: I) -> Option<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let parts: Vec<String> = terms
        .into_iter()
        .map(|t| t.as_ref().replace('"', ""))
        .filter(|t| !t.trim().is_empty())
        .map(|t| format!("\"{t}\""))
        .collect();
    (!parts.is_empty()).then(|| parts.join(" OR "))
}

/// Cuts a long section down to its most relevant lines, keeping page order. Lines that mention
/// more of the terms win, then the lines just after them (an infobox "Drops" line is followed
/// by the drops), then earlier lines.
pub(crate) fn trim_text(text: &str, terms: &[String], max_chars: usize) -> String {
    let text = text.trim();
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    let paragraphs: Vec<&str> = text
        .split('\n')
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .collect();
    let stems: Vec<String> = terms
        .iter()
        .map(|t| {
            t.chars()
                .take(t.chars().count().saturating_sub(2).max(4))
                .collect()
        })
        .collect();
    let base: Vec<usize> = paragraphs
        .iter()
        .map(|p| {
            let lower = p.to_lowercase();
            stems.iter().filter(|s| lower.contains(s.as_str())).count()
        })
        .collect();
    let score = |i: usize| {
        let after_match = base[i.saturating_sub(4)..i].iter().any(|&b| b > 0);
        base[i] * 2 + usize::from(after_match)
    };
    let mut order: Vec<usize> = (0..paragraphs.len()).collect();
    order.sort_by_key(|&i| (std::cmp::Reverse(score(i)), i));

    let mut chosen: Vec<usize> = Vec::new();
    let mut used = 0;
    for i in order {
        // The line, a newline and a possible "… " gap marker.
        let len = paragraphs[i].chars().count() + 3;
        if used + len > max_chars {
            continue;
        }
        used += len;
        chosen.push(i);
    }
    if chosen.is_empty() {
        let first = paragraphs.first().copied().unwrap_or(text);
        return cut(first, max_chars);
    }
    chosen.sort_unstable();
    let mut out = String::new();
    let mut last: Option<usize> = None;
    for i in chosen {
        if !out.is_empty() {
            out.push('\n');
        }
        if last.is_some_and(|l| i > l + 1) || (last.is_none() && i > 0) {
            out.push_str("… ");
        }
        out.push_str(paragraphs[i]);
        last = Some(i);
    }
    out
}

/// Cuts text to at most `max` characters at a word boundary, with an ellipsis.
fn cut(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let mut s: String = text.chars().take(max.saturating_sub(1)).collect();
    if let Some(space) = s.rfind(' ') {
        s.truncate(space);
    }
    s.push('…');
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_db;

    fn retriever() -> WikiRetriever {
        WikiRetriever::from_connection(test_db::build(), RetrievalOptions::default()).unwrap()
    }

    fn pages(excerpts: &[Excerpt]) -> Vec<&str> {
        excerpts.iter().map(|e| e.page.as_str()).collect()
    }

    #[test]
    fn recipe_question_gets_lead_then_recipe() {
        let r = retriever();
        let ex = r.retrieve("How do I craft the Terra Blade?", 6).unwrap();
        assert_eq!(ex[0].page, "Terra Blade");
        assert_eq!(ex[0].kind, ExcerptKind::Page);
        assert_eq!(ex[0].heading, None);
        assert_eq!(ex[1].kind, ExcerptKind::Recipe);
        assert_eq!(
            ex[1].text,
            "Terra Blade: True Night's Edge (1), Broken Hero Sword (1) @ Mythril Anvil or Orichalcum Anvil"
        );
        assert!(ex.windows(2).all(|w| w[0].score > w[1].score));
    }

    #[test]
    fn stack_recipes_and_alternatives() {
        let r = retriever();
        let ex = r.retrieve("how do you make torches", 6).unwrap();
        let recipe = ex.iter().find(|e| e.kind == ExcerptKind::Recipe).unwrap();
        assert_eq!(recipe.text, "Torch (makes 3): Gel (1), Wood (1) @ By Hand");
    }

    #[test]
    fn ingredient_and_station_questions() {
        let r = retriever();
        let ex = r
            .retrieve("what can I make with a broken hero sword", 6)
            .unwrap();
        let recipe = ex.iter().find(|e| e.kind == ExcerptKind::Recipe).unwrap();
        assert!(
            recipe
                .text
                .starts_with("Recipes that use Broken Hero Sword:"),
            "{}",
            recipe.text
        );
        assert!(recipe.text.contains("Terra Blade:"));

        let ex = r
            .retrieve("what can I craft at a mythril anvil", 6)
            .unwrap();
        let recipe = ex.iter().find(|e| e.kind == ExcerptKind::Recipe).unwrap();
        assert_eq!(
            recipe.text,
            "Crafted at Mythril Anvil or Orichalcum Anvil: Terra Blade"
        );
        assert_eq!(ex[0].page, "Hardmode Anvils");
    }

    #[test]
    fn page_sections_follow_the_question() {
        let r = retriever();
        let ex = r.retrieve("where do I find hermes boots", 6).unwrap();
        assert_eq!(ex[0].page, "Hermes Boots");
        assert!(
            ex.iter().any(|e| e.heading.as_deref() == Some("Obtaining")),
            "{ex:#?}"
        );
    }

    #[test]
    fn aliases_and_misheard_names() {
        let r = retriever();
        assert_eq!(
            r.retrieve("what does eoc drop", 3).unwrap()[0].page,
            "Eye of Cthulhu"
        );
        assert_eq!(
            r.retrieve("where do I find hermies boots", 3).unwrap()[0].page,
            "Hermes Boots"
        );
        assert_eq!(
            r.retrieve("how do i craft the terrablade", 3).unwrap()[0].page,
            "Terra Blade"
        );
    }

    #[test]
    fn full_text_when_nothing_is_named() {
        let r = retriever();
        let ex = r.retrieve("which boss guards the old man", 4).unwrap();
        assert!(pages(&ex).contains(&"Skeletron"), "{ex:#?}");
        assert!(ex.iter().all(|e| e.kind == ExcerptKind::Search));
    }

    #[test]
    fn what_next_reads_the_walkthrough() {
        let r = retriever();
        let ex = r
            .retrieve("what should I do next Pre-Hardmode, post-Skeletron", 6)
            .unwrap();
        assert_eq!(ex[0].page, "Guide:Walkthrough");
        assert_eq!(ex[0].heading.as_deref(), Some("Skeletron"));
        // The section after the player's stage comes next.
        assert_eq!(ex[1].heading.as_deref(), Some("Wall of Flesh"));

        let ex = r.retrieve("what should I do next", 6).unwrap();
        assert_eq!(ex[0].page, "Guide:Walkthrough");
        assert_eq!(ex[0].heading, None);

        // A Hardmode player gets the Hardmode part of the walkthrough; a pre-Hardmode one
        // never does.
        let ex = r
            .retrieve("I'm in hardmode, what should I do next?", 6)
            .unwrap();
        assert_eq!(ex[0].page, "Guide:Walkthrough/Hardmode", "{ex:#?}");
        let ex = r
            .retrieve("what next Pre-Hardmode, post-Eye of Cthulhu", 6)
            .unwrap();
        assert!(
            ex.iter().all(|e| e.page != "Guide:Walkthrough/Hardmode"),
            "{ex:#?}"
        );
    }

    /// Item 2: "sells" and "summons" are generic verbs, not the aliases "Sell" and "Summon".
    #[test]
    fn inflected_verbs_do_not_match_pages() {
        let r = retriever();
        // Named pages are Page excerpts; a full-text hit on "sells" is fine.
        let named = |ex: &[Excerpt], page: &str| {
            ex.iter()
                .any(|e| e.page == page && e.kind == ExcerptKind::Page)
        };
        let ex = r.retrieve("who sells wire", 6).unwrap();
        assert_eq!(ex[0].page, "Wire");
        assert!(!named(&ex, "Value"), "{ex:#?}");
        let ex = r.retrieve("what summons skeletron", 6).unwrap();
        assert_eq!(ex[0].page, "Skeletron");
        assert!(!named(&ex, "Summon weapons"), "{ex:#?}");
    }

    /// Item 10: a section whose heading names the question's intent comes first.
    #[test]
    fn headings_that_match_the_intent_come_first() {
        let r = retriever();
        let ex = r.retrieve("what does the merchant sell", 6).unwrap();
        assert_eq!(ex[0].page, "Merchant");
        assert_eq!(ex[1].heading.as_deref(), Some("Items sold"), "{ex:#?}");
    }

    /// Item 8: a "may refer to" page is replaced by the pages it lists.
    #[test]
    fn disambiguation_pages_expand_to_their_targets() {
        let r = retriever();
        let ex = r.retrieve("where do I find chlorophyte", 6).unwrap();
        let got = pages(&ex);
        assert!(got.contains(&"Chlorophyte Ore"), "{ex:#?}");
        assert!(!got.contains(&"Chlorophyte"), "{ex:#?}");
    }

    /// Round 2, item 3: the meaning of a "may refer to" page is picked by the question's
    /// content words, never by its verb; with none, the list order stands.
    #[test]
    fn disambiguation_ignores_the_verb() {
        let r = retriever();
        let ex = r.retrieve("how do I summon the queen", 6).unwrap();
        assert_eq!(ex[0].page, "Queen Bee", "{ex:#?}");
        let ex = r.retrieve("where do I get the queen staff", 6).unwrap();
        assert_eq!(ex[0].page, "Queen Spider Staff", "{ex:#?}");
    }

    /// Round 2, item 4: a thing (boss, item) named in passing with a category page leads, and
    /// the category page gets only its lead.
    #[test]
    fn things_lead_category_pages_mentioned_in_passing() {
        let r = retriever();
        let ex = r
            .retrieve("what armor should I use against the brain of cthulhu", 6)
            .unwrap();
        assert_eq!(ex[0].page, "Brain of Cthulhu", "{ex:#?}");
        assert_eq!(
            ex.iter().filter(|e| e.page == "Armor").count(),
            1,
            "{ex:#?}"
        );
        let ex = r
            .retrieve("best arena for the brain of cthulhu", 6)
            .unwrap();
        assert_eq!(ex[0].page, "Brain of Cthulhu", "{ex:#?}");
        assert_eq!(
            ex.iter().filter(|e| e.page == "Guide:Arena").count(),
            1,
            "{ex:#?}"
        );
    }

    /// Round 3, item 2: places, events and bosses keep question order; only list and guide
    /// pages step back. The strategy guide comes from the first page that has one.
    #[test]
    fn places_and_events_keep_question_order() {
        let r = retriever();
        let ex = r
            .retrieve("how do I survive the dungeon with a terra blade", 6)
            .unwrap();
        assert_eq!(ex[0].page, "The Dungeon", "{ex:#?}");
        let ex = r
            .retrieve("how do I beat skeletron with a terra blade", 6)
            .unwrap();
        assert_eq!(ex[0].page, "Skeletron", "{ex:#?}");
        assert_eq!(ex[1].page, "Guide:Skeletron strategies", "{ex:#?}");
        let ex = r
            .retrieve("how do I beat the dungeon and skeletron", 6)
            .unwrap();
        assert_eq!(ex[0].page, "The Dungeon", "{ex:#?}");
        assert!(
            pages(&ex).contains(&"Guide:Skeletron strategies"),
            "{ex:#?}"
        );
    }

    /// Patch notes stay out unless the question asks about changes.
    #[test]
    fn history_only_for_change_questions() {
        let r = retriever();
        let ex = r.retrieve("how do I summon the eye of cthulhu", 6).unwrap();
        assert!(
            ex.iter().all(|e| e.heading.as_deref() != Some("History")),
            "{ex:#?}"
        );
        let ex = r
            .retrieve("when was the eye of cthulhu changed", 6)
            .unwrap();
        assert!(
            ex.iter().any(|e| e.heading.as_deref() == Some("History")),
            "{ex:#?}"
        );
    }

    /// The biggest wiki sections (Item IDs, 248 KB) are cut to the excerpt limit.
    #[test]
    fn huge_sections_are_capped() {
        let lines: String = (0..20_000)
            .map(|i| format!("Item {i}: Some Item Name {i}\n"))
            .collect();
        assert!(lines.len() > 250_000);
        let out = trim_text(&lines, &["item".into(), "4242".into()], 1800);
        assert!(out.chars().count() <= 1800);
        assert!(out.contains("Item 4242"));
        let one_line = "word ".repeat(60_000);
        assert!(trim_text(&one_line, &[], 1800).chars().count() <= 1800);
    }

    #[test]
    fn boss_questions_use_the_strategy_guide() {
        let r = retriever();
        let ex = r.retrieve("how do I beat skeletron", 6).unwrap();
        assert_eq!(ex[0].page, "Skeletron");
        assert_eq!(ex[1].page, "Guide:Skeletron strategies", "{ex:#?}");
    }

    #[test]
    fn search_uses_the_matched_spelling() {
        let toks = text::tokens("how do I beat the moonlord");
        let entity = EntityMatch {
            target: Target::Page {
                id: 1,
                source: "terraria".into(),
                title: "Moon Lord".into(),
            },
            start: 5,
            end: 6,
            quality: 1,
            name: "moon lord".into(),
        };
        assert_eq!(
            search_terms_with_names(&toks, &[entity]),
            ["beat", "moon", "lord"]
        );
    }

    #[test]
    fn respects_the_limit() {
        let r = retriever();
        assert_eq!(r.retrieve("how do I beat skeletron", 1).unwrap().len(), 1);
        assert!(r.retrieve("how do I beat skeletron", 0).unwrap().is_empty());
        assert!(r.retrieve("", 5).unwrap().is_empty());
    }

    #[test]
    fn rejects_other_schema_versions() {
        let conn = test_db::build();
        conn.execute(
            "UPDATE meta SET value = '999' WHERE key = 'schema_version'",
            [],
        )
        .unwrap();
        let err = WikiRetriever::from_connection(conn, RetrievalOptions::default())
            .err()
            .unwrap();
        assert!(matches!(err, Error::Database(_)), "{err}");
    }

    #[test]
    fn missing_file_is_a_database_error() {
        let err = WikiRetriever::open(Path::new("no/such/wiki.db"))
            .err()
            .unwrap();
        assert!(matches!(err, Error::Database(_)));
    }

    #[test]
    fn trims_long_sections_to_relevant_paragraphs() {
        let filler = "Filler text about nothing in particular. ".repeat(10);
        let body = format!("{filler}\n{filler}\nThe boots are found in chests.\n{filler}");
        let out = trim_text(&body, &["found".into(), "chests".into()], 500);
        assert!(out.chars().count() <= 500, "{}", out.len());
        assert!(out.contains("found in chests"));
        assert_eq!(cut("one two three four", 9), "one two…");
    }
}
