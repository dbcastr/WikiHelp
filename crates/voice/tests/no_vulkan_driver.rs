//! A PC with the Vulkan loader (vulkan-1.dll) but no working driver: a VM, the Microsoft Basic
//! Display Adapter, an old integrated GPU. ggml's Vulkan start-up throws a C++ exception there;
//! if it crossed into Rust the process would abort ("Rust cannot catch foreign exceptions",
//! 0xc0000409). Pointing the loader at a driver manifest that doesn't exist reproduces it.
//!
//! This file is its own test binary (process) because the override must be in place before
//! the first Vulkan call, and ggml keeps a successful Vulkan start-up for the whole process.
//!
//! Manual check of the same thing (PowerShell):
//!   $env:VK_DRIVER_FILES = 'C:\nonexistent\no_icd.json'; $env:VK_ICD_FILENAMES = $env:VK_DRIVER_FILES
//!   cargo run -p voice --example transcribe -- crates\voice\tests\fixtures\zenith.wav
//! It must print "on CPU" and the transcript instead of aborting.
//!
//! A PC with no Vulkan loader at all is `no_vulkan_loader.rs`.

mod common;

use voice::{Backend, WhisperTranscriber};
use wikihelp_core::{Transcriber, WhisperModel};

#[test]
fn without_a_vulkan_driver_everything_runs_on_the_cpu() {
    let missing = r"C:\nonexistent\no_icd.json";
    // SAFETY: the only test in this binary; nothing else reads the environment concurrently,
    // and no Vulkan call has happened yet.
    unsafe {
        std::env::set_var("VK_DRIVER_FILES", missing);
        std::env::set_var("VK_ICD_FILENAMES", missing);
    }
    voice::silence_native_logs();

    // Asking twice: a failed Vulkan start-up is retried on every call and must stay caught.
    assert!(voice::gpus().is_empty());
    assert!(voice::gpus().is_empty());
    assert_eq!(voice::offered_models(), vec![WhisperModel::BaseEn]);

    let Some(dir) = common::models_dir() else {
        return;
    };
    let t = WhisperTranscriber::open(&dir, WhisperModel::BaseEn, false).expect("loads on CPU");
    assert_eq!(t.backend(), &Backend::Cpu);
    let clip = common::read_wav(&common::fixture_path("zenith.wav"));
    let text = t.transcribe(&clip).unwrap();
    assert!(common::contains_name(&text, "Zenith"), "{text}");
}
