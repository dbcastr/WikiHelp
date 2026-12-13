//! The GPU crash guard: after a recorded GPU crash the app calls `voice::disable_vulkan()` at
//! start-up, and from then on Whisper must not run any graphics-driver code in that process.
//!
//! This file is its own test binary (process) because the switch only works before anything
//! starts Vulkan, and a started Vulkan lasts for the process. A call after Vulkan started is
//! tested in `src/vulkan_loader.rs`.

#![cfg(windows)]

mod common;

use std::path::Path;

use voice::{Backend, WhisperTranscriber};
use wikihelp_core::{Transcriber, WhisperModel};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;

#[test]
fn with_vulkan_off_everything_runs_on_the_cpu_without_the_driver() {
    assert!(!voice::vulkan_disabled());
    assert!(voice::disable_vulkan());
    assert!(voice::vulkan_disabled());
    // Asking again keeps it off.
    assert!(voice::disable_vulkan());
    voice::silence_native_logs();

    assert!(voice::gpus().is_empty());
    assert_eq!(voice::offered_models(), vec![WhisperModel::BaseEn]);

    // Loading a model starts ggml's Vulkan backend even on the CPU; switched off, the stand-in
    // answers it. force_cpu is false: the switch alone keeps the load off the GPU.
    if let Some(dir) = common::models_dir() {
        let t = WhisperTranscriber::open(&dir, WhisperModel::BaseEn, false).expect("loads on CPU");
        assert_eq!(t.backend(), &Backend::Cpu);
        let clip = common::read_wav(&common::fixture_path("zenith.wav"));
        let text = t.transcribe(&clip).unwrap();
        assert!(common::contains_name(&text, "Zenith"), "{text}");
    }

    // Settings may still ask whether the loader is installed: with Vulkan off that only looks
    // at the file.
    let installed = std::env::var_os("SystemRoot")
        .map(|root| Path::new(&root).join(r"System32\vulkan-1.dll").is_file());
    let present = voice::vulkan_loader_present();
    if let Some(installed) = installed {
        assert_eq!(present, installed);
    }

    // No Vulkan code ran at all: the loader (which would load the driver) was never loaded.
    let name: Vec<u16> = "vulkan-1.dll".encode_utf16().chain([0]).collect();
    // SAFETY: a NUL-terminated wide string; only looks up an already-loaded module.
    let module = unsafe { GetModuleHandleW(name.as_ptr()) };
    assert!(module.is_null(), "vulkan-1.dll was loaded");
}
