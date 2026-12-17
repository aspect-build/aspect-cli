//! Object storage behind a small trait: a local directory for tests and
//! object_store-backed S3 and GCS for runners. [`LifecycleStore`] adds what
//! the archiver needs to retire archives.

use std::future::Future;
use std::io;
use std::pin::Pin;

use bytes::Bytes;
use futures_util::{Stream, StreamExt};
use tokio::sync::mpsc;

use crate::Result;

mod cloud;
pub mod lifecycle;
mod local;

pub use cloud::CloudStore;
pub use lifecycle::LifecycleStore;
pub use local::LocalStore;

pub type ByteStream = Pin<Box<dyn Stream<Item = Result<Bytes>> + Send>>;

/// The most the restore reads of a pointer or other one-line object.
pub const MAX_SMALL_OBJECT: u64 = 64 << 10;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ObjectInfo {
    pub key: String,
    pub size: u64,
}

/// Keys are `/`-separated and relative to the store's bucket and prefix.
pub trait Store: Send + Sync + 'static {
    /// Reads a whole object; `None` when it does not exist.
    fn get(&self, key: &str) -> impl Future<Output = Result<Option<Bytes>>> + Send;

    /// Streams an object; a missing object is [`crate::Error::NotFound`].
    fn get_stream(&self, key: &str) -> impl Future<Output = Result<ByteStream>> + Send;

    /// Reads a whole object of at most `limit` bytes; `None` when it does not
    /// exist, [`crate::Error::Invalid`] when it is larger. Bucket objects are
    /// written by CI jobs, so the restore reads none of them unbounded.
    fn get_at_most(
        &self,
        key: &str,
        limit: u64,
    ) -> impl Future<Output = Result<Option<Bytes>>> + Send {
        async move {
            let mut stream = match self.get_stream(key).await {
                Ok(stream) => stream,
                Err(crate::Error::NotFound { .. }) => return Ok(None),
                Err(e) => return Err(e),
            };
            let mut data = Vec::new();
            while let Some(chunk) = stream.next().await {
                let chunk = chunk?;
                if (data.len() + chunk.len()) as u64 > limit {
                    return Err(crate::Error::Invalid(format!(
                        "{key} is larger than {limit} bytes"
                    )));
                }
                data.extend_from_slice(&chunk);
            }
            Ok(Some(data.into()))
        }
    }

    /// Lists every object whose key starts with `prefix`.
    fn list(&self, prefix: &str) -> impl Future<Output = Result<Vec<ObjectInfo>>> + Send;

    fn put(&self, key: &str, data: Bytes) -> impl Future<Output = Result<()>> + Send;

    /// Uploads the chunks received until the channel closes, then completes
    /// the object. An `Err` chunk abandons the upload and is returned.
    fn put_stream(
        &self,
        key: &str,
        chunks: mpsc::Receiver<io::Result<Bytes>>,
    ) -> impl Future<Output = Result<()>> + Send;
}
