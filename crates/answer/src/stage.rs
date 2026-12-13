//! The player's saved game stage, persisted as a small JSON file whose path the app chooses.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use wikihelp_core::{Error, Result, Stage};

/// Saved stage, kept in memory and in a JSON file (`{"label": "..."}`).
pub struct StageStore {
    path: PathBuf,
    current: Mutex<Option<Stage>>,
}

impl StageStore {
    /// Loads the stage from `path`. A missing file means no stage. So does a file that cannot
    /// be read or is not a saved stage (garbage, not UTF-8, not the expected JSON): it is moved
    /// aside to `<name>.bad`, one warning is printed, and the answerer starts without a stage
    /// rather than failing to load.
    ///
    /// Fails only when the path can never hold the stage: it is a folder, or its folder does
    /// not exist and cannot be created.
    pub fn open(path: impl Into<PathBuf>) -> Result<Self> {
        let path = path.into();
        if path.is_dir() {
            return Err(Error::Settings(format!(
                "the stage file {} is a folder",
                path.display()
            )));
        }
        if let Some(dir) = path.parent()
            && !dir.as_os_str().is_empty()
        {
            std::fs::create_dir_all(dir).map_err(|e| {
                Error::Settings(format!(
                    "cannot create the folder for the stage file {}: {e}",
                    path.display()
                ))
            })?;
        }
        let current = match std::fs::read(&path) {
            Ok(bytes) => match serde_json::from_slice::<Stage>(&bytes) {
                Ok(stage) => Some(stage).filter(|s| !s.label.trim().is_empty()),
                Err(e) => {
                    set_aside(&path, &format!("it is not a saved stage ({e})"));
                    None
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => {
                set_aside(&path, &format!("it cannot be read ({e})"));
                None
            }
        };
        Ok(Self {
            path,
            current: Mutex::new(current),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn get(&self) -> Option<Stage> {
        self.current.lock().map(|s| s.clone()).unwrap_or(None)
    }

    /// Replaces the stage and writes it to disk; `None` (or an empty label) deletes the file.
    /// The in-memory stage changes even if the write fails.
    pub fn set(&self, stage: Option<Stage>) -> Result<()> {
        let stage = stage
            .map(|s| Stage {
                label: s.label.trim().to_owned(),
            })
            .filter(|s| !s.label.is_empty());
        if let Ok(mut current) = self.current.lock() {
            current.clone_from(&stage);
        }
        match stage {
            Some(stage) => {
                if let Some(dir) = self.path.parent()
                    && !dir.as_os_str().is_empty()
                {
                    std::fs::create_dir_all(dir)?;
                }
                let json = serde_json::to_string_pretty(&stage)
                    .map_err(|e| Error::Settings(e.to_string()))?;
                let tmp = self.path.with_extension("json.tmp");
                std::fs::write(&tmp, json)?;
                std::fs::rename(&tmp, &self.path)?;
            }
            None => match std::fs::remove_file(&self.path) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            },
        }
        Ok(())
    }
}

/// Where a bad stage file is kept: `stage.json` -> `stage.json.bad`.
pub(crate) fn bad_path(path: &Path) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".bad");
    path.with_file_name(name)
}

/// Moves a bad stage file aside so the next save does not silently overwrite it, and says so
/// once on stderr.
fn set_aside(path: &Path, why: &str) {
    let bad = bad_path(path);
    match std::fs::rename(path, &bad) {
        Ok(()) => eprintln!(
            "stage: ignoring {}: {why}; starting with no saved stage (the file was moved to {})",
            path.display(),
            bad.display()
        ),
        Err(e) => eprintln!(
            "stage: ignoring {}: {why}; starting with no saved stage (could not move it aside: {e})",
            path.display()
        ),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A fresh, empty folder under the system temp dir for one test.
    pub(crate) fn temp_dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("wikihelp-answer-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn saves_loads_and_resets() {
        let dir = temp_dir("stage");
        let path = dir.join("sub").join("stage.json");
        let store = StageStore::open(&path).unwrap();
        assert_eq!(store.get(), None);

        let stage = Stage {
            label: "Pre-Hardmode, post-Skeletron".into(),
        };
        store.set(Some(stage.clone())).unwrap();
        assert_eq!(store.get(), Some(stage.clone()));
        assert_eq!(StageStore::open(&path).unwrap().get(), Some(stage));

        store.set(None).unwrap();
        assert_eq!(store.get(), None);
        assert!(!path.exists());
        assert_eq!(StageStore::open(&path).unwrap().get(), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A garbage stage file (not UTF-8, or not the expected JSON) means no stage: the store
    /// opens, the file is kept aside as stage.json.bad, and saving works again.
    #[test]
    fn garbage_file_means_no_stage_and_is_kept_aside() {
        let garbage: [&[u8]; 3] = [
            &[0xff, 0xfe, 0x00, 0x9c, 0x80, 0xc3, 0x28, 0x01, 0x02],
            b"not json",
            br#"{"stage": 42}"#,
        ];
        for (i, bytes) in garbage.into_iter().enumerate() {
            let dir = temp_dir(&format!("stage-bad-{i}"));
            let path = dir.join("stage.json");
            std::fs::write(&path, bytes).unwrap();

            let store = StageStore::open(&path).unwrap();
            assert_eq!(store.get(), None);
            assert!(!path.exists());
            assert_eq!(std::fs::read(bad_path(&path)).unwrap(), bytes);

            let stage = Stage {
                label: "Hardmode".into(),
            };
            store.set(Some(stage.clone())).unwrap();
            assert_eq!(StageStore::open(&path).unwrap().get(), Some(stage));
            std::fs::remove_dir_all(&dir).unwrap();
        }
    }

    /// Only a path that can never hold the stage is an error.
    #[test]
    fn unusable_path_is_an_error() {
        let dir = temp_dir("stage-unusable");
        // The stage path is a folder.
        let folder = dir.join("stage.json");
        std::fs::create_dir_all(&folder).unwrap();
        assert!(matches!(StageStore::open(&folder), Err(Error::Settings(_))));
        // Its parent "folder" is a file, so the folder cannot be created.
        let blocker = dir.join("blocker");
        std::fs::write(&blocker, "x").unwrap();
        assert!(matches!(
            StageStore::open(blocker.join("stage.json")),
            Err(Error::Settings(_))
        ));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
