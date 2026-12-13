//! A PC without the Vulkan loader (`vulkan-1.dll`): a VM, the Microsoft Basic Display Adapter,
//! some old integrated GPUs. WikiHelp must start there and transcribe on the CPU
//! (`src/vulkan_loader.rs`).
//!
//! 1. A binary that imports `vulkan-1.dll` doesn't start without it, so nothing that links
//!    `voice` may import it. This test binary links `voice` the way the app does, so its import
//!    table stands in for the app's. A whisper.cpp update that calls another Vulkan function
//!    directly would bring an import back; this test fails then.
//! 2. A copy of this binary in which every "vulkan-1.dll" is renamed to "vulkan-X.dll", which
//!    exists nowhere, runs as if the loader were missing, for that one process; nothing on the
//!    PC changes. The copy runs [`child`].
//!
//! Manual check of the same thing on any exe that links voice (PowerShell, Visual Studio tools):
//!   dumpbin /imports target\debug\examples\transcribe.exe | Select-String vulkan
//! It must print nothing.

#![cfg(windows)]

mod common;

use std::process::Command;

use voice::{Backend, WhisperTranscriber};
use wikihelp_core::{Transcriber, WhisperModel};

/// The test that runs [`child`] in the copy.
const CHILD_TEST: &str = "without_the_loader_everything_runs_on_the_cpu";
/// Set in the copy's environment.
const CHILD_ENV: &str = "WIKIHELP_TEST_NO_VULKAN_LOADER";
const LOADER: &[u8] = b"vulkan-1.dll";

#[test]
fn does_not_import_the_vulkan_loader() {
    let exe = std::fs::read(std::env::current_exe().unwrap()).unwrap();
    let dlls = imported_dlls(&exe);
    assert!(
        dlls.iter().any(|d| d.eq_ignore_ascii_case("kernel32.dll")),
        "import table not read: {dlls:?}"
    );
    assert!(
        !dlls.iter().any(|d| d.eq_ignore_ascii_case("vulkan-1.dll")),
        "this binary imports vulkan-1.dll, so it won't start without the Vulkan loader: \
         whisper.cpp calls a Vulkan function that src/vulkan_loader.rs doesn't define \
         (see `dumpbin /imports`). Imports: {dlls:?}"
    );
}

#[test]
fn without_the_loader_everything_runs_on_the_cpu() {
    if std::env::var_os(CHILD_ENV).is_some() {
        child();
        return;
    }
    let exe = std::env::current_exe().unwrap();
    let mut bytes = std::fs::read(&exe).unwrap();
    assert!(
        hide_loader(&mut bytes) > 0,
        "the loader's file name is not in this binary"
    );
    // The copy is as big as this binary (about 70 MB): deleted however this test ends.
    let dir = TempDir(
        std::env::temp_dir().join(format!("wikihelp-no-vulkan-loader-{}", std::process::id())),
    );
    std::fs::create_dir_all(&dir.0).unwrap();
    let copy = dir.0.join(exe.file_name().unwrap());
    std::fs::write(&copy, &bytes).unwrap();
    drop(bytes);

    let output = Command::new(&copy)
        .args([CHILD_TEST, "--exact", "--nocapture", "--test-threads=1"])
        .env(CHILD_ENV, "1")
        .output()
        .unwrap();
    drop(dir);
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    // 0xC0000135 (STATUS_DLL_NOT_FOUND): the copy imports vulkan-1.dll and never started.
    assert!(
        output.status.success(),
        "the copy without a Vulkan loader failed ({:?}):\n{text}",
        output.status
    );
    assert!(text.contains("1 passed"), "the copy ran no test:\n{text}");
}

/// A folder deleted, with everything in it, when this is dropped (also on a panic).
struct TempDir(std::path::PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Runs in the copy that cannot find the loader.
fn child() {
    voice::silence_native_logs();
    assert!(!voice::vulkan_loader_present());
    // Asked twice: the first answer is kept.
    assert!(voice::gpus().is_empty());
    assert!(voice::gpus().is_empty());
    assert_eq!(voice::offered_models(), vec![WhisperModel::BaseEn]);

    // Loading a model starts ggml's Vulkan backend even on the CPU; without the stand-in in
    // src/vulkan_loader.rs that call would end the process.
    let Some(dir) = common::models_dir() else {
        return;
    };
    let t = WhisperTranscriber::open(&dir, WhisperModel::BaseEn, false).expect("loads on CPU");
    assert_eq!(t.backend(), &Backend::Cpu);
    let clip = common::read_wav(&common::fixture_path("zenith.wav"));
    let text = t.transcribe(&clip).unwrap();
    assert!(common::contains_name(&text, "Zenith"), "{text}");
}

/// Renames every "vulkan-1.dll" in `bytes`, ASCII or UTF-16, any case, to "vulkan-X.dll".
/// Returns how many it renamed.
fn hide_loader(bytes: &mut [u8]) -> usize {
    let mut renamed = 0;
    for stride in [1, 2] {
        let len = LOADER.len() * stride;
        let mut i = 0;
        while i + len <= bytes.len() {
            // Cheap first test: this runs over the whole (unoptimized) binary.
            if (bytes[i] | 0x20) != LOADER[0] {
                i += 1;
                continue;
            }
            let found = (0..LOADER.len()).all(|k| {
                bytes[i + k * stride].eq_ignore_ascii_case(&LOADER[k])
                    && (stride == 1 || bytes[i + k * stride + 1] == 0)
            });
            if found {
                bytes[i + 7 * stride] = b'X'; // "vulkan-1" -> "vulkan-X"
                renamed += 1;
                i += len;
            } else {
                i += 1;
            }
        }
    }
    renamed
}

/// The DLLs a 64-bit PE file imports, from its import and delay-load import tables.
fn imported_dlls(pe: &[u8]) -> Vec<String> {
    let u16_at = |at: usize| u16::from_le_bytes([pe[at], pe[at + 1]]);
    let u32_at = |at: usize| u32::from_le_bytes(pe[at..at + 4].try_into().unwrap());
    let nt = u32_at(0x3c) as usize;
    assert_eq!(&pe[nt..nt + 4], b"PE\0\0", "not a PE file");
    let coff = nt + 4;
    let optional = coff + 20;
    assert_eq!(u16_at(optional), 0x20b, "not a 64-bit (PE32+) image");
    let sections = optional + usize::from(u16_at(coff + 16));
    let section_count = usize::from(u16_at(coff + 2));
    // File offset of an address in the loaded image.
    let offset = |rva: u32| -> usize {
        (0..section_count)
            .find_map(|s| {
                let header = sections + s * 40;
                let (size, start) = (
                    u32_at(header + 8).max(u32_at(header + 16)),
                    u32_at(header + 12),
                );
                (start..start + size)
                    .contains(&rva)
                    .then(|| (rva - start + u32_at(header + 20)) as usize)
            })
            .expect("address outside every section")
    };
    let name_at = |rva: u32| {
        let start = offset(rva);
        let len = pe[start..].iter().position(|&b| b == 0).unwrap();
        String::from_utf8_lossy(&pe[start..start + len]).into_owned()
    };
    // Data directories (PE32+): 1 is the import table, 13 the delay-load import table.
    let directory = |index: usize| u32_at(optional + 112 + index * 8);
    let mut dlls = Vec::new();
    // Each table is a list of descriptors ending with an empty one: 20 bytes with the name's
    // address at +12, and 32 bytes with it at +4.
    for (rva, size, name_field) in [(directory(1), 20, 12), (directory(13), 32, 4)] {
        if rva == 0 {
            continue;
        }
        let mut descriptor = offset(rva);
        while u32_at(descriptor + name_field) != 0 {
            dlls.push(name_at(u32_at(descriptor + name_field)));
            descriptor += size;
        }
    }
    dlls
}

#[test]
fn hide_loader_renames_every_spelling() {
    let utf16 = |s: &str| -> Vec<u8> { s.encode_utf16().flat_map(u16::to_le_bytes).collect() };
    let mut bytes = b"..vulkan-1.dll..VULKAN-1.DLL..vulkan-1.so..v".to_vec();
    bytes.extend(utf16("vulkan-1.dll"));
    assert_eq!(hide_loader(&mut bytes), 3);
    let mut expected = b"..vulkan-X.dll..VULKAN-X.DLL..vulkan-1.so..v".to_vec();
    expected.extend(utf16("vulkan-X.dll"));
    assert_eq!(bytes, expected);
}
