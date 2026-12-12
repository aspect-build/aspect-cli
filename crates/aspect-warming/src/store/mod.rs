//! Object storage behind a small trait: a local directory for tests and
//! object_store-backed S3 and GCS for runners. [`LifecycleStore`] (feature
//! `archive`) adds what the archiver needs to retire archives.

use std::future::Future;
use std::io;
use std::pin::Pin;

use bytes::Bytes;
use futures_util::Stream;
use tokio::sync::mpsc;

use crate::Result;

mod cloud;
#[cfg(feature = "archive")]
pub mod lifecycle;
mod local;

pub use cloud::CloudStore;
#[cfg(feature = "archive")]
pub use lifecycle::LifecycleStore;
pub use local::LocalStore;

pub type ByteStream = Pin<Box<dyn Stream<Item = Result<Bytes>> + Send>>;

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
