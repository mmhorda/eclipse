use std::path::PathBuf;

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("config error: {0}")]
    Config(String),
    #[error("failed to read {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("failed to parse {path}: {message}")]
    Parse { path: PathBuf, message: String },
    #[error("provider error: {0}")]
    Provider(String),
    #[error("session error: {0}")]
    Session(String),
    #[error("agent stopped after {0} iterations without a final answer")]
    MaxIterations(usize),
    #[error("cancelled")]
    Cancelled,
    /// A hook ended the run. Distinct from cancellation because nobody pressed anything: the
    /// reason is the point, and a caller that retries a cancelled run should not retry this.
    #[error("stopped by a hook: {0}")]
    Stopped(String),
}

/// A database failure is a failure to store a session — the one thing the caller was
/// trying to do — so it reports as a session error rather than a new variant callers would
/// have to match on.
impl From<rusqlite::Error> for Error {
    fn from(e: rusqlite::Error) -> Self {
        Error::Session(e.to_string())
    }
}

impl Error {
    pub fn io(path: impl Into<PathBuf>, source: std::io::Error) -> Self {
        Error::Io {
            path: path.into(),
            source,
        }
    }
}
