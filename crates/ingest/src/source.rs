//! Opens the wiki ZIM and checks that it is the English Terraria wiki from terraria.wiki.gg
//! (any snapshot date), with messages the app can show as they are.

use std::io::Read;
use std::path::Path;

use wiki::{Zim, ZimError};

use crate::error::{BuildError, Result, io_context};

/// What [`crate::check_zim`] found in a wiki file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ZimInfo {
    /// `M/Title`, e.g. "Terraria Wiki".
    pub title: String,
    /// Snapshot date from `M/Date`, e.g. "2026-10-23"; empty if the file has none.
    pub date: String,
}

/// The wiki the parser is written for.
const SITE: &str = "terraria.wiki.gg";
/// ZIM files start with a fixed 80-byte header; anything shorter is not one.
const HEADER_LEN: u64 = 80;
/// First four bytes of every ZIM file (little-endian).
const ZIM_MAGIC: u32 = 0x044D_495A;
/// Size of the MD5 checksum that ends every ZIM file.
const CHECKSUM_LEN: u64 = 16;

pub(crate) const NOT_A_ZIM: &str = "This file isn't a ZIM file.";
pub(crate) const INCOMPLETE: &str =
    "The wiki file is incomplete; the download may not have finished.";

/// Opens `path` and checks it is the English Terraria wiki.
pub(crate) fn open_wiki(path: &Path) -> Result<(Zim, ZimInfo)> {
    let meta = std::fs::metadata(path).map_err(|e| io_context(e, path.display()))?;
    if meta.is_dir() {
        return Err(BuildError::Io(std::io::Error::new(
            std::io::ErrorKind::IsADirectory,
            format!("{}: this is a folder, not a file", path.display()),
        )));
    }
    if meta.len() < HEADER_LEN {
        return Err(BuildError::Other(NOT_A_ZIM.into()));
    }
    let mut header = [0u8; HEADER_LEN as usize];
    std::fs::File::open(path)
        .and_then(|mut f| f.read_exact(&mut header))
        .map_err(|e| io_context(e, path.display()))?;
    check_header(&header, meta.len()).map_err(|m| BuildError::Other(m.into()))?;
    let zim = match Zim::open(path) {
        Ok(z) => z,
        Err(ZimError::Io(e)) => return Err(io_context(e, path.display())),
        Err(_) => return Err(BuildError::Other(NOT_A_ZIM.into())),
    };
    let info = identify(&zim, path)?;
    Ok((zim, info))
}

/// Tells a ZIM cut short apart from a file that isn't a ZIM at all, from the 80-byte header
/// alone. libzim writes the URL and cluster pointer tables near the end of the file (in the
/// 2026-10 wiki they start at 99.97 % of it) and the checksum last, so a download cut almost
/// anywhere has a valid magic number but tables or checksum past its end. Checked before
/// [`Zim::open`], which would only see tables outside the file.
fn check_header(h: &[u8; HEADER_LEN as usize], file_len: u64) -> Result<(), &'static str> {
    let u32_at = |at: usize| u64::from(u32::from_le_bytes(h[at..at + 4].try_into().unwrap()));
    let u64_at = |at: usize| u64::from_le_bytes(h[at..at + 8].try_into().unwrap());
    if u32_at(0) != u64::from(ZIM_MAGIC) {
        return Err(NOT_A_ZIM);
    }
    let table_end = |pos: u64, count: u64| count.checked_mul(8).and_then(|n| pos.checked_add(n));
    let ends = [
        table_end(u64_at(32), u32_at(24)), // URL pointers: one per entry
        table_end(u64_at(48), u32_at(28)), // cluster pointers: one per cluster
        u64_at(72).checked_add(CHECKSUM_LEN),
    ];
    match ends.iter().try_fold(0, |max: u64, e| e.map(|e| max.max(e))) {
        None => Err(NOT_A_ZIM), // offsets that overflow: not a real header
        Some(end) if end > file_len => Err(INCOMPLETE),
        Some(_) => Ok(()),
    }
}

/// Checks the ZIM metadata against the English terraria.wiki.gg wiki.
///
/// The 2026-10 file has `Name` "terraria.wiki.gg_en_all", `Source` "terraria.wiki.gg",
/// `Language` "eng", `Title` "Terraria Wiki", `Flavour` "full" and `_details:yes` in `Tags`.
fn identify(zim: &Zim, path: &Path) -> Result<ZimInfo> {
    let get = |key: &str| -> Result<String> {
        Ok(zim.metadata(key)?.unwrap_or_default().trim().to_string())
    };
    let (name, source, language, title) = (
        get("Name")?,
        get("Source")?,
        get("Language")?,
        get("Title")?,
    );
    let host = source
        .trim_start_matches("https://")
        .trim_start_matches("http://")
        .trim_end_matches('/')
        .to_ascii_lowercase();
    let name_lc = name.to_ascii_lowercase();

    let this_site = host == SITE || name_lc.starts_with(&format!("{SITE}_"));
    if !this_site {
        let what = [&title, &name]
            .into_iter()
            .find(|s| !s.is_empty())
            .cloned()
            .unwrap_or_else(|| {
                path.file_name()
                    .map(|f| f.to_string_lossy().into_owned())
                    .unwrap_or_default()
            });
        let other_terraria = host.contains("terraria") || name_lc.contains("terraria");
        return Err(BuildError::Other(if other_terraria {
            let from = if host.is_empty() { &what } else { &host };
            format!(
                "This is a different Terraria wiki (\"{from}\"); WikiHelp needs the one from {SITE}."
            )
        } else {
            format!("This file isn't the Terraria wiki (it's \"{what}\").")
        }));
    }

    // Language: "eng" (ISO 639-3, possibly a comma list) or the "_en_" in the name.
    let english = if language.is_empty() {
        name_lc.split('_').nth(1) == Some("en")
    } else {
        language
            .split(',')
            .any(|l| matches!(l.trim().to_ascii_lowercase().as_str(), "eng" | "en"))
    };
    if !english {
        let lang = if language.is_empty() {
            &name
        } else {
            &language
        };
        return Err(BuildError::Other(format!(
            "This is the Terraria wiki in another language (\"{lang}\"); WikiHelp needs the English one."
        )));
    }

    // The "mini" flavour keeps only the lead of each page: no sections, no recipes.
    let tags = get("Tags")?;
    if get("Flavour")?.eq_ignore_ascii_case("mini") || tags.split(';').any(|t| t == "_details:no") {
        return Err(BuildError::Other(
            "This version of the Terraria wiki keeps only the start of each page; \
             WikiHelp needs a full version."
                .into(),
        ));
    }

    Ok(ZimInfo {
        title,
        date: get("Date")?,
    })
}
