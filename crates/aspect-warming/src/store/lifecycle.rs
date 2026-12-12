//! The bucket operations the archiver needs beyond [`Store`]: handing
//! objects to the warming bucket's lifecycle rule, and listing objects with
//! the timestamps that rule ages them by.
//!
//! The lifecycle rules live with the bucket in the Workflows Terraform. On
//! S3 they delete objects under `archives/` tagged `DeleteMark=1`; on GCS,
//! objects under `archives/` whose name ends in [`DELETE_MARK_SUFFIX`].

use std::future::Future;
use std::time::SystemTime;

use futures_util::{StreamExt, TryStreamExt};

use super::{LocalStore, ObjectInfo, Store};
use crate::{Error, Result};

/// The suffix a GCS lifecycle rule deletes, appended by renaming.
pub const DELETE_MARK_SUFFIX: &str = "-DeleteMark";
/// The S3 object tag a lifecycle rule deletes, with its value.
pub const DELETE_MARK_TAG: (&str, &str) = ("DeleteMark", "1");

/// How a store marks an object for deletion, which decides both what a
/// marked object looks like in a listing and whether marking moves its
/// last-modified time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MarkStyle {
    /// An object tag; the key and last-modified time stay as written.
    Tag,
    /// A copy to `<key>-DeleteMark`, whose last-modified time is the mark.
    Rename,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModifiedObject {
    pub info: ObjectInfo,
    pub last_modified: SystemTime,
}

pub trait LifecycleStore: Store {
    fn mark_style(&self) -> MarkStyle;

    /// Lists every object whose key starts with `prefix`, with the time it
    /// was last written.
    fn list_modified(
        &self,
        prefix: &str,
    ) -> impl Future<Output = Result<Vec<ModifiedObject>>> + Send;

    /// Marks one object for the lifecycle rule to delete.
    fn mark_for_deletion(&self, key: &str) -> impl Future<Output = Result<()>> + Send;
}

/// Objects marked at once; each mark is a request of its own.
const MARK_CONCURRENCY: usize = 16;

/// What [`mark_prefix`] did.
#[derive(Debug, Default)]
pub struct Marked {
    pub marked: usize,
    /// The first failure and how many objects failed.
    pub failed: Option<(Error, usize)>,
}

/// Marks every object under `prefix` for deletion, as `archive.sh`'s
/// `mark_entries_for_deletion` does: on S3 every object is (re)tagged; with
/// renames, objects already marked are left alone. A failure to mark one
/// object does not stop the others.
pub async fn mark_prefix<S: LifecycleStore>(store: &S, prefix: &str) -> Result<Marked> {
    let style = store.mark_style();
    let keys: Vec<String> = store
        .list(prefix)
        .await?
        .into_iter()
        .map(|object| object.key)
        .filter(|key| style == MarkStyle::Tag || !key.ends_with(DELETE_MARK_SUFFIX))
        .collect();
    let results: Vec<Result<()>> = futures_util::stream::iter(&keys)
        .map(|key| store.mark_for_deletion(key))
        .buffer_unordered(MARK_CONCURRENCY)
        .collect()
        .await;
    let mut marked = Marked::default();
    for result in results {
        match (result, &mut marked.failed) {
            (Ok(()), _) => marked.marked += 1,
            (Err(e), None) => marked.failed = Some((e, 1)),
            (Err(_), Some((_, count))) => *count += 1,
        }
    }
    Ok(marked)
}

/// A rename, so tests see what GCS shows; the file's mtime is the mark.
impl LifecycleStore for LocalStore {
    fn mark_style(&self) -> MarkStyle {
        MarkStyle::Rename
    }

    async fn list_modified(&self, prefix: &str) -> Result<Vec<ModifiedObject>> {
        let objects = self.list(prefix).await?;
        futures_util::stream::iter(objects)
            .then(|info| async move {
                let metadata = tokio::fs::metadata(self.path(&info.key))
                    .await
                    .map_err(|e| Error::storage(&info.key, e))?;
                let last_modified = metadata
                    .modified()
                    .map_err(|e| Error::storage(&info.key, e))?;
                Ok(ModifiedObject {
                    info,
                    last_modified,
                })
            })
            .try_collect()
            .await
    }

    async fn mark_for_deletion(&self, key: &str) -> Result<()> {
        let from = self.path(key);
        let to = self.path(&format!("{key}{DELETE_MARK_SUFFIX}"));
        tokio::fs::rename(&from, &to)
            .await
            .map_err(|e| Error::storage(key, e))?;
        let file = std::fs::File::options()
            .write(true)
            .open(&to)
            .map_err(|e| Error::storage(key, e))?;
        file.set_modified(SystemTime::now())
            .map_err(|e| Error::storage(key, e))
    }
}
