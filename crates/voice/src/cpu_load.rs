//! How busy the PC's CPUs are, to choose how many threads a CPU transcription uses.
//!
//! ggml's CPU threads wait for each other by spinning. When they and other programs together
//! want more logical CPUs than the PC has, each step waits for a thread the system has put
//! aside: on a 12-thread PC with every logical CPU busy, a 1 s decode took 44–82 s on 8 threads
//! but 11–17 s on 1 or 2. So each CPU decode uses at most the idle logical CPUs minus one
//! ([`threads_for_load`]).
//!
//! The load is measured over the 50 ms or so just before the decode, so a load that changed
//! while the talk key was held doesn't mislead it. [`mark`] is called when recording stops
//! (`MicRecorder::stop`, on key-up); the decode measures from there, topped up to 50 ms, so the
//! stop, the speech checks and the measurement overlap. Without a mark from the last second (a
//! clip that `MicRecorder` didn't just record) it measures for 50 ms on its own.

use std::ffi::c_int;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

/// Shortest window for a reading: the system counts CPU time in clock ticks of about 15.6 ms.
const MIN_WINDOW: Duration = Duration::from_millis(50);

/// A mark older than this is not "just before the decode"; a fresh reading is taken instead.
const MAX_MARK_AGE: Duration = Duration::from_secs(1);

/// When the last recording stopped, and the CPU times then.
static MARK: Mutex<Option<Mark>> = Mutex::new(None);

type Mark = (Instant, Times);

/// System-wide CPU time so far, in 100 ns units, summed over all logical CPUs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Times {
    idle: u64,
    total: u64,
}

/// Notes the CPU times now: a recording stopped, and the next CPU decode measures from here.
pub(crate) fn mark() {
    if let Some(times) = system_times() {
        *MARK.lock().unwrap_or_else(PoisonError::into_inner) = Some((Instant::now(), times));
    }
}

/// The share of CPU time that was idle since the last [`mark`] (used up by this call; topped
/// up to 50 ms), or over the next 50 ms without a mark from the last second. `None` only where
/// the CPU times can't be read at all.
pub(crate) fn idle_fraction() -> Option<f64> {
    let mark = MARK.lock().unwrap_or_else(PoisonError::into_inner).take();
    idle_fraction_from(mark)
}

/// [`idle_fraction`] from a given mark.
fn idle_fraction_from(mark: Option<Mark>) -> Option<f64> {
    let (start, from) = match usable(mark, Instant::now()) {
        Some(mark) => mark,
        None => (Instant::now(), system_times()?),
    };
    std::thread::sleep(rest_of_window(start, Instant::now()));
    Some(idle_between(from, system_times()?))
}

/// How much longer to measure, at `now`, for a window that started at `start`.
fn rest_of_window(start: Instant, now: Instant) -> Duration {
    MIN_WINDOW.saturating_sub(now.saturating_duration_since(start))
}

/// `mark` if it is recent enough at `now` to measure from.
fn usable(mark: Option<Mark>, now: Instant) -> Option<Mark> {
    mark.filter(|(at, _)| now.saturating_duration_since(*at) <= MAX_MARK_AGE)
}

/// The share of CPU time that was idle between two readings. A reading that didn't advance or
/// went backwards counts as busy (0.0), the end with the fewest threads.
fn idle_between(from: Times, to: Times) -> f64 {
    match (
        to.total.checked_sub(from.total),
        to.idle.checked_sub(from.idle),
    ) {
        (Some(total), Some(idle)) if total > 0 => (idle as f64 / total as f64).clamp(0.0, 1.0),
        _ => 0.0,
    }
}

/// Threads for a CPU decode when `idle_fraction` of the PC's `logical_cpus` is idle: the idle
/// logical CPUs (rounded) minus one, at least 1 and at most `cap`.
pub(crate) fn threads_for_load(cap: c_int, logical_cpus: usize, idle_fraction: f64) -> c_int {
    let idle_fraction = if idle_fraction.is_finite() {
        idle_fraction.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let idle_cpus = (idle_fraction * logical_cpus as f64).round() as usize;
    c_int::try_from(idle_cpus.saturating_sub(1))
        .unwrap_or(c_int::MAX)
        .clamp(1, cap.max(1))
}

#[cfg(windows)]
fn system_times() -> Option<Times> {
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::Threading::GetSystemTimes;

    let zero = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    let (mut idle, mut kernel, mut user) = (zero, zero, zero);
    // SAFETY: three valid out-pointers.
    if unsafe { GetSystemTimes(&mut idle, &mut kernel, &mut user) } == 0 {
        return None;
    }
    let ticks = |t: FILETIME| (u64::from(t.dwHighDateTime) << 32) | u64::from(t.dwLowDateTime);
    // Kernel time includes idle time.
    Some(Times {
        idle: ticks(idle),
        total: ticks(kernel) + ticks(user),
    })
}

#[cfg(not(windows))]
fn system_times() -> Option<Times> {
    None
}

/// `true` if a mark was set at or after `since` and not used yet (recorder tests).
#[cfg(test)]
pub(crate) fn marked_since(since: Instant) -> bool {
    MARK.lock()
        .unwrap_or_else(PoisonError::into_inner)
        .is_some_and(|(at, _)| at >= since)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn threads_follow_the_idle_cpus() {
        // 12 logical CPUs, cap 8 (the default there).
        assert_eq!(threads_for_load(8, 12, 1.0), 8, "idle PC: the cap");
        assert_eq!(threads_for_load(8, 12, 9.0 / 12.0), 8);
        assert_eq!(threads_for_load(8, 12, 8.0 / 12.0), 7, "4 CPUs busy");
        assert_eq!(threads_for_load(8, 12, 0.5), 5, "6 CPUs busy");
        assert_eq!(threads_for_load(8, 12, 2.0 / 12.0), 1);
        assert_eq!(threads_for_load(8, 12, 0.0), 1, "every CPU busy: still 1");
        // Rounded to whole CPUs: 5.6 idle counts as 6.
        assert_eq!(threads_for_load(8, 12, 5.6 / 12.0), 5);
        assert_eq!(threads_for_load(8, 12, 5.4 / 12.0), 4);
        // A smaller cap (fewer CPUs, or with_threads) always wins.
        assert_eq!(threads_for_load(6, 8, 1.0), 6);
        assert_eq!(threads_for_load(2, 12, 1.0), 2);
        assert_eq!(threads_for_load(1, 1, 1.0), 1);
        // Nonsense readings fall back to the safe end.
        assert_eq!(threads_for_load(8, 12, f64::NAN), 1);
        assert_eq!(threads_for_load(8, 12, -1.0), 1);
        assert_eq!(threads_for_load(8, 12, 3.0), 8);
        assert_eq!(threads_for_load(0, 12, 1.0), 1);
    }

    #[test]
    fn idle_share_between_readings() {
        let at = |idle, total| Times { idle, total };
        assert_eq!(idle_between(at(0, 0), at(300, 1_200)), 0.25);
        assert_eq!(idle_between(at(0, 0), at(2_000, 1_000)), 1.0);
        // Readings that make no sense count as busy: the fewest threads.
        assert_eq!(
            idle_between(at(100, 100), at(100, 100)),
            0.0,
            "no time passed"
        );
        assert_eq!(
            idle_between(at(500, 500), at(100, 100)),
            0.0,
            "went backwards"
        );
        assert_eq!(
            idle_between(at(500, 0), at(100, 1_000)),
            0.0,
            "idle went backwards"
        );
    }

    #[test]
    fn only_a_mark_from_the_last_second_is_used() {
        let now = Instant::now();
        let times = Times { idle: 1, total: 2 };
        let fresh = (now - Duration::from_millis(10), times);
        assert_eq!(usable(Some(fresh), now), Some(fresh));
        let edge = (now - MAX_MARK_AGE, times);
        assert_eq!(usable(Some(edge), now), Some(edge));
        let stale = (now - Duration::from_secs(5), times);
        assert_eq!(usable(Some(stale), now), None, "a recording from long ago");
        assert_eq!(usable(None, now), None);
    }

    #[test]
    fn a_short_window_is_topped_up_to_50_ms() {
        let start = Instant::now();
        let ms = Duration::from_millis;
        assert_eq!(rest_of_window(start, start), MIN_WINDOW, "no mark: 50 ms");
        assert_eq!(rest_of_window(start, start + ms(10)), ms(40));
        assert_eq!(rest_of_window(start, start + ms(50)), Duration::ZERO);
        assert_eq!(rest_of_window(start, start + ms(800)), Duration::ZERO);
    }

    #[cfg(windows)]
    #[test]
    fn reads_the_load() {
        let started = Instant::now();
        let idle = idle_fraction_from(None).expect("a reading without a mark");
        assert!((0.0..=1.0).contains(&idle), "{idle}");
        assert!(started.elapsed() >= MIN_WINDOW);
        let mark = (Instant::now(), system_times().unwrap());
        let idle = idle_fraction_from(Some(mark)).expect("a reading from a mark");
        assert!((0.0..=1.0).contains(&idle), "{idle}");
    }
}
