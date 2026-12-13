//! Walks the ZIM's HTML articles in cluster order, decompressing each cluster once and parsing
//! its pages in parallel. Results come back in a fixed order, so builds are reproducible.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::Duration;

use rayon::prelude::*;
use wiki::{Entry, EntryKind, Page, Zim, parse_page};

use crate::error::{BuildError, Result};

/// Namespace of articles, redirects and assets in ZIM v6.1+ files.
pub const CONTENT_NS: char = 'C';
const HTML_MIME: &str = "text/html";
/// Entries read between two calls of the [`Index::read`] callback.
const TICK: usize = 1024;

/// The ZIM's directory split into HTML pages and redirects (content namespace only).
pub struct Index {
    pub html: Vec<Entry>,
    pub redirects: Vec<Entry>,
}

impl Index {
    /// Reads every directory entry. `tick` gets the number of entries read so far every
    /// thousand or so entries; an error from it stops the scan.
    pub fn read(zim: &Zim, mut tick: impl FnMut(usize) -> Result<()>) -> Result<Self> {
        let mut html = Vec::new();
        let mut redirects = Vec::new();
        for (i, e) in zim.entries().enumerate() {
            if i % TICK == 0 {
                tick(i)?;
            }
            let e = e?;
            if e.namespace != CONTENT_NS {
                continue;
            }
            match e.kind {
                EntryKind::Redirect { .. } => redirects.push(e),
                EntryKind::Content { .. } if zim.mime_of(&e) == Some(HTML_MIME) => html.push(e),
                _ => {}
            }
        }
        tick(zim.entry_count() as usize)?;
        Ok(Self { html, redirects })
    }
}

/// Path prefixes of pages left out of the database: category listings, old-gen/3DS
/// ("Legacy:") copies of articles, and wiki housekeeping. ("Format:C" is a real item, a yoyo,
/// so there is no "Format:" prefix here; formatting subpages are caught by their category.)
const EXCLUDED_PREFIXES: &[&str] = &[
    "Category:",
    "_categories_partials_",
    "Legacy:",
    "Template:",
    "Module:",
    "User:",
    "File:",
    "MediaWiki:",
    "Help:",
];

/// Translated subpages end in a language code, e.g. `Zenith/vi`. The app answers in English.
const LANGUAGE_CODES: &[&str] = &[
    "ar", "be", "bg", "ca", "cs", "da", "de", "el", "es", "et", "fa", "fi", "fr", "he", "hi", "hr",
    "hu", "id", "it", "ja", "ko", "lt", "lv", "ms", "nl", "no", "pl", "pt", "pt-br", "ro", "ru",
    "sk", "sl", "sr", "sv", "th", "tr", "uk", "vi", "yue", "zh", "zh-hans", "zh-hant",
];

/// Path endings of housekeeping subpages: list generators (`Tools/static/gen`), tab
/// layouts that duplicate their base page (`Recipes/Work_Bench/tabber`), edit copies and
/// sandboxes.
const EXCLUDED_SUFFIXES: &[&str] = &["/static/gen", "/tabber", "/editcopy", "/Sandbox"];

/// Categories of template fragments that only exist to be transcluded into other pages
/// (their content, if any, is already on the main page).
const EXCLUDED_CATEGORIES: &[&str] = &[
    "Data templates",
    "Formatting subpages",
    "Static subpages",
    "Crafting tree subpages",
    "Pages to transclude",
];

/// Why a page is left out of the database, or `None` to keep it.
pub fn exclusion(path: &str, page: &Page) -> Option<&'static str> {
    if page.soft_redirect.is_some() {
        return Some("soft redirect");
    }
    if EXCLUDED_PREFIXES.iter().any(|p| path.starts_with(p)) || path.contains('\\') {
        return Some("namespace");
    }
    if EXCLUDED_SUFFIXES.iter().any(|s| path.ends_with(s)) {
        return Some("housekeeping");
    }
    if let Some((_, last)) = path.rsplit_once('/')
        && LANGUAGE_CODES.contains(&last)
    {
        return Some("translation");
    }
    if page
        .categories
        .iter()
        .any(|c| EXCLUDED_CATEGORIES.contains(&c.as_str()))
    {
        return Some("template fragment");
    }
    if page.sections.is_empty() {
        return Some("no text");
    }
    None
}

/// Keeps every page.
pub fn all(_: &[u8]) -> bool {
    true
}

/// Keeps only small pages that contain a meta refresh (soft redirect stubs).
pub fn soft_redirect_stub(bytes: &[u8]) -> bool {
    bytes.len() < 4096 && bytes.windows(7).any(|w| w.eq_ignore_ascii_case(b"refresh"))
}

/// A parsed HTML entry.
pub struct Parsed {
    pub entry: Entry,
    /// Size of the raw HTML (for `--survey`).
    #[cfg_attr(not(feature = "cli"), allow(dead_code))]
    pub html_len: usize,
    pub page: Page,
}

/// Entries of one cluster: (cluster number, [(blob number, entry)] in blob order).
type ClusterItems<'a> = (u32, Vec<(u32, &'a Entry)>);

/// `entries` grouped by cluster, in cluster order.
fn by_cluster(entries: &[Entry]) -> Vec<ClusterItems<'_>> {
    let mut map: BTreeMap<u32, Vec<(u32, &Entry)>> = BTreeMap::new();
    for e in entries {
        if let EntryKind::Content { cluster, blob, .. } = e.kind {
            map.entry(cluster).or_default().push((blob, e));
        }
    }
    map.into_iter()
        .map(|(c, mut v)| {
            v.sort_by_key(|(b, _)| *b);
            (c, v)
        })
        .collect()
}

/// Number of clusters holding `entries`: the unit of [`for_each_page`]'s progress.
pub fn cluster_count(entries: &[Entry]) -> usize {
    by_cluster(entries).len()
}

/// How often [`for_each_page`] reports progress while it waits for parsing.
const POLL: Duration = Duration::from_millis(100);

/// Parses `entries` grouped by cluster, `chunk` clusters at a time in parallel, and calls
/// `sink` for every page in (cluster, blob) order. Pages whose raw bytes fail `keep` are
/// skipped without parsing.
///
/// `progress` gets the number of clusters parsed so far (up to [`cluster_count`]) every
/// 100 ms and after each batch. Clusters are a better measure of work than pages: libzim
/// fills each to about the same size, while pages range from a few hundred bytes to most of a
/// megabyte.
///
/// Parsing runs on the rayon pool one batch ahead of `sink`, which runs on the calling thread,
/// so writing the results overlaps parsing the next batch. Once `cancel` is set, parsing stops
/// within a page and this returns `Cancelled`; an error from `sink` or `progress` stops it
/// too.
pub fn for_each_page(
    zim: &Zim,
    entries: &[Entry],
    chunk: usize,
    keep: impl Fn(&[u8]) -> bool + Sync,
    cancel: &AtomicBool,
    mut sink: impl FnMut(Parsed) -> Result<()>,
    mut progress: impl FnMut(usize) -> Result<()>,
) -> Result<()> {
    let clusters = by_cluster(entries);
    let parsed = AtomicUsize::new(0);
    std::thread::scope(|s| {
        let (tx, rx) = mpsc::sync_channel::<Result<Vec<Parsed>>>(1);
        let (clusters, keep, parsed) = (&clusters, &keep, &parsed);
        s.spawn(move || {
            for group in clusters.chunks(chunk.max(1)) {
                let batch = parse_batch(zim, group, keep, cancel, parsed);
                let failed = batch.is_err();
                // A send fails once the receiver is gone (the sink failed): stop parsing.
                if tx.send(batch).is_err() || failed {
                    break;
                }
            }
        });
        // Returning early drops `rx`, which ends the parsing thread after its current batch.
        loop {
            match rx.recv_timeout(POLL) {
                Ok(batch) => {
                    for p in batch? {
                        sink(p)?;
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
            progress(parsed.load(Ordering::Relaxed))?;
        }
        if cancel.load(Ordering::Relaxed) {
            return Err(BuildError::Cancelled);
        }
        Ok(())
    })
}

/// Parses the kept pages of a group of clusters in parallel, in (cluster, blob) order. Adds
/// one to `parsed` as each cluster is done.
fn parse_batch(
    zim: &Zim,
    group: &[ClusterItems],
    keep: &(impl Fn(&[u8]) -> bool + Sync),
    cancel: &AtomicBool,
    parsed: &AtomicUsize,
) -> Result<Vec<Parsed>> {
    let cancelled = || cancel.load(Ordering::Relaxed);
    let per_cluster: Vec<Result<Vec<Parsed>>> = group
        .par_iter()
        .map(|(cluster, items)| {
            if cancelled() {
                return Err(BuildError::Cancelled);
            }
            let data = zim.cluster(*cluster)?;
            let pages = items
                .par_iter()
                .filter_map(|(blob, entry)| {
                    if cancelled() {
                        return Some(Err(BuildError::Cancelled));
                    }
                    let Some(bytes) = data.blob(*blob) else {
                        return Some(Err(BuildError::Zim(wiki::ZimError::Format(format!(
                            "blob {blob} missing from cluster {cluster}"
                        )))));
                    };
                    if !keep(bytes) {
                        return None;
                    }
                    let html = String::from_utf8_lossy(bytes);
                    Some(Ok(Parsed {
                        entry: (*entry).clone(),
                        html_len: bytes.len(),
                        page: parse_page(&html),
                    }))
                })
                .collect();
            parsed.fetch_add(1, Ordering::Relaxed);
            pages
        })
        .collect();
    let mut out = Vec::new();
    for pages in per_cluster {
        out.extend(pages?);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiki::Section;

    fn page(categories: &[&str]) -> Page {
        Page {
            sections: vec![Section {
                ord: 0,
                heading: String::new(),
                text: "Some text.".into(),
            }],
            categories: categories.iter().map(|c| c.to_string()).collect(),
            ..Page::default()
        }
    }

    #[test]
    fn selects_articles() {
        let article = page(&["Weapon items"]);
        assert_eq!(exclusion("Terra_Blade", &article), None);
        assert_eq!(exclusion("Guide:Walkthrough", &article), None);
        assert_eq!(exclusion("Recipes/Work_Bench", &article), None);
        assert_eq!(
            exclusion("Guide:Armor_progression/early_hardmode", &article),
            None
        );
        // A yoyo, the only "Format:" page.
        assert_eq!(exclusion("Format:C", &article), None);
        for path in [
            "Tools/static/gen",
            "Recipes/Work_Bench/tabber",
            "Terraria_Wiki/editcopy",
            "Glowsticks/Sandbox",
        ] {
            assert_eq!(exclusion(path, &article), Some("housekeeping"), "{path}");
        }

        assert_eq!(exclusion("Legacy:Terra_Blade", &article), Some("namespace"));
        assert_eq!(
            exclusion("Category:Weapon_items", &article),
            Some("namespace")
        );
        assert_eq!(
            exclusion(
                "_categories_partials_Category:3DS_content_pages_1",
                &article
            ),
            Some("namespace")
        );
        assert_eq!(exclusion("Zenith/vi", &article), Some("translation"));
        assert_eq!(
            exclusion("Recipes/Altar/yue", &article),
            Some("translation")
        );
        assert_eq!(
            exclusion("AI/row", &page(&["Formatting subpages"])),
            Some("template fragment")
        );
        assert_eq!(exclusion("Empty", &Page::default()), Some("no text"));
        let stub = Page {
            soft_redirect: Some("Torches".into()),
            ..Page::default()
        };
        assert_eq!(exclusion("Torch", &stub), Some("soft redirect"));
    }

    #[test]
    fn spots_soft_redirect_stubs() {
        assert!(soft_redirect_stub(
            br#"<html><head><meta http-equiv="refresh" content="0;URL='./Torches'" /></head></html>"#
        ));
        assert!(!soft_redirect_stub(b"<html><body>An article</body></html>"));
    }
}
