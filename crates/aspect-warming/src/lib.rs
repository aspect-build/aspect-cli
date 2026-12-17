//! Archives and restores Aspect Workflows warming archives.
//!
//! A warming archive snapshots a runner's caches (the Bazel repository cache,
//! output base, launcher and CLI caches, plus any configured additional paths)
//! so that a cold runner can start from them. Every path in an archive is
//! relative to the filesystem root ([`WarmingLayout::root`], `/` on runners).
//!
//! # Bucket layout
//!
//! ```text
//! cache-pointer                       current version (unix seconds)
//! cache-pointer.prev                  previous version
//! archives/warming-<version>/...      one archive
//! ```
//!
//! An archive may also hold the CLI that wrote it ([`stored_cli`]).
//!
//! The archiver marks an archive for the bucket's lifecycle rule to delete
//! once neither pointer names it, and a failed archive at once
//! (`archive::generation`, `store::lifecycle`).
//!
//! # Format 2
//!
//! Written by [`archive::archive`]. Each distinct content
//! of a regular file of [`archive::DEDUP_MIN_SIZE`] bytes or more is stored
//! once; the other files with that content are listed in the manifest as
//! duplicates and recreated after extraction, by reflink where the filesystem
//! supports it. Contents go into [`archive::SLICE_COUNT`] tar streams balanced
//! by uncompressed bytes, each zstd-compressed:
//!
//! ```text
//! archives/warming-<version>/NN.tar.zst         slices
//! archives/warming-<version>/manifest.json.zst  directories, duplicates, slice digests
//! ```
//!
//! The manifest is uploaded after every slice, so its presence marks a
//! complete format 2 archive.
//!
//! # Format 1
//!
//! Written by the shell archiver of earlier Workflows releases: uncompressed tar
//! slices `NN.tar` with `NN.tar.sha1`, a gzip tar of directories `dirs.tgz`
//! with `dirs.tgz.sha1`, and the `image_id` and `slice_count` objects.
//! [`restore::restore_version`] reads both formats.

mod error;
mod extract;
pub mod fallback;
mod fsutil;
pub mod layout;
pub mod manifest;
pub mod restore;
pub mod store;
pub mod stored_cli;
pub mod timing;

pub mod archive;

#[cfg(test)]
mod tests;

pub use error::{Error, Result};
pub use fsutil::{CloneMode, reflink_supported};
pub use layout::WarmingLayout;
