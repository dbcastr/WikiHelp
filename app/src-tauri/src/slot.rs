//! A service that loads in the background: the speech model takes from half a second to 15 s
//! (or a download) to load, and the wiki database a moment, so the app starts at once and the
//! controller asks each slot whether it is ready yet.
//!
//! A slot made with [`Slot::spawn`] runs its loader on a thread, can report progress while it
//! loads ("Downloading speech model… 45%"), and can run the loader again after a failure
//! ([`Slot::retry`]), e.g. when a download failed because the PC was offline.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;

use tokio::sync::watch;

use crate::controller::panic_message;

/// Where a background load stands.
pub enum Load<T: ?Sized> {
    /// Still loading, with a progress message if the loader gave one.
    Loading(Option<String>),
    Ready(Arc<T>),
    /// Loading failed; the overlay message to show instead.
    Failed(String),
}

impl<T: ?Sized> Clone for Load<T> {
    fn clone(&self) -> Self {
        match self {
            Self::Loading(progress) => Self::Loading(progress.clone()),
            Self::Ready(value) => Self::Ready(Arc::clone(value)),
            Self::Failed(message) => Self::Failed(message.clone()),
        }
    }
}

/// Loads the value for a slot; may report progress through the slot it gets.
type Loader<T> = dyn Fn(&Slot<T>) -> Result<Arc<T>, String> + Send + Sync;

/// Holds a service once its background load finishes. Clones share the same slot. A load ends
/// once: `Loading` becomes `Ready` or `Failed`; only `retry` turns `Failed` back into `Loading`.
pub struct Slot<T: ?Sized> {
    state: Arc<watch::Sender<Load<T>>>,
    /// Thread name and loader, for slots that load themselves (and can retry).
    loader: Option<(&'static str, Arc<Loader<T>>)>,
}

impl<T: ?Sized> Clone for Slot<T> {
    fn clone(&self) -> Self {
        Self {
            state: Arc::clone(&self.state),
            loader: self.loader.clone(),
        }
    }
}

impl<T: ?Sized> Slot<T> {
    /// A slot whose value someone else will `set`.
    pub fn loading() -> Self {
        Self {
            state: Arc::new(watch::Sender::new(Load::Loading(None))),
            loader: None,
        }
    }

    pub fn ready(value: Arc<T>) -> Self {
        let slot = Self::loading();
        slot.set(Ok(value));
        slot
    }

    pub fn failed(message: impl Into<String>) -> Self {
        let slot = Self::loading();
        slot.set(Err(message.into()));
        slot
    }

    /// Ends the load. Ignored unless the slot is loading.
    pub fn set(&self, result: Result<Arc<T>, String>) {
        self.state.send_if_modified(|state| {
            if !matches!(state, Load::Loading(_)) {
                return false;
            }
            *state = match result {
                Ok(value) => Load::Ready(value),
                Err(message) => Load::Failed(message),
            };
            true
        });
    }

    /// Replaces the progress message of a slot that is loading; `None` clears it.
    pub fn set_progress(&self, progress: Option<String>) {
        self.state.send_if_modified(|state| match state {
            Load::Loading(current) if *current != progress => {
                *current = progress;
                true
            }
            _ => false,
        });
    }

    pub fn get(&self) -> Load<T> {
        self.state.borrow().clone()
    }

    /// Waits for the load to end.
    pub async fn wait(&self) -> Result<Arc<T>, String> {
        let mut rx = self.state.subscribe();
        // The sender lives in `self`, so the channel cannot close while we wait.
        let state = match rx.wait_for(|s| !matches!(s, Load::Loading(_))).await {
            Ok(state) => state.clone(),
            Err(_) => Load::Failed("Internal error: a service stopped loading".into()),
        };
        match state {
            Load::Ready(value) => Ok(value),
            Load::Failed(message) => Err(message),
            Load::Loading(_) => Err("Internal error: a service is still loading".into()),
        }
    }
}

impl<T: ?Sized + Send + Sync + 'static> Slot<T> {
    /// A slot filled by `load`, run now on a thread called `name`. A panic is a failed load.
    pub fn spawn(
        name: &'static str,
        load: impl Fn(&Slot<T>) -> Result<Arc<T>, String> + Send + Sync + 'static,
    ) -> Self {
        let slot = Self {
            loader: Some((name, Arc::new(load))),
            ..Self::loading()
        };
        slot.start();
        slot
    }

    /// After a failed load, runs the loader again; the slot is `Loading` meanwhile. Returns
    /// `true` if a retry started (not for a slot without a loader, or one not failed).
    pub fn retry(&self) -> bool {
        if self.loader.is_none() {
            return false;
        }
        let restarted = self.state.send_if_modified(|state| {
            if !matches!(state, Load::Failed(_)) {
                return false;
            }
            *state = Load::Loading(None);
            true
        });
        if restarted {
            if let Some((name, _)) = &self.loader {
                eprintln!("{name}: trying again");
            }
            self.start();
        }
        restarted
    }

    fn start(&self) {
        let Some((name, load)) = self.loader.clone() else {
            return;
        };
        let slot = self.clone();
        let spawned = std::thread::Builder::new()
            .name(name.into())
            .spawn(move || {
                let result = catch_unwind(AssertUnwindSafe(|| load(&slot))).unwrap_or_else(|p| {
                    Err(format!(
                        "Internal error while loading: {}",
                        panic_message(p.as_ref())
                    ))
                });
                if let Err(message) = &result {
                    eprintln!("{name}: {message}");
                }
                slot.set(result);
            });
        if let Err(e) = spawned {
            self.set(Err(format!("Internal error: could not start loading: {e}")));
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use super::*;

    #[tokio::test]
    async fn waits_for_the_load_and_is_set_once() {
        let slot: Slot<str> = Slot::loading();
        assert!(matches!(slot.get(), Load::Loading(None)));
        let waiter = tokio::spawn({
            let slot = slot.clone();
            async move { slot.wait().await }
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!waiter.is_finished());
        slot.set(Ok(Arc::from("model")));
        assert_eq!(waiter.await.unwrap().as_deref(), Ok("model"));

        slot.set(Err("too late".into()));
        assert!(matches!(slot.get(), Load::Ready(v) if &*v == "model"));
        // Without a loader there is nothing to retry.
        assert!(!Slot::<str>::failed("x").retry());
    }

    #[tokio::test]
    async fn failed_and_ready_slots_answer_at_once() {
        let failed: Slot<str> = Slot::failed("Wiki database not found: x");
        assert_eq!(
            failed.wait().await,
            Err("Wiki database not found: x".to_string())
        );
        let ready: Slot<str> = Slot::ready(Arc::from("ok"));
        assert_eq!(ready.wait().await.as_deref(), Ok("ok"));
    }

    #[test]
    fn progress_only_while_loading() {
        let slot: Slot<str> = Slot::loading();
        slot.set_progress(Some("Downloading speech model… 45%".into()));
        assert!(
            matches!(slot.get(), Load::Loading(Some(p)) if p == "Downloading speech model… 45%")
        );
        slot.set_progress(None);
        assert!(matches!(slot.get(), Load::Loading(None)));
        slot.set(Ok(Arc::from("model")));
        slot.set_progress(Some("late".into()));
        assert!(matches!(slot.get(), Load::Ready(_)));
    }

    #[tokio::test]
    async fn a_failed_load_is_retried_on_request() {
        // Fails the first time (e.g. offline), works the second.
        let attempts = Arc::new(AtomicUsize::new(0));
        let slot: Slot<str> = Slot::spawn("test-load", {
            let attempts = Arc::clone(&attempts);
            move |slot: &Slot<str>| {
                slot.set_progress(Some("working".into()));
                match attempts.fetch_add(1, Ordering::SeqCst) {
                    0 => Err("offline".into()),
                    _ => Ok(Arc::from("model")),
                }
            }
        });
        assert_eq!(slot.wait().await, Err("offline".to_string()));
        assert!(slot.retry());
        assert!(!slot.retry(), "already retrying");
        assert_eq!(slot.wait().await.as_deref(), Ok("model"));
        assert!(!slot.retry(), "nothing to retry once ready");
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn a_panicking_loader_is_a_failed_load() {
        let slot: Slot<str> = Slot::spawn("test-panic", |_: &Slot<str>| panic!("boom"));
        assert_eq!(
            slot.wait().await,
            Err("Internal error while loading: boom".to_string())
        );
    }
}
