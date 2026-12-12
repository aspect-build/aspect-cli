//! Extracts a tar stream of either format under a root directory.
//!
//! Each entry gets its owner (from [`Owner`], not from the archive), mode and
//! mtime as it is created. Directory modes and mtimes are returned instead of
//! applied, because creating entries inside a directory changes its mtime and
//! a read-only mode would block them.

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
    /// FIFOs and device nodes, which warming archives never need.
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

pub(crate) struct Extractor<'a> {
    pub root: &'a Path,
    pub owner: Option<&'a Owner>,
    pub cancel: &'a AtomicBool,
}

impl Extractor<'_> {
    pub(crate) fn extract(
        &self,
        reader: impl Read,
        stats: &mut ExtractStats,
        dirs: &mut Vec<DeferredDir>,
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
                    file.set_permissions(std::fs::Permissions::from_mode(
                        self.file_mode(&rel, mode),
                    ))
                    .map_err(Error::fs("chmod", &abs))?;
                    fsutil::set_file_mtime(&file, mtime).map_err(Error::fs("set mtime", &abs))?;
                    stats.files += 1;
                    stats.bytes += written;
                }
                EntryType::Symlink => {
                    let target = link_name(&entry, &rel)?;
                    fsutil::symlink(&target, &abs).map_err(Error::fs("symlink", &abs))?;
                    self.chown(&rel, &abs)?;
                    fsutil::set_path_mtime(&abs, mtime).map_err(Error::fs("set mtime", &abs))?;
                    stats.symlinks += 1;
                }
                EntryType::Link => {
                    let target = self.root.join(relative(&link_name(&entry, &rel)?)?);
                    fsutil::hard_link(&target, &abs).map_err(Error::fs("link", &abs))?;
                    stats.hard_links += 1;
                }
                EntryType::Directory => {
                    fsutil::ensure_dir(&abs).map_err(Error::fs("mkdir", &abs))?;
                    self.chown(&rel, &abs)?;
                    dirs.push(DeferredDir {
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

    /// `mode` without setuid and setgid on a file [`Owner`] hands to the
    /// runner user, whose chown would have cleared them.
    pub(crate) fn file_mode(&self, rel: &Path, mode: u32) -> u32 {
        match self.owner {
            Some(owner) if owner.covers(rel) => mode & !0o6000,
            _ => mode,
        }
    }

    pub(crate) fn chown(&self, rel: &Path, abs: &Path) -> Result<()> {
        match self.owner {
            Some(owner) => owner.apply(rel, abs).map_err(Error::fs("chown", abs)),
            None => Ok(()),
        }
    }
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
