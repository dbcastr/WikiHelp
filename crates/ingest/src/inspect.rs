//! Debugging commands of the CLI: `--stats`, `--list`, `--dump`, `--show` and `--survey`.
//! They print to stdout; the build functions never do.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Write;
use std::sync::atomic::AtomicBool;
use std::time::Instant;

use anyhow::{Context, Result};
use wiki::{EntryKind, Zim, display_title, parse_page, recipe_line, vocabulary_kind};

use crate::corpus::{self, CONTENT_NS, Index, for_each_page};

/// Header, text metadata and entry counts by namespace and type (PLAN step 2 check).
pub fn stats(zim: &Zim) -> Result<()> {
    let h = zim.header();
    println!(
        "ZIM v{}.{}: {} entries, {} clusters, main page entry {:?}",
        h.major_version, h.minor_version, h.entry_count, h.cluster_count, h.main_page
    );
    let mut by_kind: BTreeMap<String, usize> = BTreeMap::new();
    let (mut html, mut redirects) = (0, 0);
    for e in zim.entries() {
        let e = e?;
        // Text metadata (Name, Title, Source, Date, ...), shortened.
        if e.namespace == 'M' && zim.mime_of(&e) == Some("text/plain") {
            let v = String::from_utf8_lossy(&zim.content(&e)?).into_owned();
            let short: String = v.chars().take(100).collect();
            println!("  M/{}: {short}", e.path);
        }
        let k = match e.kind {
            EntryKind::Redirect { .. } => {
                redirects += 1;
                format!("{} redirect", e.namespace)
            }
            EntryKind::Other => format!("{} other", e.namespace),
            EntryKind::Content { .. } => {
                let mime = zim.mime_of(&e).unwrap_or("?");
                if mime == "text/html" {
                    html += 1;
                }
                format!("{} {mime}", e.namespace)
            }
        };
        *by_kind.entry(k).or_default() += 1;
    }
    for (k, n) in &by_kind {
        println!("{n:>8}  {k}");
    }
    println!(
        "total: {} entries, {html} HTML pages, {redirects} redirects",
        h.entry_count
    );
    Ok(())
}

/// Every HTML page and redirect of the content namespace: `html|redirect <TAB> path <TAB> title`.
pub fn list(zim: &Zim) -> Result<()> {
    let index = Index::read(zim, |_| Ok(()))?;
    let mut out = std::io::BufWriter::new(std::io::stdout().lock());
    for e in &index.html {
        writeln!(out, "html\t{}\t{}", e.path, display_title(e))?;
    }
    for e in &index.redirects {
        let target = zim.resolve(e.clone()).map(|t| t.path).unwrap_or_default();
        writeln!(out, "redirect\t{}\t{}\t{target}", e.path, display_title(e))?;
    }
    Ok(())
}

/// Raw HTML of a page (after redirects).
pub fn dump(zim: &Zim, path: &str) -> Result<()> {
    let e = zim
        .find(CONTENT_NS, path)?
        .with_context(|| format!("no entry C/{path}"))?;
    let r = zim.resolve(e.clone())?;
    if r.index != e.index {
        eprintln!("{path} redirects to {}", r.path);
    }
    std::io::stdout().write_all(&zim.content(&r)?)?;
    Ok(())
}

/// Cleaned sections and recipes of a page (PLAN step 3 and 4 checks).
pub fn show(zim: &Zim, path: &str) -> Result<()> {
    let e = zim
        .find(CONTENT_NS, path)?
        .with_context(|| format!("no entry C/{path}"))?;
    let r = zim.resolve(e)?;
    let html = String::from_utf8_lossy(&zim.content(&r)?).into_owned();
    let page = parse_page(&html);
    println!(
        "# {} (path {}, {} bytes of HTML)",
        display_title(&r),
        r.path,
        html.len()
    );
    if let Some(t) = &page.soft_redirect {
        println!("soft redirect to {t}");
        return Ok(());
    }
    println!("categories: {}", page.categories.join(" | "));
    println!("vocabulary kind: {:?}", vocabulary_kind(&page.categories));
    let text_len: usize = page.sections.iter().map(|s| s.text.len()).sum();
    println!("{} sections, {text_len} bytes of text", page.sections.len());
    for s in &page.sections {
        println!("\n## [{}] {}\n{}", s.ord, s.heading, s.text);
    }
    println!("\n# Recipes ({})", page.recipes.len());
    for r in &page.recipes {
        println!("{}", recipe_line(r));
    }
    for s in &page.skipped_recipes {
        println!("skipped: {s}");
    }
    Ok(())
}

/// Parses every page and reports what the cleaner and recipe parser saw, after the page
/// selection the full build uses.
pub fn survey(zim: &Zim) -> Result<()> {
    let t0 = Instant::now();
    let index = Index::read(zim, |_| Ok(()))?;
    let mut excluded: BTreeMap<&str, usize> = BTreeMap::new();
    let mut categories: HashMap<String, usize> = HashMap::new();
    let mut kinds: BTreeMap<&str, usize> = BTreeMap::new();
    let mut stations: HashMap<String, usize> = HashMap::new();
    let mut skipped: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut unique: HashSet<String> = HashSet::new();
    // Recipe without its station -> stations seen, to spot the same recipe under two spellings.
    let mut by_station: HashMap<String, BTreeMap<String, String>> = HashMap::new();
    let (mut pages, mut recipes, mut sections) = (0usize, 0usize, 0usize);
    let (mut html_bytes, mut text_bytes) = (0usize, 0usize);
    let mut biggest: Vec<(usize, String)> = Vec::new();

    let never = AtomicBool::new(false);
    for_each_page(
        zim,
        &index.html,
        32,
        corpus::all,
        &never,
        |p| {
            html_bytes += p.html_len;
            let title = display_title(&p.entry);
            if let Some(why) = corpus::exclusion(&p.entry.path, &p.page) {
                *excluded.entry(why).or_default() += 1;
                return Ok(());
            }
            pages += 1;
            for c in &p.page.categories {
                *categories.entry(c.clone()).or_default() += 1;
            }
            *kinds
                .entry(vocabulary_kind(&p.page.categories).unwrap_or("-"))
                .or_default() += 1;
            sections += p.page.sections.len();
            for s in &p.page.sections {
                text_bytes += s.text.len();
                biggest.push((s.text.len(), format!("{title} > {}", s.heading)));
            }
            for r in &p.page.recipes {
                recipes += 1;
                *stations.entry(r.station.clone()).or_default() += 1;
                unique.insert(recipe_line(r));
                let mut no_station = r.clone();
                no_station.station.clear();
                by_station
                    .entry(recipe_line(&no_station))
                    .or_default()
                    .entry(r.station.clone())
                    .or_insert_with(|| title.clone());
            }
            for s in &p.page.skipped_recipes {
                let reason = s.split(':').next().unwrap_or(s).to_string();
                let ex = skipped.entry(reason).or_default();
                ex.push(format!("{s} [on {title}]"));
            }
            Ok(())
        },
        |_| Ok(()),
    )?;

    let largest = {
        use rayon::prelude::*;
        (0..zim.header().cluster_count)
            .into_par_iter()
            .map(|n| zim.cluster(n).map(|c| (c.decoded_size(), n)))
            .collect::<Result<Vec<_>, _>>()?
            .into_iter()
            .max()
            .unwrap_or_default()
    };
    println!(
        "largest decompressed cluster: {} bytes (cluster {}); limit {} bytes",
        largest.0,
        largest.1,
        wiki::zim::MAX_CLUSTER_SIZE
    );
    println!(
        "{} HTML entries: {pages} pages kept, excluded {excluded:?} ({:.1}s)",
        index.html.len(),
        t0.elapsed().as_secs_f64()
    );
    println!(
        "HTML {:.0} MB (all entries) -> text {:.1} MB in {sections} sections",
        html_bytes as f64 / 1e6,
        text_bytes as f64 / 1e6
    );
    biggest.sort_by_key(|a| std::cmp::Reverse(a.0));
    println!("largest sections: {:?}", &biggest[..biggest.len().min(8)]);
    println!("vocabulary kinds of kept pages: {kinds:?}");
    println!("recipes: {recipes} rows, {} unique", unique.len());
    for (reason, ex) in &skipped {
        println!(
            "  skipped {}: {reason}; e.g. {:?}",
            ex.len(),
            &ex[..ex.len().min(6)]
        );
    }
    let mut st: Vec<_> = stations.into_iter().collect();
    st.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    println!("{} distinct stations:", st.len());
    for (s, n) in &st {
        println!("{n:>7}  {s}");
    }
    let mut variants: HashMap<Vec<String>, usize> = HashMap::new();
    let mut examples: HashMap<Vec<String>, String> = HashMap::new();
    for (line, set) in by_station.iter().filter(|(_, s)| s.len() > 1) {
        let v: Vec<String> = set.keys().cloned().collect();
        examples
            .entry(v.clone())
            .or_insert_with(|| format!("{line} {set:?}"));
        *variants.entry(v).or_default() += 1;
    }
    let mut variants: Vec<_> = variants.into_iter().collect();
    variants.sort_by_key(|a| std::cmp::Reverse(a.1));
    println!("same recipe under several stations (top 25):");
    for (v, n) in variants.iter().take(25) {
        println!(
            "{n:>7}  {v:?}
           e.g. {}",
            examples[v]
        );
    }
    let results: HashSet<&str> = by_station
        .keys()
        .filter_map(|l| l.split(": ").next())
        .map(|r| r.split(" (").next().unwrap_or(r))
        .collect();
    let mut only_skipped: Vec<&str> = skipped
        .get("not on Desktop")
        .into_iter()
        .flatten()
        .filter_map(|s| s.strip_prefix("not on Desktop: "))
        .map(|s| s.split(" [on ").next().unwrap_or(s))
        .filter(|n| !results.contains(n))
        .collect();
    only_skipped.sort();
    only_skipped.dedup();
    println!("results whose only recipes are not on Desktop: {only_skipped:?}");
    let mut cats: Vec<_> = categories.into_iter().collect();
    cats.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    println!("{} categories; those that look like kinds:", cats.len());
    for (c, n) in &cats {
        let l = c.to_lowercase();
        if l.contains("boss")
            || l.contains("event")
            || l.contains("biome")
            || l.contains("environment")
            || l.contains("invasion")
            || l == "guides"
        {
            println!("{n:>7}  {c}");
        }
    }
    Ok(())
}
