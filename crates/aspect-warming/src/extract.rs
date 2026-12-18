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

use std::collections::HashMap;
use std::ffi::OsStr;
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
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

/// The largest GNU long name or link name and PAX record read. Each is read
/// whole into memory, and a slice that compresses to almost nothing could
/// otherwise declare one of gigabytes.
pub(crate) const MAX_LONG_NAME: u64 = 64 << 10;
pub(crate) const MAX_PAX: u64 = 1 << 20;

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
        // Raw, so that no long name or PAX record is read before its size is
        // checked; `Records` applies them.
        let entries = archive
            .entries()
            .map_err(|e| Error::Invalid(format!("reading tar: {e}")))?
            .raw(true);
        let mut pending = Records::default();
        // The symlinks so far, by path, for hard links to them.
        let mut symlinks: HashMap<PathBuf, PathBuf> = HashMap::new();
        for entry in entries {
            if self.cancel.load(Ordering::Relaxed) {
                return Err(Error::Cancelled);
            }
            let mut entry = entry.map_err(|e| Error::Invalid(format!("reading tar: {e}")))?;
            if pending.take(&mut entry)? {
                continue;
            }
            let records = std::mem::take(&mut pending);
            let rel = relative(&records.path(entry.header()))?;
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
            let mtime = entry_mtime(header, &records, &rel)?;
            match entry_type {
                EntryType::Regular | EntryType::Continuous => {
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
                    let target = link_name(entry.header(), &records, &rel)?;
                    symlinks.insert(rel.clone(), target.clone());
                    deferred.links.push(DeferredLink {
                        path: rel,
                        target,
                        mtime,
                    });
                    stats.symlinks += 1;
                }
                EntryType::Link => {
                    let target = relative(&link_name(entry.header(), &records, &rel)?)?;
                    if !self.may_hold(&target) {
                        stats.skipped += 1;
                        continue;
                    }
                    // GNU tar archives a second name of a symlink as a hard
                    // link to the first, which is not created yet; both names
                    // hold the same target text.
                    if let Some(target) = symlinks.get(&target).cloned() {
                        symlinks.insert(rel.clone(), target.clone());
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
        if !pending.is_empty() {
            return Err(Error::Invalid(
                "the tar stream ends with records for an entry it lacks".into(),
            ));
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

/// The GNU long name, long link name and PAX records that precede an entry.
/// Paths take the same precedence as in the `tar` crate outside raw mode;
/// unlike it, a PAX `size` is ignored, which neither archiver writes.
#[derive(Default)]
struct Records {
    name: Option<Vec<u8>>,
    link: Option<Vec<u8>>,
    pax: Option<Vec<u8>>,
}

impl Records {
    /// Reads `entry` if it is a record for the next entry, or skips it if it
    /// is one nothing here uses; false for an entry to restore.
    fn take<R: Read>(&mut self, entry: &mut tar::Entry<R>) -> Result<bool> {
        let kind = entry.header().entry_type();
        let (slot, limit) = match kind {
            EntryType::GNULongName => (&mut self.name, MAX_LONG_NAME),
            EntryType::GNULongLink => (&mut self.link, MAX_LONG_NAME),
            EntryType::XHeader => (&mut self.pax, MAX_PAX),
            EntryType::XGlobalHeader => return Ok(true),
            // Neither archiver writes them, and raw entries leave them unparsed.
            EntryType::GNUSparse => {
                return Err(Error::Invalid(
                    "sparse tar entries are not supported".into(),
                ));
            }
            _ => return Ok(false),
        };
        let size = entry.size();
        if size > limit {
            return Err(Error::Invalid(format!(
                "a tar {kind:?} record of {size} bytes is larger than {limit}"
            )));
        }
        if slot.is_some() {
            return Err(Error::Invalid(format!(
                "two tar {kind:?} records describe one entry"
            )));
        }
        let mut bytes = Vec::with_capacity(size as usize);
        entry
            .read_to_end(&mut bytes)
            .map_err(|e| Error::Invalid(format!("reading tar: {e}")))?;
        *slot = Some(bytes);
        Ok(true)
    }

    fn is_empty(&self) -> bool {
        self.name.is_none() && self.link.is_none() && self.pax.is_none()
    }

    /// The GNU long name, else the PAX `path`, else the header's path.
    fn path(&self, header: &tar::Header) -> PathBuf {
        match self
            .name
            .as_deref()
            .map(trim_nul)
            .or_else(|| self.pax(b"path"))
        {
            Some(bytes) => path_of(bytes),
            None => path_of(&header.path_bytes()),
        }
    }

    /// The GNU long link name, else the PAX `linkpath`, else the header's.
    fn link(&self, header: &tar::Header) -> Option<PathBuf> {
        match self
            .link
            .as_deref()
            .map(trim_nul)
            .or_else(|| self.pax(b"linkpath"))
        {
            Some(bytes) => Some(path_of(bytes)),
            None => header.link_name_bytes().map(|bytes| path_of(&bytes)),
        }
    }

    fn pax(&self, key: &[u8]) -> Option<&[u8]> {
        tar::PaxExtensions::new(self.pax.as_deref()?)
            .filter_map(|record| record.ok())
            .find(|record| record.key_bytes() == key)
            .map(|record| record.value_bytes())
    }
}

fn trim_nul(bytes: &[u8]) -> &[u8] {
    bytes.strip_suffix(&[0]).unwrap_or(bytes)
}

fn path_of(bytes: &[u8]) -> PathBuf {
    PathBuf::from(OsStr::from_bytes(bytes))
}

fn link_name(header: &tar::Header, records: &Records, rel: &Path) -> Result<PathBuf> {
    records
        .link(header)
        .ok_or_else(|| Error::Invalid(format!("{}: link without a target", rel.display())))
}

/// The PAX `mtime` record when there is one, else the header's whole seconds.
fn entry_mtime(header: &tar::Header, records: &Records, rel: &Path) -> Result<Mtime> {
    if let Some(value) = records.pax(b"mtime") {
        return std::str::from_utf8(value)
            .ok()
            .and_then(Mtime::parse_pax)
            .ok_or_else(|| {
                Error::Invalid(format!(
                    "{}: PAX mtime {:?}",
                    rel.display(),
                    String::from_utf8_lossy(value)
                ))
            });
    }
    let invalid = |e: std::io::Error| Error::Invalid(format!("{}: {e}", rel.display()));
    let secs = header.mtime().map_err(invalid)?;
    Ok(Mtime {
        secs: i64::try_from(secs)
            .map_err(|_| Error::Invalid(format!("{}: mtime {secs}", rel.display())))?,
        nanos: 0,
    })
}
