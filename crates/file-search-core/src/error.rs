use std::path::PathBuf;

/// Errors returned by scanners, watchers and the index store.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("file watcher: {0}")]
    Notify(#[from] notify::Error),
    #[error("invalid index file: {0}")]
    Format(String),
    #[error("invalid query: {0}")]
    Query(#[from] regex::Error),
    #[error("{0}")]
    Unsupported(String),
}

impl Error {
    pub(crate) fn io(path: impl Into<PathBuf>, source: std::io::Error) -> Self {
        Error::Io {
            path: path.into(),
            source,
        }
    }
}

pub type Result<T, E = Error> = std::result::Result<T, E>;
