//! A tiny Terraria wiki ZIM for tests (v6.3, uncompressed clusters), enough for
//! `ingest::build_database`: the metadata of the real file and two weapon pages, one with a
//! recipe. Trimmed from the writer in `crates/ingest/tests/build_database.rs`.

/// Namespace, path, title and content of one entry.
struct Item {
    ns: u8,
    path: &'static str,
    title: &'static str,
    html: bool,
    data: String,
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

/// A ZIM file with `items`, laid out as libzim does (pointer tables after the clusters).
fn zim_bytes(mut items: Vec<Item>) -> Vec<u8> {
    const MIMES: [&str; 2] = ["text/html", "text/plain"];
    items.sort_by(|a, b| (a.ns, a.path.as_bytes()).cmp(&(b.ns, b.path.as_bytes())));
    let (mut text, mut html): (Vec<&[u8]>, Vec<&[u8]>) = (Vec::new(), Vec::new());
    let mut dirents = Vec::new();
    for it in &items {
        // MIME, parameter length, namespace, revision, cluster, blob, path, title.
        let mut d = Vec::new();
        let (mime, cluster_no) = if it.html { (0u16, 1u32) } else { (1, 0) };
        d.extend_from_slice(&mime.to_le_bytes());
        d.extend_from_slice(&[0, it.ns, 0, 0, 0, 0]);
        d.extend_from_slice(&cluster_no.to_le_bytes());
        let blobs = if it.html { &mut html } else { &mut text };
        d.extend_from_slice(&(blobs.len() as u32).to_le_bytes());
        blobs.push(it.data.as_bytes());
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
    let mut dirent_pos = Vec::new();
    let mut pos = 80 + mime_list.len() as u64;
    for d in &dirents {
        dirent_pos.push(pos);
        pos += d.len() as u64;
    }
    let dirents_end = pos;
    let tables_len = 8 * (dirents.len() + clusters.len()) as u64;
    let clusters_len: u64 = clusters.iter().map(|c| c.len() as u64).sum();
    let url_ptr_pos = dirents_end + clusters_len;
    let cluster_ptr_pos = url_ptr_pos + 8 * dirents.len() as u64;
    let mut cluster_pos = Vec::new();
    let mut pos = dirents_end;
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
    for c in &clusters {
        f.extend_from_slice(c);
    }
    for p in dirent_pos.iter().chain(&cluster_pos) {
        f.extend_from_slice(&p.to_le_bytes());
    }
    assert_eq!(f.len() as u64, checksum_pos);
    f.extend_from_slice(&[0u8; 16]); // checksum (not verified)
    f
}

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

/// A tiny English Terraria wiki: the Terra Blade (with its recipe) and the Broken Hero Sword.
pub fn terraria() -> Vec<u8> {
    let meta = [
        ("Name", "terraria.wiki.gg_en_all"),
        ("Source", "terraria.wiki.gg"),
        ("Language", "eng"),
        ("Title", "Terraria Wiki"),
        ("Date", "2027-03-01"),
        ("Flavour", "nopic"),
        ("Tags", "gaming;wiki;_details:yes;_ftindex:yes"),
    ];
    let recipe = format!(
        r#"<table class="terraria recipes"><tbody>
        <tr><th class="result">Result</th><th class="ingredients">Ingredients</th><th class="station">Crafting station</th></tr>
        <tr><td class="result">Terra Blade</td><td class="ingredients"><ul>{}{}</ul></td>
        <td class="station">Mythril Anvil</td></tr>
        </tbody></table>"#,
        ingredient("True Night's Edge"),
        ingredient("Broken Hero Sword")
    );
    let mut items: Vec<Item> = meta
        .into_iter()
        .map(|(path, value)| Item {
            ns: b'M',
            path,
            title: "",
            html: false,
            data: value.into(),
        })
        .collect();
    items.push(Item {
        ns: b'C',
        path: "Terra_Blade",
        title: "Terra Blade",
        html: true,
        data: article(
            "The Terra Blade is a Hardmode sword.",
            "Crafting",
            &recipe,
            "Weapon items",
        ),
    });
    items.push(Item {
        ns: b'C',
        path: "Broken_Hero_Sword",
        title: "Broken Hero Sword",
        html: true,
        data: article(
            "The Broken Hero Sword is dropped by Mothron.",
            "Notes",
            "<p>Used to craft the Terra Blade.</p>",
            "Crafting material items",
        ),
    });
    zim_bytes(items)
}
