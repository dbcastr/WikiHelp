//! The build's internal error, turned into `wikihelp_core::Error` at the public API.

use wiki::ZimError;

#[derive(Debug, thiserror::Error)]
pub(crate) enum BuildError {
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Zim(#[from] ZimError),
    #[error(transparent)]
    Db(#[from] rusqlite::Error),
    #[error("cancelled")]
    Cancelled,
    /// A message for the user, shown as is.
    #[error("{0}")]
    Other(String),
}

pub(crate) type Result<T, E = BuildError> = std::result::Result<T, E>;

impl From<BuildError> for wikihelp_core::Error {
    fn from(e: BuildError) -> Self {
        use wikihelp_core::Error;
        match e {
            BuildError::Io(e) | BuildError::Zim(ZimError::Io(e)) => Error::Io(e),
            // The file opened as the Terraria wiki, so a structure that does not read is damage.
            BuildError::Zim(e) => Error::Other(format!("The wiki file is damaged ({e}).")),
            BuildError::Db(e) => Error::Database(e.to_string()),
            BuildError::Cancelled => Error::Cancelled,
            BuildError::Other(m) => Error::Other(m),
        }
    }
}

/// An I/O error with what was being done, keeping its kind.
pub(crate) fn io_context(e: std::io::Error, what: impl std::fmt::Display) -> BuildError {
    BuildError::Io(std::io::Error::new(e.kind(), format!("{what}: {e}")))
}
