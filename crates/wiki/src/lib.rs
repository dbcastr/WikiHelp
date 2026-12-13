//! Offline wiki pipeline: ZIM reader, HTML cleaning and recipe extraction (PLAN steps 2–4).
//!
//! - [`zim`]: read entries, redirects and cluster blobs from a ZIM file.
//! - [`parse_page`]: one parse of a page's HTML into cleaned per-heading [`Section`]s, the
//!   recipes of its `table.recipes` tables, its categories and soft (meta refresh) redirects.
//! - [`vocabulary_kind`]: classify a page for the Whisper vocabulary from its categories.

pub mod page;
pub mod recipes;
mod text;
pub mod zim;

pub use page::{Page, Section, parse_page, percent_decode};
pub use recipes::{BY_HAND, TableRecipes, canonical_station, parse_recipe_table, recipe_line};
pub use zim::{Cluster, Entry, EntryKind, Header, Zim, ZimError};

/// Display title of a ZIM entry: its stored title, or the path with underscores as spaces.
pub fn display_title(entry: &Entry) -> String {
    if entry.raw_title.is_empty() {
        entry.path.replace('_', " ")
    } else {
        entry.raw_title.clone()
    }
}

/// Vocabulary kind of a page from its visible categories, or `None` when no game-term
/// category applies. One of `wikihelp_core::schema::VOCABULARY_KINDS` except `"other"`.
///
/// Precedence: boss > event > biome > npc > item (a boss is also an NPC; some NPCs are also
/// items, e.g. critters).
pub fn vocabulary_kind(categories: &[String]) -> Option<&'static str> {
    let has = |pred: &dyn Fn(&str) -> bool| categories.iter().any(|c| pred(c));
    if has(&|c| c == "Boss NPCs" || c == "Bosses") {
        Some("boss")
    } else if has(&|c| c == "Events" || c.ends_with(" events")) {
        Some("event")
    } else if has(&|c| c == "Environments" || c == "Biomes" || c.ends_with(" biomes")) {
        Some("biome")
    } else if has(&|c| c.ends_with(" NPCs")) {
        Some("npc")
    } else if has(&|c| c.ends_with(" items")) {
        Some("item")
    } else {
        None
    }
}
