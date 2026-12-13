//! The library API the app calls, against small ZIM files built here: progress to 100 %,
//! cancel in every phase, and the errors for files that are not the Terraria wiki.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use ingest::{Phase, Progress, build_database, check_zim};
use rusqlite::Connection;
use wikihelp_core::Error;

// ---- A minimal ZIM writer (v6.3, uncompressed clusters, 4-byte blob offsets) ----

enum Data {
    Html(String),
    Text(&'static str),
    /// Path of the target entry (same namespace).
    Redirect(&'static str),
}

struct Item {
    ns: u8,
    path: &'static str,
    title: &'static str,
    data: Data,
}

fn cluster(blobs: &[&[u8]]) -> Vec<u8> {
    let mut offsets = vec![((blobs.len() + 1) * 4) as u32];
    for b in blobs {
        offsets.push(offsets.last().unwrap() + b.len() as u32);
    }
    let mut out = vec![1u8]; // no compression, 4-byte offsets
    for o in offsets {
        out.extend_from_slice(&o.to_le_bytes());
    }
    for b in blobs {
        out.extend_from_slice(b);
    }
    out
}

/// Where the URL and cluster pointer tables go.
#[derive(Clone, Copy)]
enum Layout {
    /// After the clusters, near the end of the file, as libzim writes them (in the 2026-10
    /// wiki they start at 99.97 % of the file).
    Libzim,
    /// Before the clusters, near the start of the file.
    TablesFirst,
}

/// A ZIM file with `items` (any order), laid out like libzim's.
fn zim_bytes(items: Vec<Item>) -> Vec<u8> {
    zim_bytes_laid_out(items, Layout::Libzim)
}

/// A ZIM file with `items` (any order): text in cluster 0, HTML in cluster 1. Header, MIME
/// list and directory entries come first and the checksum last; `layout` places the pointer
/// tables.
fn zim_bytes_laid_out(mut items: Vec<Item>, layout: Layout) -> Vec<u8> {
    const MIMES: [&str; 2] = ["text/html", "text/plain"];
    items.sort_by(|a, b| (a.ns, a.path.as_bytes()).cmp(&(b.ns, b.path.as_bytes())));
    let index_of = |ns: u8, path: &str| {
        items
            .iter()
            .position(|i| i.ns == ns && i.path == path)
            .unwrap_or_else(|| panic!("no entry {path}")) as u32
    };

    let (mut text, mut html): (Vec<&[u8]>, Vec<&[u8]>) = (Vec::new(), Vec::new());
    let mut dirents = Vec::new();
    for it in &items {
        // MIME, parameter length, namespace, revision; then target or cluster + blob.
        let mut d = Vec::new();
        let (mime, target) = match &it.data {
            Data::Redirect(to) => (0xFFFF, index_of(it.ns, to)),
            Data::Html(_) => (0, 1),
            Data::Text(_) => (1, 0),
        };
        d.extend_from_slice(&u16::to_le_bytes(mime));
        d.extend_from_slice(&[0, it.ns, 0, 0, 0, 0]);
        d.extend_from_slice(&target.to_le_bytes());
        let blobs = match &it.data {
            Data::Redirect(_) => None,
            Data::Html(s) => Some((&mut html, s.as_bytes())),
            Data::Text(s) => Some((&mut text, s.as_bytes())),
        };
        if let Some((blobs, bytes)) = blobs {
            d.extend_from_slice(&(blobs.len() as u32).to_le_bytes());
            blobs.push(bytes);
        }
        d.extend_from_slice(it.path.as_bytes());
        d.push(0);
        d.extend_from_slice(it.title.as_bytes());
        d.push(0);
        dirents.push(d);
    }
    let clusters = [cluster(&text), cluster(&html)];

    let mut mime_list = Vec::new();
    for m in MIMES {
        mime_list.extend_from_slice(m.as_bytes());
        mime_list.push(0);
    }
    mime_list.push(0);
    let dirents_start = 80 + mime_list.len() as u64;
    let mut dirent_pos = Vec::new();
    let mut pos = dirents_start;
    for d in &dirents {
        dirent_pos.push(pos);
        pos += d.len() as u64;
    }
    let dirents_end = pos;
    let tables_len = 8 * (dirents.len() + clusters.len()) as u64;
    let clusters_len: u64 = clusters.iter().map(|c| c.len() as u64).sum();
    let (url_ptr_pos, clusters_start) = match layout {
        Layout::TablesFirst => (dirents_end, dirents_end + tables_len),
        Layout::Libzim => (dirents_end + clusters_len, dirents_end),
    };
    let cluster_ptr_pos = url_ptr_pos + 8 * dirents.len() as u64;
    let mut cluster_pos = Vec::new();
    let mut pos = clusters_start;
    for c in &clusters {
        cluster_pos.push(pos);
        pos += c.len() as u64;
    }
    let checksum_pos = dirents_end + tables_len + clusters_len;

    let mut f = Vec::new();
    f.extend_from_slice(&0x044D_495Au32.to_le_bytes());
    f.extend_from_slice(&6u16.to_le_bytes());
    f.extend_from_slice(&3u16.to_le_bytes());
    f.extend_from_slice(&[7u8; 16]); // uuid
    f.extend_from_slice(&(dirents.len() as u32).to_le_bytes());
    f.extend_from_slice(&(clusters.len() as u32).to_le_bytes());
    f.extend_from_slice(&url_ptr_pos.to_le_bytes());
    f.extend_from_slice(&u64::MAX.to_le_bytes()); // no title pointer list
    f.extend_from_slice(&cluster_ptr_pos.to_le_bytes());
    f.extend_from_slice(&80u64.to_le_bytes()); // MIME list
    f.extend_from_slice(&u32::MAX.to_le_bytes()); // no main page
    f.extend_from_slice(&u32::MAX.to_le_bytes()); // no layout page
    f.extend_from_slice(&checksum_pos.to_le_bytes());
    f.extend(mime_list);
    for d in dirents {
        f.extend(d);
    }
    let mut tables = Vec::new();
    for p in dirent_pos.iter().chain(&cluster_pos) {
        tables.extend_from_slice(&p.to_le_bytes());
    }
    let clusters = clusters.concat();
    match layout {
        Layout::TablesFirst => f.extend(tables.iter().chain(&clusters)),
        Layout::Libzim => f.extend(clusters.iter().chain(&tables)),
    }
    assert_eq!(f.len() as u64, checksum_pos);
    f.extend_from_slice(&[0u8; 16]); // checksum (not verified)
    f
}

fn meta(pairs: &[(&'static str, &'static str)]) -> Vec<Item> {
    pairs
        .iter()
        .map(|&(path, value)| Item {
            ns: b'M',
            path,
            title: "",
            data: Data::Text(value),
        })
        .collect()
}

/// Metadata of the real file, with another snapshot date and flavour.
const TERRARIA_META: &[(&str, &str)] = &[
    ("Name", "terraria.wiki.gg_en_all"),
    ("Source", "terraria.wiki.gg"),
    ("Language", "eng"),
    ("Title", "Terraria Wiki"),
    ("Date", "2027-03-01"),
    ("Flavour", "nopic"),
    ("Tags", "gaming;wiki;_details:yes;_ftindex:yes"),
];

fn article(lead: &str, heading: &str, body: &str, category: &str) -> String {
    format!(
        r#"<html><body><div id="mw-content-text"><p>{lead}</p>
        <h2><span class="mw-headline">{heading}</span></h2>{body}</div>
        <div id="mw-normal-catlinks"><ul><li><a>{category}</a></li></ul></div></body></html>"#
    )
}

fn ingredient(name: &str) -> String {
    format!("<li><span class=\"i\"><span><span><a>{name}</a></span></span></span></li>")
}

/// A tiny Terraria wiki laid out like libzim's.
fn terraria_zim() -> Vec<u8> {
    zim_bytes(terraria_items())
}

/// The entries of a tiny Terraria wiki: two weapons (one recipe), a torch page with a soft
/// redirect to it, and a ZIM redirect.
fn terraria_items() -> Vec<Item> {
    let recipe = format!(
        r#"<table class="terraria recipes"><tbody>
        <tr><th class="result">Result</th><th class="ingredients">Ingredients</th><th class="station">Crafting station</th></tr>
        <tr><td class="result">Terra Blade</td><td class="ingredients"><ul>{}{}</ul></td>
        <td class="station">Mythril Anvil<br><i><b>or</b></i><br>Orichalcum Anvil</td></tr>
        </tbody></table>"#,
        ingredient("True Night's Edge"),
        ingredient("Broken Hero Sword")
    );
    let mut items = meta(TERRARIA_META);
    items.extend([
        Item {
            ns: b'C',
            path: "Terra_Blade",
            title: "Terra Blade",
            data: Data::Html(article(
                "The Terra Blade is a Hardmode sword.",
                "Crafting",
                &recipe,
                "Weapon items",
            )),
        },
        Item {
            ns: b'C',
            path: "Broken_Hero_Sword",
            title: "Broken Hero Sword",
            data: Data::Html(article(
                "A crafting material dropped by the Mothron.",
                "Notes",
                "<p>Used for the Terra Blade.</p>",
                "Crafting material items",
            )),
        },
        Item {
            ns: b'C',
            path: "Torches",
            title: "Torches",
            data: Data::Html(article(
                "Torches give light.",
                "Types",
                "<p>Blue Torch, Red Torch.</p>",
                "Light source items",
            )),
        },
        Item {
            ns: b'C',
            path: "Blue_Torch",
            title: "Blue Torch",
            data: Data::Html(
                r#"<html><head><meta http-equiv="refresh" content="0;URL='./Torches'" /></head></html>"#
                    .into(),
            ),
        },
        Item {
            ns: b'C',
            path: "Terrablade",
            title: "Terrablade",
            data: Data::Redirect("Terra_Blade"),
        },
    ]);
    items
}

// ---- Helpers ----

/// A fresh, empty scratch folder for one test.
fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("wikihelp-ingest-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn write(path: &Path, bytes: &[u8]) -> PathBuf {
    std::fs::write(path, bytes).unwrap();
    path.to_path_buf()
}

fn tmp_of(out: &Path) -> PathBuf {
    let mut name = out.file_name().unwrap().to_os_string();
    name.push(".tmp");
    out.with_file_name(name)
}

fn other_message(r: wikihelp_core::Result<impl std::fmt::Debug>) -> String {
    match r {
        Err(Error::Other(m)) => m,
        other => panic!("expected Error::Other, got {other:?}"),
    }
}

const OLD_DB: &[u8] = b"an older database the build must not touch";

// ---- Tests ----

#[test]
fn builds_and_reports_progress_to_100_percent() {
    let dir = scratch("progress");
    let zim = write(&dir.join("terraria.zim"), &terraria_zim());
    // The folder for the database does not exist yet: the build creates it.
    let out = dir.join("data").join("wiki.db");

    let reports = Mutex::new(Vec::<Progress>::new());
    let cancel = AtomicBool::new(false);
    let summary =
        build_database(&zim, &out, &|p| reports.lock().unwrap().push(p), &cancel).unwrap();

    let reports = reports.into_inner().unwrap();
    // Every phase in order, each starting at 0.
    let mut phases: Vec<Phase> = reports.iter().map(|p| p.phase).collect();
    phases.dedup();
    assert_eq!(phases, Phase::ALL);
    for phase in Phase::ALL {
        let first = reports.iter().find(|p| p.phase == phase).unwrap();
        assert_eq!(first.done, 0, "{first:?}");
    }
    // One bar that never goes back and ends at exactly 100 %.
    for w in reports.windows(2) {
        assert!(w[1].fraction() >= w[0].fraction(), "{w:?}");
    }
    assert!(reports.iter().all(|p| p.done <= p.total));
    let last = reports.last().unwrap();
    assert_eq!(
        (last.phase, last.done, last.total),
        (Phase::Finishing, 3, 3)
    );
    assert_eq!(last.fraction(), 1.0);
    assert_eq!(last.percent(), 100);
    assert_eq!(
        reports.iter().filter(|p| p.percent() == 100).count(),
        1,
        "100 % only once, at the end"
    );

    assert_eq!(
        (
            summary.pages,
            summary.sections,
            summary.aliases,
            summary.recipes,
            summary.recipe_ingredients
        ),
        (3, 6, 2, 1, 2)
    );
    assert!(summary.vocabulary >= 4, "{summary:?}");
    assert!(summary.elapsed > std::time::Duration::ZERO);
    assert!(!summary.notes.is_empty());
    assert!(!tmp_of(&out).exists());

    let conn = Connection::open(&out).unwrap();
    let date: String = conn
        .query_row(
            "SELECT value FROM meta WHERE key = 'source_date'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(date, "2027-03-01");
    let target: String = conn
        .query_row(
            "SELECT p.title FROM aliases a JOIN pages p ON p.id = a.page_id
             WHERE a.alias_norm = 'blue torch'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(target, "Torches");
    drop(conn);
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn rebuilding_replaces_the_old_database() {
    let dir = scratch("replace");
    let zim = write(&dir.join("terraria.zim"), &terraria_zim());
    let out = write(&dir.join("wiki.db"), OLD_DB);
    // A temporary file left by a build that was killed is replaced too.
    write(&tmp_of(&out), b"stale");
    let cancel = AtomicBool::new(false);
    let summary = build_database(&zim, &out, &|_| {}, &cancel).unwrap();
    assert_eq!(summary.pages, 3);
    assert_ne!(std::fs::read(&out).unwrap(), OLD_DB);
    assert!(!tmp_of(&out).exists());
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn cancel_in_any_phase_returns_cancelled_and_keeps_the_old_database() {
    let dir = scratch("cancel");
    let zim = write(&dir.join("terraria.zim"), &terraria_zim());
    let out = write(&dir.join("wiki.db"), OLD_DB);

    // Set before the build starts.
    let cancel = AtomicBool::new(true);
    let r = build_database(&zim, &out, &|_| {}, &cancel);
    assert!(matches!(r, Err(Error::Cancelled)), "{r:?}");

    // Set from the progress callback as each phase starts (the app sets it from another
    // thread; the effect is the same).
    for phase in Phase::ALL {
        let cancel = AtomicBool::new(false);
        let reports = Mutex::new(Vec::<Progress>::new());
        let r = build_database(
            &zim,
            &out,
            &|p| {
                if p.phase == phase {
                    cancel.store(true, Ordering::Relaxed);
                }
                reports.lock().unwrap().push(p);
            },
            &cancel,
        );
        assert!(matches!(r, Err(Error::Cancelled)), "{phase:?}: {r:?}");
        let reports = reports.into_inner().unwrap();
        assert!(
            reports
                .iter()
                .all(|p| p.phase <= phase && p.percent() < 100),
            "{phase:?}: went on after cancel: {reports:?}"
        );
        assert_eq!(std::fs::read(&out).unwrap(), OLD_DB, "{phase:?}");
        assert!(!tmp_of(&out).exists(), "{phase:?}: temporary file left");
    }
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn files_that_are_not_the_terraria_wiki_get_a_clear_error() {
    let dir = scratch("not-terraria");
    let out = write(&dir.join("wiki.db"), OLD_DB);
    let cancel = AtomicBool::new(false);
    let build = |zim: &Path| build_database(zim, &out, &|_| {}, &cancel);

    // Missing file: Io, NotFound.
    let missing = dir.join("nothing-here.zim");
    match build(&missing) {
        Err(Error::Io(e)) => assert_eq!(e.kind(), std::io::ErrorKind::NotFound),
        other => panic!("{other:?}"),
    }
    assert!(matches!(check_zim(&missing), Err(Error::Io(_))));

    // Not a ZIM file at all (text, empty, a ZIM-sized file of zeros).
    for (name, bytes) in [
        ("notes.txt", b"Terraria notes\n".repeat(20)),
        ("empty.zim", Vec::new()),
        ("zeros.zim", vec![0u8; 4096]),
    ] {
        let f = write(&dir.join(name), &bytes);
        assert_eq!(
            other_message(build(&f)),
            "This file isn't a ZIM file.",
            "{name}"
        );
        assert_eq!(other_message(check_zim(&f)), "This file isn't a ZIM file.");
    }

    // A ZIM of another wiki.
    let wikipedia = write(
        &dir.join("wikipedia.zim"),
        &zim_bytes(meta(&[
            ("Name", "wikipedia_en_all"),
            ("Source", "en.wikipedia.org"),
            ("Language", "eng"),
            ("Title", "Wikipedia"),
        ])),
    );
    assert_eq!(
        other_message(build(&wikipedia)),
        "This file isn't the Terraria wiki (it's \"Wikipedia\")."
    );

    // Another Terraria wiki, another language, the "mini" flavour.
    let fandom = write(
        &dir.join("fandom.zim"),
        &zim_bytes(meta(&[
            ("Name", "terraria.fandom.com_en_all"),
            ("Source", "terraria.fandom.com"),
            ("Language", "eng"),
            ("Title", "Terraria Wiki"),
        ])),
    );
    assert!(other_message(build(&fandom)).contains("different Terraria wiki"));
    let german = write(
        &dir.join("german.zim"),
        &zim_bytes(meta(&[
            ("Name", "terraria.wiki.gg_de_all"),
            ("Source", "terraria.wiki.gg"),
            ("Language", "deu"),
            ("Title", "Terraria Wiki"),
        ])),
    );
    assert!(other_message(build(&german)).contains("another language"));
    let mini = write(
        &dir.join("mini.zim"),
        &zim_bytes(meta(&[
            ("Name", "terraria.wiki.gg_en_all"),
            ("Source", "terraria.wiki.gg"),
            ("Language", "eng"),
            ("Flavour", "mini"),
        ])),
    );
    assert!(other_message(build(&mini)).contains("only the start of each page"));

    // None of that touched the old database or left a temporary file.
    assert_eq!(std::fs::read(&out).unwrap(), OLD_DB);
    assert!(!tmp_of(&out).exists());

    // The Terraria wiki itself: accepted, whatever its snapshot date.
    let good = write(&dir.join("good.zim"), &terraria_zim());
    let info = check_zim(&good).unwrap();
    assert_eq!(
        (info.title.as_str(), info.date.as_str()),
        ("Terraria Wiki", "2027-03-01")
    );
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn a_download_cut_short_is_reported_as_incomplete() {
    const INCOMPLETE: &str = "The wiki file is incomplete; the download may not have finished.";
    let dir = scratch("incomplete");
    let out = write(&dir.join("wiki.db"), OLD_DB);
    let cancel = AtomicBool::new(false);
    let header_u64 = |f: &[u8], at: usize| u64::from_le_bytes(f[at..at + 8].try_into().unwrap());

    for layout in [Layout::Libzim, Layout::TablesFirst] {
        let full = zim_bytes_laid_out(terraria_items(), layout);
        let url_ptr_pos = header_u64(&full, 32) as usize;
        let name = match layout {
            Layout::Libzim => "libzim",
            Layout::TablesFirst => "tables-first",
        };
        // Complete: a good wiki file.
        let whole = write(&dir.join(format!("{name}.zim")), &full);
        check_zim(&whole).unwrap();

        // Cut right after the header, in the middle of the clusters (in the libzim layout,
        // before the pointer tables at the end), inside the tables, and in the checksum.
        let mid_clusters = match layout {
            Layout::Libzim => url_ptr_pos - 10,
            Layout::TablesFirst => full.len() - 100,
        };
        for len in [200, mid_clusters, url_ptr_pos + 4, full.len() - 1] {
            let cut = write(&dir.join(format!("{name}-{len}.zim")), &full[..len]);
            assert_eq!(
                other_message(check_zim(&cut)),
                INCOMPLETE,
                "{name} cut at {len}"
            );
            let built = build_database(&cut, &out, &|_| {}, &cancel);
            assert_eq!(other_message(built), INCOMPLETE, "{name} cut at {len}");
        }
    }
    // A real libzim file has its tables in the last fraction of a percent: the case above
    // stands for a download cut anywhere before them.
    assert_eq!(std::fs::read(&out).unwrap(), OLD_DB);
    assert!(!tmp_of(&out).exists());
    std::fs::remove_dir_all(&dir).ok();
}

/// The real ZIM passes the check. Found like the CLI's `--fixture` does (the only .zim in the
/// workspace root); skipped when there is none.
#[test]
fn accepts_the_real_wiki_zim_if_present() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let zims: Vec<PathBuf> = std::fs::read_dir(&root)
        .unwrap()
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|x| x.eq_ignore_ascii_case("zim")))
        .collect();
    let [zim] = &zims[..] else {
        eprintln!("skipped: no single .zim file in {}", root.display());
        return;
    };
    let info = check_zim(zim).unwrap();
    assert_eq!(info.title, "Terraria Wiki");
    assert!(!info.date.is_empty());
}
