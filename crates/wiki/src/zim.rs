//! Read-only ZIM (v6) reader: header, MIME list, entry lookup by path, redirects and cluster
//! decoding (uncompressed or zstd, 4- or 8-byte blob offsets).
//!
//! The file is memory-mapped, so opening is cheap and [`Zim`] can be shared between threads.
//! Format reference: <https://wiki.openzim.org/wiki/ZIM_file_format>.

use std::collections::VecDeque;
use std::fs::File;
use std::path::Path;
use std::sync::{Arc, Mutex};

use memmap2::Mmap;

/// Errors from reading a ZIM file.
#[derive(Debug, thiserror::Error)]
pub enum ZimError {
    #[error(transparent)]
    Io(#[from] std::io::Error),
    /// The file is not a ZIM file or a structure points outside the file.
    #[error("invalid ZIM file: {0}")]
    Format(String),
    /// The cluster uses a compression this reader does not support (only none and zstd are).
    #[error("cluster {cluster}: unsupported compression {code}")]
    Compression { cluster: u32, code: u8 },
    /// A redirect chain is longer than [`MAX_REDIRECTS`] or loops.
    #[error("redirect loop at entry {0}")]
    RedirectLoop(u32),
}

pub type Result<T, E = ZimError> = std::result::Result<T, E>;

const MAGIC: u32 = 0x044D_495A;
const HEADER_LEN: usize = 80;
const MIME_REDIRECT: u16 = 0xFFFF;
const MIME_LINK_TARGET: u16 = 0xFFFE;
const MIME_DELETED: u16 = 0xFFFD;
/// Longest redirect chain [`Zim::resolve`] follows.
pub const MAX_REDIRECTS: usize = 16;
/// Largest decompressed cluster accepted. Clusters in the Terraria wiki ZIM decompress to at
/// most a few MB; the cap stops a corrupt or crafted cluster from exhausting memory.
pub const MAX_CLUSTER_SIZE: u64 = 256 * 1024 * 1024;
/// Decompressed clusters kept by [`Zim::blob`].
const CLUSTER_CACHE: usize = 8;

/// The fixed 80-byte header at the start of a ZIM file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Header {
    pub major_version: u16,
    pub minor_version: u16,
    pub entry_count: u32,
    pub cluster_count: u32,
    pub url_ptr_pos: u64,
    pub title_ptr_pos: u64,
    pub cluster_ptr_pos: u64,
    pub mime_list_pos: u64,
    /// Index of the main page entry, if the file has one.
    pub main_page: Option<u32>,
    pub checksum_pos: u64,
}

/// What a directory entry points at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryKind {
    /// Data stored in a cluster. `mime` indexes [`Zim::mime_types`].
    Content { mime: u16, cluster: u32, blob: u32 },
    /// Another entry, by index in URL order.
    Redirect { target: u32 },
    /// Link targets and deleted entries from old writers; they carry no data.
    Other,
}

/// A directory entry ("dirent").
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// Position in the URL pointer list (URL order).
    pub index: u32,
    pub namespace: char,
    /// Path without the namespace, e.g. `Terra_Blade`.
    pub path: String,
    /// Title as stored; empty means "same as the path". Use [`Entry::title`] for display.
    pub raw_title: String,
    pub kind: EntryKind,
}

impl Entry {
    /// Display title: the stored title, or the path when the title is empty.
    pub fn title(&self) -> &str {
        if self.raw_title.is_empty() {
            &self.path
        } else {
            &self.raw_title
        }
    }

    pub fn is_redirect(&self) -> bool {
        matches!(self.kind, EntryKind::Redirect { .. })
    }
}

/// A decompressed cluster.
#[derive(Debug, Clone)]
pub struct Cluster {
    data: Vec<u8>,
    offsets: Vec<u64>,
}

impl Cluster {
    /// Decodes a raw cluster (info byte + data) as stored in the file.
    pub fn decode(number: u32, raw: &[u8]) -> Result<Self> {
        let (&info, body) = raw
            .split_first()
            .ok_or_else(|| ZimError::Format(format!("cluster {number} is empty")))?;
        let extended = info & 0x10 != 0;
        let data = match info & 0x0F {
            0 | 1 => body.to_vec(),
            5 => decode_zstd(number, body, MAX_CLUSTER_SIZE)?,
            code => {
                return Err(ZimError::Compression {
                    cluster: number,
                    code,
                });
            }
        };
        let width = if extended { 8 } else { 4 };
        let read_off = |i: usize| -> Result<u64> {
            let at = i as u64 * width as u64;
            if extended {
                u64_at(&data, at)
            } else {
                u32_at(&data, at).map(u64::from)
            }
            .map_err(|_| ZimError::Format(format!("cluster {number}: offset table out of range")))
        };
        let first = read_off(0)?;
        if first == 0 || first % width as u64 != 0 || first > data.len() as u64 {
            return Err(ZimError::Format(format!(
                "cluster {number}: bad offset table size {first}"
            )));
        }
        let count = (first / width as u64) as usize;
        let offsets = (0..count).map(read_off).collect::<Result<Vec<_>>>()?;
        if offsets.windows(2).any(|w| w[0] > w[1])
            || offsets.last().is_some_and(|&o| o > data.len() as u64)
        {
            return Err(ZimError::Format(format!(
                "cluster {number}: offsets not increasing or past the end"
            )));
        }
        Ok(Self { data, offsets })
    }

    /// Number of blobs in the cluster.
    pub fn blob_count(&self) -> usize {
        self.offsets.len().saturating_sub(1)
    }

    /// Size of the decompressed cluster in bytes.
    pub fn decoded_size(&self) -> usize {
        self.data.len()
    }

    /// Blob `n`, or `None` when out of range.
    pub fn blob(&self, n: u32) -> Option<&[u8]> {
        let n = n as usize;
        let start = usize::try_from(*self.offsets.get(n)?).ok()?;
        let end = usize::try_from(*self.offsets.get(n.checked_add(1)?)?).ok()?;
        self.data.get(start..end)
    }
}

/// The bytes of a ZIM file: memory-mapped, or owned (tests, small files).
enum Storage {
    Map(Mmap),
    Bytes(Vec<u8>),
}

impl std::ops::Deref for Storage {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        match self {
            Storage::Map(m) => m,
            Storage::Bytes(b) => b,
        }
    }
}

/// An open ZIM file.
pub struct Zim {
    map: Storage,
    header: Header,
    mimes: Vec<String>,
    cache: Mutex<VecDeque<(u32, Arc<Cluster>)>>,
}

impl std::fmt::Debug for Zim {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Zim")
            .field("header", &self.header)
            .field("mimes", &self.mimes)
            .finish_non_exhaustive()
    }
}

impl Zim {
    /// Opens and memory-maps a ZIM file and reads its header and MIME list.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let file = File::open(path)?;
        // SAFETY: the map is read-only. The ZIM is not expected to change while it is open; if
        // another process truncated it, reads could fault, which is the usual mmap caveat.
        let map = unsafe { Mmap::map(&file)? };
        Self::from_storage(Storage::Map(map))
    }

    /// Reads a ZIM file held in memory.
    pub fn from_bytes(bytes: Vec<u8>) -> Result<Self> {
        Self::from_storage(Storage::Bytes(bytes))
    }

    fn from_storage(map: Storage) -> Result<Self> {
        let h = map
            .get(..HEADER_LEN)
            .ok_or_else(|| ZimError::Format("file shorter than the header".into()))?;
        if u32_at(h, 0)? != MAGIC {
            return Err(ZimError::Format("bad magic number".into()));
        }
        let main_page = u32_at(h, 64)?;
        let header = Header {
            major_version: u16_at(h, 4)?,
            minor_version: u16_at(h, 6)?,
            entry_count: u32_at(h, 24)?,
            cluster_count: u32_at(h, 28)?,
            url_ptr_pos: u64_at(h, 32)?,
            title_ptr_pos: u64_at(h, 40)?,
            cluster_ptr_pos: u64_at(h, 48)?,
            mime_list_pos: u64_at(h, 56)?,
            main_page: (main_page != u32::MAX).then_some(main_page),
            checksum_pos: u64_at(h, 72)?,
        };
        let len = map.len() as u64;
        let url_end = table_pos(header.url_ptr_pos, header.entry_count.into());
        let cluster_end = table_pos(header.cluster_ptr_pos, header.cluster_count.into());
        if url_end.is_none_or(|e| e > len)
            || cluster_end.is_none_or(|e| e > len)
            || header.mime_list_pos >= len
        {
            return Err(ZimError::Format(
                "pointer lists lie outside the file".into(),
            ));
        }

        let mut mimes = Vec::new();
        let mut pos = header.mime_list_pos;
        loop {
            let s = cstr_at(&map, pos)?;
            if s.is_empty() {
                break;
            }
            pos += s.len() as u64 + 1;
            mimes.push(String::from_utf8_lossy(s).into_owned());
        }

        Ok(Self {
            map,
            header,
            mimes,
            cache: Mutex::new(VecDeque::with_capacity(CLUSTER_CACHE)),
        })
    }

    pub fn header(&self) -> &Header {
        &self.header
    }

    /// The MIME types, indexed by [`EntryKind::Content::mime`].
    pub fn mime_types(&self) -> &[String] {
        &self.mimes
    }

    pub fn entry_count(&self) -> u32 {
        self.header.entry_count
    }

    /// MIME type of a content entry; `None` for redirects and other entries.
    pub fn mime_of(&self, entry: &Entry) -> Option<&str> {
        match entry.kind {
            EntryKind::Content { mime, .. } => self.mimes.get(mime as usize).map(String::as_str),
            _ => None,
        }
    }

    /// File position of entry `index`'s dirent (from the URL pointer list).
    fn dirent_pos(&self, index: u32) -> Result<u64> {
        if index >= self.header.entry_count {
            return Err(ZimError::Format(format!(
                "entry index {index} out of range"
            )));
        }
        // In range: `from_storage` checked the whole pointer list lies inside the file.
        let at = table_pos(self.header.url_ptr_pos, index.into())
            .ok_or_else(|| ZimError::Format(format!("entry {index}: bad pointer list")))?;
        let pos = u64_at(&self.map, at)?;
        // Fixed fields up to the namespace byte must be present.
        bytes_at(&self.map, pos, 8)
            .map_err(|_| ZimError::Format(format!("entry {index} points outside the file")))?;
        Ok(pos)
    }

    /// Namespace byte and path bytes of an entry, without decoding the rest (for the search).
    fn key_of(&self, index: u32) -> Result<(u8, &[u8])> {
        let pos = self.dirent_pos(index)?;
        let mime = u16_at(&self.map, pos)?;
        let ns = u8_at(&self.map, pos + 3)?;
        Ok((ns, cstr_at(&self.map, pos + path_offset(mime))?))
    }

    /// The entry at `index` in URL order.
    pub fn entry(&self, index: u32) -> Result<Entry> {
        let pos = self.dirent_pos(index)?;
        let m = &self.map;
        let mime = u16_at(m, pos)?;
        let ns = u8_at(m, pos + 3)?;
        let kind = match mime {
            MIME_REDIRECT => EntryKind::Redirect {
                target: u32_at(m, pos + 8)?,
            },
            MIME_LINK_TARGET | MIME_DELETED => EntryKind::Other,
            _ => EntryKind::Content {
                mime,
                cluster: u32_at(m, pos + 8)?,
                blob: u32_at(m, pos + 12)?,
            },
        };
        let path_at = pos + path_offset(mime);
        let path = cstr_at(m, path_at)?;
        let title = cstr_at(m, path_at + path.len() as u64 + 1)?;
        Ok(Entry {
            index,
            namespace: char::from(ns),
            path: String::from_utf8_lossy(path).into_owned(),
            raw_title: String::from_utf8_lossy(title).into_owned(),
            kind,
        })
    }

    /// Finds an entry by namespace and path (binary search over the URL pointer list).
    /// Does not follow redirects; see [`Zim::resolve`].
    pub fn find(&self, namespace: char, path: &str) -> Result<Option<Entry>> {
        let ns = u8::try_from(namespace)
            .map_err(|_| ZimError::Format(format!("namespace {namespace:?} is not ASCII")))?;
        let key = (ns, path.as_bytes());
        let (mut lo, mut hi) = (0u32, self.header.entry_count);
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            match self.key_of(mid)?.cmp(&key) {
                std::cmp::Ordering::Less => lo = mid + 1,
                std::cmp::Ordering::Greater => hi = mid,
                std::cmp::Ordering::Equal => return self.entry(mid).map(Some),
            }
        }
        Ok(None)
    }

    /// Follows redirects until a non-redirect entry.
    pub fn resolve(&self, entry: Entry) -> Result<Entry> {
        let mut current = entry;
        for _ in 0..MAX_REDIRECTS {
            match current.kind {
                EntryKind::Redirect { target } => current = self.entry(target)?,
                _ => return Ok(current),
            }
        }
        Err(ZimError::RedirectLoop(current.index))
    }

    /// Raw (still compressed) bytes of cluster `n`, including the info byte.
    fn raw_cluster(&self, n: u32) -> Result<&[u8]> {
        if n >= self.header.cluster_count {
            return Err(ZimError::Format(format!("cluster {n} out of range")));
        }
        let ptr = |i: u32| -> Result<u64> {
            let at = table_pos(self.header.cluster_ptr_pos, i.into())
                .ok_or_else(|| ZimError::Format(format!("cluster {i}: bad pointer list")))?;
            u64_at(&self.map, at)
        };
        let len = self.map.len() as u64;
        let start = ptr(n)?;
        let end = if n + 1 < self.header.cluster_count {
            ptr(n + 1)?
        } else {
            // The last cluster ends where the checksum starts (or at the end of the file).
            let c = self.header.checksum_pos;
            if c > start && c <= len { c } else { len }
        };
        let outside = || ZimError::Format(format!("cluster {n} lies outside the file"));
        let size = end
            .checked_sub(start)
            .filter(|&s| s > 0)
            .ok_or_else(outside)?;
        bytes_at(
            &self.map,
            start,
            usize::try_from(size).map_err(|_| outside())?,
        )
        .map_err(|_| outside())
    }

    /// Reads and decompresses cluster `n`. Not cached; see [`Zim::blob`] for cached access.
    pub fn cluster(&self, n: u32) -> Result<Cluster> {
        Cluster::decode(n, self.raw_cluster(n)?)
    }

    /// Blob `blob` of cluster `cluster`, using a small cache of recently decoded clusters.
    pub fn blob(&self, cluster: u32, blob: u32) -> Result<Vec<u8>> {
        let cached = {
            let cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            cache
                .iter()
                .find(|(n, _)| *n == cluster)
                .map(|(_, c)| c.clone())
        };
        let decoded = match cached {
            Some(c) => c,
            None => {
                let c = Arc::new(self.cluster(cluster)?);
                let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
                if cache.len() >= CLUSTER_CACHE {
                    cache.pop_front();
                }
                cache.push_back((cluster, c.clone()));
                c
            }
        };
        decoded
            .blob(blob)
            .map(<[u8]>::to_vec)
            .ok_or_else(|| ZimError::Format(format!("blob {blob} missing from cluster {cluster}")))
    }

    /// Content of an entry, following redirects.
    pub fn content(&self, entry: &Entry) -> Result<Vec<u8>> {
        let resolved = self.resolve(entry.clone())?;
        match resolved.kind {
            EntryKind::Content { cluster, blob, .. } => self.blob(cluster, blob),
            _ => Err(ZimError::Format(format!(
                "entry {} ({}) has no content",
                resolved.index, resolved.path
            ))),
        }
    }

    /// A metadata value (`M` namespace), e.g. `Date`, `Title`, `Language`.
    pub fn metadata(&self, name: &str) -> Result<Option<String>> {
        match self.find('M', name)? {
            Some(e) => Ok(Some(
                String::from_utf8_lossy(&self.content(&e)?).into_owned(),
            )),
            None => Ok(None),
        }
    }

    /// All entries in URL order.
    pub fn entries(&self) -> impl Iterator<Item = Result<Entry>> + '_ {
        (0..self.header.entry_count).map(|i| self.entry(i))
    }
}

/// Offset of the path inside a dirent, by MIME value.
fn path_offset(mime: u16) -> u64 {
    match mime {
        MIME_REDIRECT => 12,
        MIME_LINK_TARGET | MIME_DELETED => 8,
        _ => 16,
    }
}

/// Position of item `index` in a table of 8-byte pointers starting at `base`; `None` on
/// overflow. With `index` = the item count this is the end of the table.
fn table_pos(base: u64, index: u64) -> Option<u64> {
    index.checked_mul(8).and_then(|o| base.checked_add(o))
}

// Every read of the file goes through these: a position or length outside the file (or one
// that overflows) is a `ZimError::Format`, never a panic.

/// `len` bytes at position `at`.
fn bytes_at(b: &[u8], at: u64, len: usize) -> Result<&[u8]> {
    usize::try_from(at)
        .ok()
        .and_then(|start| b.get(start..start.checked_add(len)?))
        .ok_or_else(|| ZimError::Format(format!("{len} bytes at {at} lie outside the file")))
}

fn u8_at(b: &[u8], at: u64) -> Result<u8> {
    Ok(bytes_at(b, at, 1)?[0])
}

fn u16_at(b: &[u8], at: u64) -> Result<u16> {
    Ok(u16::from_le_bytes(bytes_at(b, at, 2)?.try_into().unwrap()))
}

fn u32_at(b: &[u8], at: u64) -> Result<u32> {
    Ok(u32::from_le_bytes(bytes_at(b, at, 4)?.try_into().unwrap()))
}

fn u64_at(b: &[u8], at: u64) -> Result<u64> {
    Ok(u64::from_le_bytes(bytes_at(b, at, 8)?.try_into().unwrap()))
}

/// The null-terminated string starting at `at` (without the terminator).
fn cstr_at(b: &[u8], at: u64) -> Result<&[u8]> {
    let rest = usize::try_from(at)
        .ok()
        .and_then(|start| b.get(start..))
        .ok_or_else(|| ZimError::Format(format!("string at {at} lies outside the file")))?;
    let end = rest
        .iter()
        .position(|&c| c == 0)
        .ok_or_else(|| ZimError::Format(format!("unterminated string at {at}")))?;
    Ok(&rest[..end])
}

/// Decompresses a zstd cluster body, failing once the output passes `limit` bytes.
fn decode_zstd(number: u32, body: &[u8], limit: u64) -> Result<Vec<u8>> {
    use std::io::Read;
    let failed =
        |e: std::io::Error| ZimError::Format(format!("cluster {number}: zstd decode failed: {e}"));
    let decoder = zstd::stream::read::Decoder::with_buffer(body).map_err(failed)?;
    let mut out = Vec::new();
    decoder
        .take(limit.saturating_add(1))
        .read_to_end(&mut out)
        .map_err(failed)?;
    if out.len() as u64 > limit {
        return Err(ZimError::Format(format!(
            "cluster {number} decompresses to more than {limit} bytes"
        )));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cluster_bytes(info: u8, blobs: &[&[u8]], extended: bool) -> Vec<u8> {
        let width = if extended { 8 } else { 4 };
        let table = (blobs.len() + 1) * width;
        let mut offsets = vec![table as u64];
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
        let mut raw = vec![info | if extended { 0x10 } else { 0 }];
        if info & 0x0F == 5 {
            raw.extend(zstd::stream::encode_all(&body[..], 3).unwrap());
        } else {
            raw.extend(body);
        }
        raw
    }

    #[test]
    fn decodes_uncompressed_cluster() {
        let raw = cluster_bytes(1, &[b"hello", b"", b"world"], false);
        let c = Cluster::decode(0, &raw).unwrap();
        assert_eq!(c.blob_count(), 3);
        assert_eq!(c.blob(0), Some(&b"hello"[..]));
        assert_eq!(c.blob(1), Some(&b""[..]));
        assert_eq!(c.blob(2), Some(&b"world"[..]));
        assert_eq!(c.blob(3), None);
    }

    #[test]
    fn decodes_zstd_cluster_with_8_byte_offsets() {
        let raw = cluster_bytes(5, &[b"<html>a</html>", b"<html>bb</html>"], true);
        let c = Cluster::decode(7, &raw).unwrap();
        assert_eq!(c.blob_count(), 2);
        assert_eq!(c.blob(1), Some(&b"<html>bb</html>"[..]));
    }

    #[test]
    fn limits_decompressed_size() {
        let body = zstd::stream::encode_all(&vec![0u8; 1 << 20][..], 3).unwrap();
        assert_eq!(decode_zstd(0, &body, 1 << 20).unwrap().len(), 1 << 20);
        assert!(matches!(
            decode_zstd(9, &body, 1000),
            Err(ZimError::Format(m)) if m.contains("more than 1000 bytes")
        ));
    }

    #[test]
    fn rejects_unknown_compression() {
        let raw = cluster_bytes(4, &[b"x"], false);
        assert!(matches!(
            Cluster::decode(3, &raw),
            Err(ZimError::Compression {
                cluster: 3,
                code: 4
            })
        ));
    }

    #[test]
    fn rejects_bad_offset_table() {
        // Offset table claims 1000 bytes in a 9-byte cluster.
        let mut raw = vec![1u8];
        raw.extend_from_slice(&1000u32.to_le_bytes());
        raw.extend_from_slice(&[0; 4]);
        assert!(Cluster::decode(0, &raw).is_err());
    }
}
