//! ZIM reader against a small ZIM file built in memory: header, MIME list, binary search,
//! redirects (and a redirect loop), metadata, an uncompressed cluster with 4-byte offsets and
//! a zstd cluster with 8-byte offsets.

use wiki::{EntryKind, Zim, ZimError, display_title};

const MIMES: &[&str] = &["text/html", "text/plain"];
const HTML: u16 = 0;
const TEXT: u16 = 1;

enum Target {
    /// (mime, cluster, blob)
    Content(u16, u32, u32),
    /// Index of the target entry.
    Redirect(u32),
}

struct Dirent {
    ns: u8,
    path: &'static str,
    title: &'static str,
    target: Target,
}

fn cluster(compression: u8, extended: bool, blobs: &[&[u8]]) -> Vec<u8> {
    let width = if extended { 8 } else { 4 };
    let mut offsets = vec![((blobs.len() + 1) * width) as u64];
    for b in blobs {
        offsets.push(offsets.last().unwrap() + b.len() as u64);
    }
    let mut body = Vec::new();
    for o in offsets {
        if extended {
            body.extend_from_slice(&o.to_le_bytes());
        } else {
            body.extend_from_slice(&(o as u32).to_le_bytes());
        }
    }
    for b in blobs {
        body.extend_from_slice(b);
    }
    let mut out = vec![compression | if extended { 0x10 } else { 0 }];
    if compression == 5 {
        out.extend(zstd::stream::encode_all(&body[..], 3).unwrap());
    } else {
        out.extend(body);
    }
    out
}

/// Builds a ZIM v6.3 file. `dirents` must already be sorted by namespace and path.
fn build_zim(dirents: &[Dirent], clusters: &[Vec<u8>], main_page: u32) -> Vec<u8> {
    let mut mime_list = Vec::new();
    for m in MIMES {
        mime_list.extend_from_slice(m.as_bytes());
        mime_list.push(0);
    }
    mime_list.push(0);

    let mut dirent_bytes = Vec::new();
    let mut dirent_offsets = Vec::new();
    let dirents_start = 80 + mime_list.len();
    for d in dirents {
        dirent_offsets.push((dirents_start + dirent_bytes.len()) as u64);
        let b = &mut dirent_bytes;
        match d.target {
            Target::Content(mime, c, blob) => {
                b.extend_from_slice(&mime.to_le_bytes());
                b.push(0); // parameter length
                b.push(d.ns);
                b.extend_from_slice(&0u32.to_le_bytes()); // revision
                b.extend_from_slice(&c.to_le_bytes());
                b.extend_from_slice(&blob.to_le_bytes());
            }
            Target::Redirect(to) => {
                b.extend_from_slice(&0xFFFFu16.to_le_bytes());
                b.push(0);
                b.push(d.ns);
                b.extend_from_slice(&0u32.to_le_bytes());
                b.extend_from_slice(&to.to_le_bytes());
            }
        }
        b.extend_from_slice(d.path.as_bytes());
        b.push(0);
        b.extend_from_slice(d.title.as_bytes());
        b.push(0);
    }

    let url_ptr_pos = (dirents_start + dirent_bytes.len()) as u64;
    let cluster_ptr_pos = url_ptr_pos + 8 * dirents.len() as u64;
    let clusters_start = cluster_ptr_pos + 8 * clusters.len() as u64;
    let mut cluster_offsets = Vec::new();
    let mut pos = clusters_start;
    for c in clusters {
        cluster_offsets.push(pos);
        pos += c.len() as u64;
    }
    let checksum_pos = pos;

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
    f.extend_from_slice(&80u64.to_le_bytes()); // MIME list right after the header
    f.extend_from_slice(&main_page.to_le_bytes());
    f.extend_from_slice(&u32::MAX.to_le_bytes()); // layout page
    f.extend_from_slice(&checksum_pos.to_le_bytes());
    assert_eq!(f.len(), 80);
    f.extend(mime_list);
    f.extend(dirent_bytes);
    for o in dirent_offsets {
        f.extend_from_slice(&o.to_le_bytes());
    }
    for o in cluster_offsets {
        f.extend_from_slice(&o.to_le_bytes());
    }
    for c in clusters {
        f.extend_from_slice(c);
    }
    f.extend_from_slice(&[0u8; 16]); // checksum (not verified)
    f
}

fn sample() -> Zim {
    Zim::from_bytes(sample_bytes()).unwrap()
}

fn sample_bytes() -> Vec<u8> {
    let dirents = [
        Dirent {
            ns: b'C',
            path: "Loop",
            title: "",
            target: Target::Redirect(0),
        },
        Dirent {
            ns: b'C',
            path: "Main_Page",
            title: "",
            target: Target::Content(HTML, 0, 0),
        },
        // Bytewise order: '_' (0x5F) sorts before 'b'.
        Dirent {
            ns: b'C',
            path: "Terra_Blade",
            title: "Terra Blade",
            target: Target::Content(HTML, 1, 1),
        },
        Dirent {
            ns: b'C',
            path: "Terrablade",
            title: "Terrablade",
            target: Target::Redirect(2),
        },
        Dirent {
            ns: b'M',
            path: "Date",
            title: "",
            target: Target::Content(TEXT, 0, 1),
        },
        Dirent {
            ns: b'M',
            path: "Title",
            title: "",
            target: Target::Content(TEXT, 0, 2),
        },
    ];
    let clusters = [
        cluster(
            1,
            false,
            &[b"<html>main</html>", b"2026-10-23", b"Test wiki"],
        ),
        cluster(5, true, &[b"unused", b"<html>Terra Blade</html>"]),
    ];
    build_zim(&dirents, &clusters, 1)
}

fn header_u64(bytes: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap())
}

#[test]
fn reads_header_and_mime_list() {
    let zim = sample();
    let h = zim.header();
    assert_eq!((h.major_version, h.minor_version), (6, 3));
    assert_eq!(h.entry_count, 6);
    assert_eq!(h.cluster_count, 2);
    assert_eq!(h.main_page, Some(1));
    assert_eq!(zim.mime_types(), ["text/html", "text/plain"]);
    assert_eq!(zim.entries().count(), 6);
}

#[test]
fn finds_entries_by_path() {
    let zim = sample();
    let e = zim.find('C', "Terra_Blade").unwrap().unwrap();
    assert_eq!(e.index, 2);
    assert_eq!(display_title(&e), "Terra Blade");
    assert_eq!(zim.mime_of(&e), Some("text/html"));
    assert!(matches!(
        e.kind,
        EntryKind::Content {
            cluster: 1,
            blob: 1,
            ..
        }
    ));
    let main = zim.find('C', "Main_Page").unwrap().unwrap();
    assert_eq!(display_title(&main), "Main Page"); // empty title: path with spaces
    assert!(zim.find('C', "Zenith").unwrap().is_none());
    assert!(zim.find('C', "").unwrap().is_none());
    assert!(zim.find('A', "Terra_Blade").unwrap().is_none());
    assert!(zim.find('M', "Title").unwrap().is_some());
}

#[test]
fn reads_uncompressed_and_zstd_blobs() {
    let zim = sample();
    let main = zim.find('C', "Main_Page").unwrap().unwrap();
    assert_eq!(zim.content(&main).unwrap(), b"<html>main</html>");
    let tb = zim.find('C', "Terra_Blade").unwrap().unwrap();
    assert_eq!(zim.content(&tb).unwrap(), b"<html>Terra Blade</html>");
    assert_eq!(zim.metadata("Date").unwrap().as_deref(), Some("2026-10-23"));
    assert_eq!(zim.metadata("Title").unwrap().as_deref(), Some("Test wiki"));
    assert_eq!(zim.metadata("Language").unwrap(), None);
}

#[test]
fn follows_redirects() {
    let zim = sample();
    let r = zim.find('C', "Terrablade").unwrap().unwrap();
    assert!(r.is_redirect());
    assert_eq!(zim.resolve(r.clone()).unwrap().path, "Terra_Blade");
    assert_eq!(zim.content(&r).unwrap(), b"<html>Terra Blade</html>");
}

#[test]
fn reports_redirect_loops() {
    let zim = sample();
    let l = zim.find('C', "Loop").unwrap().unwrap();
    assert!(matches!(zim.resolve(l), Err(ZimError::RedirectLoop(0))));
}

#[test]
fn rejects_non_zim_data() {
    assert!(matches!(
        Zim::from_bytes(vec![0u8; 100]),
        Err(ZimError::Format(_))
    ));
    assert!(Zim::from_bytes(vec![0u8; 10]).is_err());
}

#[test]
fn corrupt_header_is_an_error_not_a_panic() {
    // 88 bytes: valid magic, one entry, URL pointer list at u64::MAX - 7 (overflows).
    let mut f = vec![0u8; 88];
    f[0..4].copy_from_slice(&0x044D_495Au32.to_le_bytes());
    f[24..28].copy_from_slice(&1u32.to_le_bytes());
    f[32..40].copy_from_slice(&(u64::MAX - 7).to_le_bytes());
    f[56..64].copy_from_slice(&80u64.to_le_bytes());
    assert!(matches!(
        Zim::from_bytes(f.clone()),
        Err(ZimError::Format(_))
    ));

    // Cluster pointer list past the end, MIME list past the end.
    f[32..40].copy_from_slice(&80u64.to_le_bytes());
    f[28..32].copy_from_slice(&u32::MAX.to_le_bytes());
    f[48..56].copy_from_slice(&u64::MAX.to_le_bytes());
    assert!(matches!(
        Zim::from_bytes(f.clone()),
        Err(ZimError::Format(_))
    ));
    f[28..32].copy_from_slice(&0u32.to_le_bytes());
    f[56..64].copy_from_slice(&u64::MAX.to_le_bytes());
    assert!(matches!(Zim::from_bytes(f), Err(ZimError::Format(_))));
}

#[test]
fn bad_dirent_and_cluster_pointers_are_errors() {
    let mut bytes = sample_bytes();
    let url_ptr_pos = header_u64(&bytes, 32) as usize;
    let cluster_ptr_pos = header_u64(&bytes, 48) as usize;
    // First dirent pointer -> u64::MAX, second -> just before the end of the file.
    let len = bytes.len() as u64;
    bytes[url_ptr_pos..url_ptr_pos + 8].copy_from_slice(&u64::MAX.to_le_bytes());
    bytes[url_ptr_pos + 8..url_ptr_pos + 16].copy_from_slice(&(len - 3).to_le_bytes());
    // First cluster pointer -> u64::MAX.
    bytes[cluster_ptr_pos..cluster_ptr_pos + 8].copy_from_slice(&u64::MAX.to_le_bytes());
    let zim = Zim::from_bytes(bytes).unwrap();
    assert!(matches!(zim.entry(0), Err(ZimError::Format(_))));
    assert!(matches!(zim.entry(1), Err(ZimError::Format(_))));
    assert!(zim.find('C', "Loop").is_err());
    assert!(zim.entries().any(|e| e.is_err()));
    assert!(matches!(zim.cluster(0), Err(ZimError::Format(_))));
    assert!(matches!(zim.blob(0, 0), Err(ZimError::Format(_))));
    // Cluster 1 is still readable.
    assert_eq!(zim.blob(1, 1).unwrap(), b"<html>Terra Blade</html>");
}
