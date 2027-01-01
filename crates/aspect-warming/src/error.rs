use std::io;
use std::path::{Path, PathBuf};

pub type Result<T, E = Error> = std::result::Result<T, E>;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{op} {}: {source}", path.display())]
    Fs {
        op: &'static str,
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("{key}: {message}")]
    Storage { key: String, message: String },
    #[error("{key}: object not found")]
    NotFound { key: String },
    #[error("{key}: expected {algorithm} {expected}, got {actual}")]
    Digest {
        key: String,
        algorithm: &'static str,
        expected: String,
        actual: String,
    },
    /// The archive fails a check made before any cache is touched.
    #[error("archive rejected: {0}")]
    Rejected(String),
    #[error("{0}")]
    Invalid(String),
    /// Another task of the same operation failed first.
    #[error("cancelled after another task failed")]
    Cancelled,
}

impl Error {
    pub(crate) fn fs(op: &'static str, path: &Path) -> impl FnOnce(io::Error) -> Error {
        let path = path.to_path_buf();
        move |source| Error::Fs { op, path, source }
    }

    pub(crate) fn storage(key: &str, err: impl std::fmt::Display) -> Error {
        Error::Storage {
            key: key.to_string(),
            message: err.to_string(),
        }
    }

    /// Chooses which of two errors from one operation to report: anything is
    /// more useful than [`Error::Cancelled`].
    pub(crate) fn prefer(first: Option<Error>, next: Error) -> Error {
        match first {
            Some(Error::Cancelled) | None => next,
            Some(first) => first,
        }
    }
}
