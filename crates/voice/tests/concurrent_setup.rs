//! ggml's Vulkan start-up and device creation are not thread-safe: before the crate serialized
//! them, loading models on several threads at once, or listing GPUs during a load (say, the
//! settings screen asking `offered_models()` while the app loads the model at start-up),
//! crashed with an access violation on every run. This file is its own test binary so the race
//! is on the process's very first Vulkan start-up.

mod common;

use std::thread;

use voice::{ModelFile, WhisperTranscriber};
use wikihelp_core::WhisperModel;

#[test]
fn parallel_loads_and_gpu_listing_are_safe() {
    voice::silence_native_logs();
    let model =
        common::models_dir().map(|dir| ModelFile::for_model(WhisperModel::BaseEn).path(&dir));
    let loads: Vec<_> = (0..3)
        .filter_map(|_| model.clone())
        .map(|path| thread::spawn(move || WhisperTranscriber::load(&path, false).map(drop)))
        .collect();
    let listers: Vec<_> = (0..2)
        .map(|_| {
            thread::spawn(|| {
                for _ in 0..50 {
                    let gpus = voice::gpus();
                    let offered = voice::offered_models();
                    assert_eq!(offered.len(), if gpus.is_empty() { 1 } else { 2 });
                }
            })
        })
        .collect();
    for h in loads {
        h.join().unwrap().expect("model loads");
    }
    for h in listers {
        h.join().unwrap();
    }
}
