//! File names and locations. Nothing is hard-coded to one machine: the installed app keeps its
//! files in the per-user data folder; during development they live in the workspace `data/`
//! folder (gitignored).
//!
//! Development layout (paths relative to the workspace root):
//! - `data/wiki.db`    — full database, `cargo run -p ingest -- <zim>`
//! - `data/fixture.db` — small test database, `cargo run -p ingest -- --fixture`
//! - `data/models/`    — downloaded Whisper models

use std::path::PathBuf;

pub const APP_NAME: &str = "WikiHelp";
pub const SETTINGS_FILE: &str = "settings.json";
pub const DB_FILE: &str = "wiki.db";
pub const FIXTURE_DB_FILE: &str = "fixture.db";
pub const MODELS_DIR: &str = "models";
/// Workspace-relative folder for development data.
pub const DEV_DATA_DIR: &str = "data";

/// Per-user data folder of the installed app, e.g. `%APPDATA%\WikiHelp\data` on Windows.
pub fn app_data_dir() -> Option<PathBuf> {
    directories::ProjectDirs::from("", "", APP_NAME).map(|d| d.data_dir().to_path_buf())
}

/// Per-user config folder, where `settings.json` lives.
pub fn app_config_dir() -> Option<PathBuf> {
    directories::ProjectDirs::from("", "", APP_NAME).map(|d| d.config_dir().to_path_buf())
}
