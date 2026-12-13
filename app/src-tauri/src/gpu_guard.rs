//! GPU crash guard (PLAN step 17).
//!
//! A graphics driver that throws while ggml starts Vulkan or creates its device aborts the
//! whole process (a C++ exception; Rust can't catch it), so WikiHelp would crash at every start.
//! The guard turns that into one crash:
//!
//! - While something runs that may execute graphics-driver code (a model load: even a CPU load
//!   starts ggml's Vulkan registry; or listing GPUs before any load has returned),
//!   `gpu-check.pending` is in the data folder, holding the graphics drivers at that moment. It
//!   is reference-counted: written when the first such call starts, removed when the last one
//!   returns. After a normal exit begins, nothing writes it any more.
//! - At start, a marker that is still there means the process died in driver code. It becomes
//!   `gpu-crash.json` (the drivers at the time; nothing secret) and is removed.
//! - With a crash on record and the same drivers, the session keeps Vulkan off altogether
//!   (`voice::disable_vulkan`, before any other voice call): no driver code runs, Whisper is on
//!   the CPU, and Settings says "GPU transcription crashed last time; using CPU", with "Try GPU
//!   again (restarts WikiHelp)": Vulkan can't be turned back on within a process.
//! - With any driver changed (an update may well fix it), the session proceeds normally,
//!   guarded: a GPU load that works clears the record; a crash records the new drivers, so each
//!   driver version gets one try.
//!
//! The drivers are the user-mode driver versions DXGI reports for every hardware adapter (on a
//! laptop with two GPUs, ggml may well use the one that isn't primary).

use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

use serde::{Deserialize, Serialize};

pub const MARKER_FILE: &str = "gpu-check.pending";
pub const RECORD_FILE: &str = "gpu-crash.json";

/// Shown in Settings while the GPU is kept off.
pub const CRASH_NOTE: &str = "GPU transcription crashed last time; using CPU";

/// A graphics adapter and its driver version.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Driver {
    /// E.g. "NVIDIA GeForce RTX 4060 Ti".
    pub adapter: String,
    /// User-mode driver version, e.g. "32.0.15.6094".
    pub version: String,
}

/// What `gpu-check.pending` and `gpu-crash.json` hold.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Record {
    /// Every hardware adapter and its driver at the time; empty if they couldn't be read.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub drivers: Vec<Driver>,
    /// The primary adapter only: records written before every adapter was kept. Read, never
    /// written.
    #[serde(default, skip_serializing)]
    pub driver: Option<Driver>,
}

impl Record {
    fn new(drivers: &[Driver]) -> Self {
        let mut drivers = drivers.to_vec();
        drivers.sort();
        Self {
            drivers,
            driver: None,
        }
    }

    /// The drivers now differ from the ones on record: one changed, came or went. Unknown on
    /// either side (empty) never counts as a change.
    fn updated(&self, now: &[Driver]) -> bool {
        if now.is_empty() {
            return false;
        }
        if let Some(then) = &self.driver {
            // An older record: the primary adapter only. Updated if that adapter's driver
            // changed, or it is gone.
            return !now.contains(then);
        }
        if self.drivers.is_empty() {
            return false;
        }
        let mut now = now.to_vec();
        now.sort();
        now != self.drivers
    }
}

#[derive(Debug)]
struct State {
    /// The crash on record, if any.
    crash: Option<Record>,
    /// This session stays off the GPU (Vulkan off, CPU loads).
    keep_off: bool,
    /// Calls in driver code now; the marker is there while this is above 0.
    running: usize,
    /// A model load has returned: Vulkan's start-up is behind us, and listing GPUs creates no
    /// device, so it needs no marker.
    loaded: bool,
    /// A normal exit has begun: nothing writes the marker any more.
    exiting: bool,
}

pub struct GpuGuard {
    /// The data folder; `None` (no data folder): no guard at all.
    dir: Option<PathBuf>,
    /// The drivers now.
    drivers: Vec<Driver>,
    state: Mutex<State>,
}

impl GpuGuard {
    /// At start, before any voice call: records a crash that a leftover marker shows, then
    /// decides whether this session keeps off the GPU (`keep_off_gpu`). `drivers` are the
    /// graphics drivers now.
    pub fn start(dir: Option<PathBuf>, drivers: Vec<Driver>) -> Self {
        let mut crash = None;
        if let Some(dir) = &dir {
            let marker = dir.join(MARKER_FILE);
            if marker.is_file() {
                let record: Record = read_json(&marker).unwrap_or_default();
                eprintln!(
                    "gpu: last time WikiHelp stopped in graphics-driver code (a driver crash?); \
                     using the CPU"
                );
                write_json(&dir.join(RECORD_FILE), &record);
                let _ = std::fs::remove_file(&marker);
            }
            crash = read_json::<Record>(&dir.join(RECORD_FILE));
        }
        let keep_off = match &crash {
            None => false,
            Some(record) if record.updated(&drivers) => {
                eprintln!("gpu: a graphics driver changed since the crash; trying the GPU");
                false
            }
            Some(_) => true,
        };
        Self {
            dir,
            drivers,
            state: Mutex::new(State {
                crash,
                keep_off,
                running: 0,
                loaded: false,
                exiting: false,
            }),
        }
    }

    /// No guard (`--demo`, or no data folder).
    #[cfg(test)]
    pub fn none() -> Self {
        Self::start(None, Vec::new())
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// This session stays off the GPU: a crash on record, and no driver has changed. The app
    /// then turns Vulkan off before any other voice call, and loads on the CPU.
    pub fn keep_off_gpu(&self) -> bool {
        self.state().keep_off
    }

    /// "Try GPU again": forgets the crash. Takes effect at the next start (the app restarts).
    pub fn forget_crash(&self) {
        self.state().crash = None;
        if let Some(dir) = &self.dir {
            let _ = std::fs::remove_file(dir.join(RECORD_FILE));
        }
    }

    /// Before a model load: the marker is there until the returned guard is dropped, i.e. the
    /// load returned (ready, or failed with an error).
    pub fn before_load(&self) -> Pending<'_> {
        Pending {
            guard: self,
            armed: self.enter(),
            load: true,
        }
    }

    /// Before listing GPUs (`gpus`, `offered_models`): the marker is there until the returned
    /// guard is dropped. Not needed, and not written, once a model load has returned.
    pub fn before_listing(&self) -> Pending<'_> {
        let armed = !self.state().loaded && self.enter();
        Pending {
            guard: self,
            armed,
            load: false,
        }
    }

    /// One more call in driver code; the first writes the marker. `false` when nothing is
    /// guarded (no data folder, the GPU kept off, or exiting).
    fn enter(&self) -> bool {
        let Some(dir) = &self.dir else {
            return false;
        };
        let mut state = self.state();
        if state.keep_off || state.exiting {
            return false;
        }
        state.running += 1;
        if state.running == 1 {
            write_json(&dir.join(MARKER_FILE), &Record::new(&self.drivers));
        }
        true
    }

    /// One call fewer in driver code; the last removes the marker.
    fn leave(&self) {
        let mut state = self.state();
        state.running = state.running.saturating_sub(1);
        if state.running == 0
            && let Some(dir) = &self.dir
        {
            let _ = std::fs::remove_file(dir.join(MARKER_FILE));
        }
    }

    /// A normal exit: driver code that was running did not crash the process. From now on
    /// nothing writes the marker.
    pub fn exit(&self) {
        self.state().exiting = true;
        if let Some(dir) = &self.dir {
            let _ = std::fs::remove_file(dir.join(MARKER_FILE));
        }
    }
}

/// A call in driver code in progress (see `GpuGuard::before_load`, `before_listing`).
pub struct Pending<'a> {
    guard: &'a GpuGuard,
    /// It counts towards the marker.
    armed: bool,
    /// A model load (not a GPU listing).
    load: bool,
}

impl Pending<'_> {
    /// The load worked. On the GPU, that clears a crash on record (these drivers work).
    pub fn worked(self, on_gpu: bool) {
        if on_gpu && self.guard.state().crash.is_some() {
            eprintln!("gpu: the GPU works with these drivers; the crash record is cleared");
            self.guard.forget_crash();
        }
    }
}

impl Drop for Pending<'_> {
    fn drop(&mut self) {
        if self.load {
            self.guard.state().loaded = true;
        }
        if self.armed {
            self.guard.leave();
        }
    }
}

fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> Option<T> {
    let bytes = std::fs::read(path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn write_json<T: Serialize>(path: &Path, value: &T) {
    let written = serde_json::to_vec_pretty(value)
        .map_err(std::io::Error::other)
        .and_then(|json| {
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir)?;
            }
            std::fs::write(path, json)
        });
    if let Err(e) = written {
        eprintln!("gpu: couldn't write {}: {e}", path.display());
    }
}

/// Turns Vulkan off for the whole process (`voice::disable_vulkan`): no GPUs, CPU loads, no
/// graphics-driver code at all. Call before any voice call that can start Vulkan. `false` if
/// Vulkan had already started.
pub fn disable_vulkan() -> bool {
    voice::disable_vulkan()
}

/// Vulkan was turned off for this process (`voice::vulkan_disabled`).
pub fn vulkan_disabled() -> bool {
    voice::vulkan_disabled()
}

/// Every hardware graphics adapter and its user-mode driver version, from DXGI
/// (`IDXGIAdapter::CheckInterfaceSupport`); software adapters (the Basic Render Driver) are
/// left out. Empty if they can't be read. DXGI is not Vulkan: this runs no Vulkan driver code.
#[cfg(windows)]
pub fn drivers() -> Vec<Driver> {
    use windows::Win32::Graphics::Dxgi::{
        CreateDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE, IDXGIDevice, IDXGIFactory1,
    };
    use windows::core::Interface;
    let mut drivers = Vec::new();
    // SAFETY: plain DXGI calls; EnumAdapters1 fails (DXGI_ERROR_NOT_FOUND) after the last one.
    unsafe {
        let Ok(factory) = CreateDXGIFactory1::<IDXGIFactory1>() else {
            return drivers;
        };
        for index in 0.. {
            let Ok(adapter) = factory.EnumAdapters1(index) else {
                break;
            };
            let Ok(desc) = adapter.GetDesc1() else {
                continue;
            };
            if desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0 {
                continue;
            }
            let Ok(version) = adapter.CheckInterfaceSupport(&IDXGIDevice::IID) else {
                continue;
            };
            let name_len = desc
                .Description
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(desc.Description.len());
            drivers.push(Driver {
                adapter: String::from_utf16_lossy(&desc.Description[..name_len])
                    .trim()
                    .to_string(),
                version: version_string(version),
            });
        }
    }
    drivers
}

#[cfg(not(windows))]
pub fn drivers() -> Vec<Driver> {
    Vec::new()
}

/// A driver version as Windows shows it: four 16-bit parts, highest first.
fn version_string(v: i64) -> String {
    let v = v as u64;
    format!(
        "{}.{}.{}.{}",
        v >> 48,
        (v >> 32) & 0xFFFF,
        (v >> 16) & 0xFFFF,
        v & 0xFFFF
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::tests::temp_dir;

    fn driver(adapter: &str, version: &str) -> Driver {
        Driver {
            adapter: adapter.into(),
            version: version.into(),
        }
    }

    fn nvidia(version: &str) -> Vec<Driver> {
        vec![driver("Test GPU", version)]
    }

    /// The process dies in driver code during a load: the marker is left behind.
    fn crash_during_load(guard: &GpuGuard) {
        std::mem::forget(guard.before_load());
    }

    fn marker(dir: &Path) -> bool {
        dir.join(MARKER_FILE).is_file()
    }

    #[test]
    fn a_load_that_returns_leaves_no_marker() {
        let dir = temp_dir("gpu-ok");
        let guard = GpuGuard::start(Some(dir.clone()), nvidia("1.0"));
        assert!(!guard.keep_off_gpu());
        let pending = guard.before_load();
        let record: Record = read_json(&dir.join(MARKER_FILE)).unwrap();
        assert_eq!(record.drivers, nvidia("1.0"), "the drivers at the time");
        pending.worked(true);
        assert!(!marker(&dir));
        // A load that fails with an error (not a crash) removes it too.
        drop(guard.before_load());
        assert!(!marker(&dir));
        assert!(!dir.join(RECORD_FILE).exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_marker_stays_while_any_call_is_in_driver_code() {
        let dir = temp_dir("gpu-count");
        let guard = GpuGuard::start(Some(dir.clone()), nvidia("1.0"));
        let listing = guard.before_listing();
        let load = guard.before_load();
        assert!(marker(&dir));
        drop(listing);
        assert!(marker(&dir), "the load is still running");
        drop(load);
        assert!(!marker(&dir), "the last one out removes it");
        // Once a load has returned, listing GPUs is not guarded at all.
        let listing = guard.before_listing();
        assert!(!marker(&dir));
        drop(listing);
        // A load still is.
        let load = guard.before_load();
        assert!(marker(&dir));
        drop(load);
        assert!(!marker(&dir));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn listing_gpus_is_guarded_only_while_it_runs() {
        // Settings opened, then the app was ended (Ctrl+C, End task) or crashed elsewhere: that
        // is no GPU crash.
        let dir = temp_dir("gpu-listing");
        let guard = GpuGuard::start(Some(dir.clone()), nvidia("1.0"));
        drop(guard.before_listing());
        assert!(!marker(&dir));
        assert!(!GpuGuard::start(Some(dir.clone()), nvidia("1.0")).keep_off_gpu());
        // Dying while listing is.
        let guard = GpuGuard::start(Some(dir.clone()), nvidia("1.0"));
        std::mem::forget(guard.before_listing());
        assert!(GpuGuard::start(Some(dir.clone()), nvidia("1.0")).keep_off_gpu());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn after_exit_begins_nothing_writes_the_marker() {
        let dir = temp_dir("gpu-exit");
        let guard = GpuGuard::start(Some(dir.clone()), nvidia("1.0"));
        let load = guard.before_load();
        guard.exit();
        assert!(!marker(&dir), "a normal exit is no crash");
        // A load or a listing that starts (or ends) during the exit doesn't bring it back.
        drop(guard.before_load());
        drop(guard.before_listing());
        std::mem::forget(guard.before_load());
        drop(load);
        assert!(!marker(&dir));
        assert!(!GpuGuard::start(Some(dir.clone()), nvidia("1.0")).keep_off_gpu());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_crash_is_recorded_and_the_next_sessions_keep_off_the_gpu() {
        let dir = temp_dir("gpu-crash");
        crash_during_load(&GpuGuard::start(Some(dir.clone()), nvidia("1.0")));

        let second = GpuGuard::start(Some(dir.clone()), nvidia("1.0"));
        assert!(second.keep_off_gpu());
        assert!(!marker(&dir), "turned into the record");
        let record: Record = read_json(&dir.join(RECORD_FILE)).unwrap();
        assert_eq!(record.drivers, nvidia("1.0"));
        let text = std::fs::read_to_string(dir.join(RECORD_FILE)).unwrap();
        assert!(text.contains("1.0") && text.contains("Test GPU"), "{text}");
        // Kept off: no driver code runs, so nothing is armed.
        drop(second.before_listing());
        std::mem::forget(second.before_load());
        assert!(!marker(&dir));

        // And the session after, with the same driver.
        assert!(GpuGuard::start(Some(dir.clone()), nvidia("1.0")).keep_off_gpu());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn try_gpu_again_forgets_the_crash_for_the_next_start() {
        let dir = temp_dir("gpu-again");
        crash_during_load(&GpuGuard::start(Some(dir.clone()), nvidia("1.0")));
        let guard = GpuGuard::start(Some(dir.clone()), nvidia("1.0"));
        guard.forget_crash();
        assert!(!dir.join(RECORD_FILE).exists());
        assert!(!GpuGuard::start(Some(dir.clone()), nvidia("1.0")).keep_off_gpu());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_new_driver_gets_one_try() {
        let dir = temp_dir("gpu-driver");
        crash_during_load(&GpuGuard::start(Some(dir.clone()), nvidia("1.0")));

        // Updated driver: the GPU is tried (guarded), and crashes again: the new version is
        // recorded.
        let updated = GpuGuard::start(Some(dir.clone()), nvidia("2.0"));
        assert!(!updated.keep_off_gpu());
        crash_during_load(&updated);
        let after = GpuGuard::start(Some(dir.clone()), nvidia("2.0"));
        assert!(after.keep_off_gpu(), "no second try with the same driver");
        let record: Record = read_json(&dir.join(RECORD_FILE)).unwrap();
        assert_eq!(record.drivers, nvidia("2.0"));

        // Another update. A CPU load ("force CPU") proves nothing about the GPU: the record
        // stays. A GPU load that works clears it.
        let fixed = GpuGuard::start(Some(dir.clone()), nvidia("3.0"));
        assert!(!fixed.keep_off_gpu());
        fixed.before_load().worked(false);
        assert!(dir.join(RECORD_FILE).exists());
        fixed.before_load().worked(true);
        assert!(!dir.join(RECORD_FILE).exists());
        assert!(!GpuGuard::start(Some(dir.clone()), nvidia("3.0")).keep_off_gpu());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn on_a_laptop_with_two_gpus_either_driver_changing_counts() {
        let laptop = |igpu: &str, dgpu: &str| {
            vec![
                driver("Intel(R) UHD Graphics", igpu),
                driver("NVIDIA GeForce RTX 3060 Laptop GPU", dgpu),
            ]
        };
        let record = Record::new(&laptop("31.0", "560.0"));
        assert!(!record.updated(&laptop("31.0", "560.0")));
        // Listed in another order: no change.
        let mut swapped = laptop("31.0", "560.0");
        swapped.reverse();
        assert!(!record.updated(&swapped));
        assert!(record.updated(&laptop("31.0", "570.0")), "the dGPU driver");
        assert!(record.updated(&laptop("32.0", "560.0")), "the iGPU driver");
        assert!(
            record.updated(&laptop("31.0", "560.0")[..1]),
            "an adapter went"
        );
        assert!(!record.updated(&[]), "unknown now");
        assert!(
            !Record::default().updated(&laptop("31.0", "560.0")),
            "unknown then"
        );
    }

    #[test]
    fn an_older_single_driver_record_still_reads() {
        let dir = temp_dir("gpu-old-record");
        std::fs::write(
            dir.join(RECORD_FILE),
            r#"{"driver":{"adapter":"Test GPU","version":"1.0"}}"#,
        )
        .unwrap();
        let both = vec![driver("Intel GPU", "9.0"), driver("Test GPU", "1.0")];
        assert!(GpuGuard::start(Some(dir.clone()), both).keep_off_gpu());
        let updated = vec![driver("Intel GPU", "9.0"), driver("Test GPU", "2.0")];
        assert!(!GpuGuard::start(Some(dir.clone()), updated).keep_off_gpu());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn unknown_drivers_never_count_as_updated() {
        let dir = temp_dir("gpu-unknown");
        crash_during_load(&GpuGuard::start(Some(dir.clone()), Vec::new()));
        assert!(GpuGuard::start(Some(dir.clone()), nvidia("2.0")).keep_off_gpu());
        assert!(GpuGuard::start(Some(dir.clone()), Vec::new()).keep_off_gpu());

        // No data folder: no guard, nothing written.
        let none = GpuGuard::none();
        drop(none.before_listing());
        drop(none.before_load());
        assert!(!none.keep_off_gpu());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn driver_versions_read_like_windows_shows_them() {
        let v = (32i64 << 48) | (15 << 16) | 6094;
        assert_eq!(version_string(v), "32.0.15.6094");
    }
}
