/// One error type shared across crates, so the app can show a sensible message for any failure.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// A network request could not be sent (no connection, DNS failure, timeout).
    /// The overlay reports this as "offline"; there is no local fallback.
    #[error("offline: {0}")]
    Offline(String),

    /// An API key is not configured. Holds the service name, e.g. "Claude" or "OpenAI".
    #[error("no {0} API key is set")]
    MissingKey(&'static str),

    /// The remote API answered with an error status.
    #[error("{service} API error {status}: {message}")]
    Api {
        service: &'static str,
        status: u16,
        message: String,
    },

    /// The wiki database is missing, unreadable or has the wrong schema version.
    #[error("database: {0}")]
    Database(String),

    /// Microphone, playback or transcription failure.
    #[error("audio: {0}")]
    Audio(String),

    /// Settings could not be read or written.
    #[error("settings: {0}")]
    Settings(String),

    /// The operation was stopped on purpose (dismissed, superseded by a new question).
    #[error("cancelled")]
    Cancelled,

    #[error(transparent)]
    Io(#[from] std::io::Error),

    #[error("{0}")]
    Other(String),
}

pub type Result<T, E = Error> = std::result::Result<T, E>;
