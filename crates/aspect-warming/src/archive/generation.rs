//! Publishes an archive as the bucket's current generation and retires the
//! generation that falls out of reach, in the order `archive.sh` does, so
//! runners restoring with either format and the bucket's lifecycle rules see
//! the same bucket:
//!
//! 1. Archive the warming paths under `archives/warming-<version>/`. If that
//!    fails, mark what was uploaded for deletion (nothing points at it) and
//!    stop.
//! 2. Mark the generation `cache-pointer.prev` names for deletion, unless
//!    `cache-pointer` names it too.
//! 3. Copy `cache-pointer` to `cache-pointer.prev`, when it exists.
//! 4. Point `cache-pointer` at the new version.
//! 5. Upload `large_files_manifest.txt` into the new archive.
//!
//! A failure in steps 2 to 5 stops there and leaves the new archive
//! unmarked, as `archive.sh` does.

use std::sync::Arc;

use bytes::Bytes;

use super::large_files::{LARGE_FILES_MANIFEST, large_files_manifest};
use super::{ArchiveOptions, ArchiveReport, archive};
use crate::layout::{
    CACHE_POINTER, CACHE_POINTER_PREV, WarmingLayout, archive_prefix, parse_version,
};
use crate::restore::blocking;
use crate::store::LifecycleStore;
use crate::store::lifecycle::mark_prefix;
use crate::{Error, Result};

/// A published generation.
#[derive(Clone, Debug)]
pub struct Generation {
    pub report: ArchiveReport,
    pub rotation: Rotation,
}

/// What advancing the pointers moved.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Rotation {
    /// The version `cache-pointer` named, now in `cache-pointer.prev`.
    pub outgoing: Option<String>,
    /// The version `cache-pointer.prev` named, now marked for deletion.
    pub retired: Option<String>,
}

/// Archives `layout` as `version` and publishes it (see the module docs).
/// `log` receives one line per step.
pub async fn archive_generation<S: LifecycleStore>(
    store: &Arc<S>,
    layout: &WarmingLayout,
    version: &str,
    options: &ArchiveOptions,
    log: &(dyn Fn(String) + Sync),
) -> Result<Generation> {
    let prefix = archive_prefix(version);
    let report = match archive(store, layout, version, options).await {
        Ok(report) => report,
        Err(e) => {
            log(format!("The archive failed: {e}"));
            match mark_prefix(store.as_ref(), &prefix).await {
                Ok(marked) => {
                    log(format!(
                        "Marked {} uploaded object(s) of {prefix} for deletion",
                        marked.marked
                    ));
                    if let Some((error, count)) = marked.failed {
                        log(format!(
                            "Could not mark {count} object(s) of {prefix} for deletion: {error}"
                        ));
                    }
                }
                Err(error) => log(format!(
                    "Could not mark failed archive {prefix} for deletion: {error}"
                )),
            }
            return Err(e);
        }
    };

    log(format!("Advance cache pointer to {version}"));
    let rotation = advance_pointers(store.as_ref(), version, log).await?;

    let manifest_layout = layout.clone();
    let large_files = blocking(move || Ok(large_files_manifest(&manifest_layout))).await?;
    store
        .put(
            &format!("{prefix}{LARGE_FILES_MANIFEST}"),
            Bytes::from(large_files),
        )
        .await?;

    Ok(Generation { report, rotation })
}

/// Steps 2 to 4 of the module docs.
pub async fn advance_pointers<S: LifecycleStore>(
    store: &S,
    version: &str,
    log: &(dyn Fn(String) + Sync),
) -> Result<Rotation> {
    let mut rotation = Rotation::default();
    let current = store.get(CACHE_POINTER).await?;
    let current_version = current.as_deref().and_then(parse_version);
    if let Some(previous) = store.get(CACHE_POINTER_PREV).await? {
        match parse_version(&previous) {
            // A run that failed between steps 3 and 4 leaves both pointers on
            // one version; retiring it would leave `.prev` naming a marked archive.
            Some(retired) if current_version.as_ref() == Some(&retired) => log(format!(
                "{CACHE_POINTER_PREV} names the current archive {retired}; not retiring it"
            )),
            Some(retired) => {
                let prefix = archive_prefix(&retired);
                let marked = mark_prefix(store, &prefix).await?;
                if let Some((error, count)) = marked.failed {
                    return Err(Error::storage(
                        &prefix,
                        format!("could not mark {count} object(s) for deletion: {error}"),
                    ));
                }
                log(format!(
                    "Marked {} object(s) of retired archive {prefix} for deletion",
                    marked.marked
                ));
                rotation.retired = Some(retired);
            }
            None => log(format!(
                "{CACHE_POINTER_PREV} does not hold a version; no archive to retire"
            )),
        }
    }
    if let Some(current) = current {
        rotation.outgoing = current_version;
        store.put(CACHE_POINTER_PREV, current).await?;
    }
    store
        .put(CACHE_POINTER, Bytes::from(format!("{version}\n")))
        .await?;
    Ok(rotation)
}
