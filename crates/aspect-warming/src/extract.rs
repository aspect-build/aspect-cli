//! Extracts a tar stream of either format under a root directory.
//!
//! Only entries under the runner's warming paths are restored: clearing
//! reaches nothing else, so a failed restore could not undo anything written
//! elsewhere. Directories that are only ancestors of a warming path are left
//! as the runner has them, and only a directory may stand at a standard path
//! or at an ancestor of another warming path, so that clearing never follows
//! a restored symlink. Each entry gets its owner (from [`Owner`], not from the
//! archive), mode without setuid and setgid, and mtime as it is created.
//!
//! Directory modes and mtimes are returned instead of applied, because
//! creating entries inside a directory changes its mtime and a read-only mode
//! would block them. Symlinks are returned instead of created, so that no
//! file, hard link or copy is written through one, as GNU tar delays them.

use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use tar::EntryType;

use crate::fsutil;
use crate::layout::relative;
use crate::manifest::Mtime;
use crate::restore::Owner;
use crate::{Error, Result};

const COPY_BUFFER: usize = 1 << 20;

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct ExtractStats {
    pub files: u64,
    pub symlinks: u64,
    pub hard_links: u64,
    pub directories: u64,
    pub bytes: u64,
    /// FIFOs and device nodes, which warming archives never need, and
    /// entries outside the warming paths.
    pub skipped: u64,
}

impl ExtractStats {
    pub(crate) fn add(&mut self, other: &ExtractStats) {
        self.files += other.files;
        self.symlinks += other.symlinks;
        self.hard_links += other.hard_links;
        self.directories += other.directories;
        self.bytes += other.bytes;
        self.skipped += other.skipped;
    }
}

pub(crate) struct DeferredDir {
    pub path: PathBuf,
    pub mode: u32,
    pub mtime: Mtime,
}

pub(crate) struct DeferredLink {
    pub path: PathBuf,
    pub target: PathBuf,
    pub mtime: Mtime,
}

/// What extraction leaves for the end of the restore.
#[derive(Default)]
pub(crate) struct Deferred {
    pub dirs: Vec<DeferredDir>,
    pub links: Vec<DeferredLink>,
}

impl Deferred {
    pub(crate) fn extend(&mut self, other: Deferred) {
        self.dirs.extend(other.dirs);
        self.links.extend(other.links);
    }
}

pub(crate) struct Extractor<'a> {
    pub root: &'a Path,
    /// The warming paths, relative to `root`.
    pub scope: &'a [PathBuf],
    /// The standard paths among them.
    pub standard: &'a [PathBuf],
    pub owner: Option<&'a Owner>,
    pub cancel: &'a AtomicBool,
}

impl Extractor<'_> {
    /// Whether `rel` is a warming path or under one.
    pub(crate) fn in_scope(&self, rel: &Path) -> bool {
        self.scope.iter().any(|path| rel.starts_with(path))
    }

    /// Whether anything but a directory may be restored at `rel`: it is in
    /// scope, is not a standard path, and is not an ancestor of a warming
    /// path. Clearing empties those, and would empty a symlink's target.
    pub(crate) fn may_hold(&self, rel: &Path) -> bool {
        self.in_scope(rel) && !self.is_ancestor(rel) && !self.standard.iter().any(|p| p == rel)
    }

    /// Whether `rel` is a strict ancestor of a warming path. Archives record
    /// these directories; the restore leaves them as the runner has them.
    pub(crate) fn is_ancestor(&self, rel: &Path) -> bool {
        self.scope
            .iter()
            .any(|path| path != rel && path.starts_with(rel))
    }

    pub(crate) fn extract(
        &self,
        reader: impl Read,
        stats: &mut ExtractStats,
        deferred: &mut Deferred,
    ) -> Result<()> {
        let mut buf = vec![0; COPY_BUFFER];
        let mut archive = tar::Archive::new(reader);
        let entries = archive
            .entries()
            .map_err(|e| Error::Invalid(format!("reading tar: {e}")))?;
        for entry in entries {
            if self.cancel.load(Ordering::Relaxed) {
                return Err(Error::Cancelled);
            }
            let mut entry = entry.map_err(|e| Error::Invalid(format!("reading tar: {e}")))?;
            let raw_path = entry
                .path()
                .map_err(|e| Error::Invalid(format!("reading tar path: {e}")))?
                .into_owned();
            let rel = relative(&raw_path)?;
            let (in_scope, ancestor) = match entry.header().entry_type() {
                EntryType::Directory => (self.in_scope(&rel), self.is_ancestor(&rel)),
                _ => (self.may_hold(&rel), false),
            };
            if !in_scope {
                if !ancestor {
                    stats.skipped += 1;
                }
                continue;
            }
            let abs = self.root.join(&rel);
            let header = entry.header();
            let mode = header
                .mode()
                .map_err(|e| Error::Invalid(format!("{}: {e}", rel.display())))?
                & 0o7777;
            let entry_type = header.entry_type();
            let mtime = entry_mtime(&mut entry, &rel)?;
            match entry_type {
                EntryType::Regular | EntryType::Continuous | EntryType::GNUSparse => {
                    let mut file = fsutil::create_file(&abs).map_err(Error::fs("create", &abs))?;
                    let written = fsutil::copy_with(&mut entry, &mut file, &mut buf)
                        .map_err(Error::fs("write", &abs))?;
                    self.chown(&rel, &abs)?;
                    file.set_permissions(std::fs::Permissions::from_mode(file_mode(mode)))
                        .map_err(Error::fs("chmod", &abs))?;
                    fsutil::set_file_mtime(&file, mtime).map_err(Error::fs("set mtime", &abs))?;
                    stats.files += 1;
                    stats.bytes += written;
                }
                EntryType::Symlink => {
                    let target = link_name(&entry, &rel)?;
                    deferred.links.push(DeferredLink {
                        path: rel,
                        target,
                        mtime,
                    });
                    stats.symlinks += 1;
                }
                EntryType::Link => {
                    let target = relative(&link_name(&entry, &rel)?)?;
                    if !self.may_hold(&target) {
                        stats.skipped += 1;
                        continue;
                    }
                    // GNU tar archives a second name of a symlink as a hard
                    // link to the first, which is not created yet; both names
                    // hold the same target text.
                    if let Some(link) = deferred.links.iter().rev().find(|l| l.path == target) {
                        let target = link.target.clone();
                        deferred.links.push(DeferredLink {
                            path: rel,
                            target,
                            mtime,
                        });
                        stats.symlinks += 1;
                        continue;
                    }
                    let target = self.root.join(target);
                    fsutil::hard_link(&target, &abs).map_err(Error::fs("link", &abs))?;
                    stats.hard_links += 1;
                }
                EntryType::Directory => {
                    fsutil::ensure_dir(&abs).map_err(Error::fs("mkdir", &abs))?;
                    self.chown(&rel, &abs)?;
                    deferred.dirs.push(DeferredDir {
                        path: rel,
                        mode,
                        mtime,
                    });
                    stats.directories += 1;
                }
                _ => stats.skipped += 1,
            }
        }
        Ok(())
    }

    pub(crate) fn chown(&self, rel: &Path, abs: &Path) -> Result<()> {
        match self.owner {
            Some(owner) => owner.apply(rel, abs).map_err(Error::fs("chown", abs)),
            None => Ok(()),
        }
    }
}

/// `mode` without setuid and setgid: anyone who can write the bucket could
/// otherwise plant a setuid-root program for a CI job to run.
pub(crate) fn file_mode(mode: u32) -> u32 {
    mode & 0o1777
}

fn link_name<R: Read>(entry: &tar::Entry<R>, rel: &Path) -> Result<PathBuf> {
    entry
        .link_name()
        .map_err(|e| Error::Invalid(format!("{}: {e}", rel.display())))?
        .map(|target| target.into_owned())
        .ok_or_else(|| Error::Invalid(format!("{}: link without a target", rel.display())))
}

/// The PAX `mtime` record when there is one, else the header's whole seconds.
fn entry_mtime<R: Read>(entry: &mut tar::Entry<R>, rel: &Path) -> Result<Mtime> {
    let invalid = |e: std::io::Error| Error::Invalid(format!("{}: {e}", rel.display()));
    if let Some(extensions) = entry.pax_extensions().map_err(invalid)? {
        for extension in extensions {
            let extension = extension.map_err(invalid)?;
            if extension.key() == Ok("mtime") {
                let value = extension
                    .value()
                    .map_err(|e| Error::Invalid(format!("{}: PAX mtime: {e}", rel.display())))?;
                return Mtime::parse_pax(value).ok_or_else(|| {
                    Error::Invalid(format!("{}: PAX mtime {value:?}", rel.display()))
                });
            }
        }
    }
    let secs = entry.header().mtime().map_err(invalid)?;
    Ok(Mtime {
        secs: i64::try_from(secs)
            .map_err(|_| Error::Invalid(format!("{}: mtime {secs}", rel.display())))?,
        nanos: 0,
    })
}
