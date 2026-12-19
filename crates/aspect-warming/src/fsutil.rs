//! Filesystem operations shared by extraction and duplicate creation.
//!
//! Creation replaces a file or empty directory already at a path and creates
//! missing parents, as `tar -x` does, so a restore over leftovers still
//! succeeds.

use std::collections::HashSet;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, ErrorKind, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;

use rustix::fs::{AtFlags, CWD, Timespec, Timestamps};

use crate::manifest::Mtime;

/// How duplicates are recreated.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CloneMode {
    /// Reflink (`FICLONE`) on Linux, falling back to a copy when the
    /// filesystem cannot share extents.
    #[default]
    Reflink,
    /// Always copy the bytes.
    Copy,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CopyMethod {
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    Reflink,
    Copy,
}

/// Creates `path` for writing, mode 0600 until the caller sets the real one.
pub(crate) fn create_file(path: &Path) -> io::Result<File> {
    let open = || {
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
    };
    retry_creation(path, open)
}

/// Creates a directory, mode 0700 until the caller sets the real one, or
/// accepts one that already exists.
pub(crate) fn ensure_dir(path: &Path) -> io::Result<()> {
    let create = || DirBuilder::new().mode(0o700).create(path);
    match create() {
        Err(e) if e.kind() == ErrorKind::AlreadyExists && fs::symlink_metadata(path)?.is_dir() => {
            Ok(())
        }
        Err(e) if e.kind() == ErrorKind::AlreadyExists || e.kind() == ErrorKind::NotFound => {
            retry_creation(path, create)
        }
        result => result,
    }
}

pub(crate) fn symlink(target: &Path, path: &Path) -> io::Result<()> {
    retry_creation(path, || std::os::unix::fs::symlink(target, path))
}

pub(crate) fn hard_link(existing: &Path, path: &Path) -> io::Result<()> {
    retry_creation(path, || fs::hard_link(existing, path))
}

fn retry_creation<T>(path: &Path, mut create: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    match create() {
        Err(e) if e.kind() == ErrorKind::AlreadyExists => {
            replace(path)?;
            create()
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {
            if let Some(parent) = path.parent() {
                create_parents(parent)?;
            }
            create()
        }
        result => result,
    }
}

/// Removes what is at `path` so an entry can take its place. As GNU tar does,
/// a directory is removed only when empty.
fn replace(path: &Path) -> io::Result<()> {
    if fs::symlink_metadata(path)?.is_dir() {
        fs::remove_dir(path)
    } else {
        fs::remove_file(path)
    }
}

/// Creates `dir` and its missing ancestors, owned as their nearest existing
/// ancestor is, so one missing from the archive's directory list still ends
/// up owned as its neighbours are.
pub(crate) fn create_parents(dir: &Path) -> io::Result<()> {
    // Serialized so no caller reads the owner of a directory another caller
    // has created but not yet chowned. Callers of `ensure_dir` are not covered.
    static CREATING: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _creating = CREATING.lock().unwrap_or_else(|e| e.into_inner());
    let mut missing = Vec::new();
    let mut existing = Some(dir);
    let owner = loop {
        let Some(candidate) = existing else {
            return Err(io::Error::new(ErrorKind::NotFound, "no existing ancestor"));
        };
        match fs::metadata(candidate) {
            Ok(metadata) => break (metadata.uid(), metadata.gid()),
            Err(e) if e.kind() == ErrorKind::NotFound => {
                missing.push(candidate);
                existing = candidate.parent();
            }
            Err(e) => return Err(e),
        }
    };
    for dir in missing.into_iter().rev() {
        match DirBuilder::new().mode(0o755).create(dir) {
            Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
            result => result?,
        }
        std::os::unix::fs::lchown(dir, Some(owner.0), Some(owner.1))?;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o755))?;
    }
    Ok(())
}

/// Removes a file, symlink or directory tree; a missing path is not an error.
pub(crate) fn remove_any(path: &Path) -> io::Result<()> {
    let metadata = match fs::symlink_metadata(path) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        result => result?,
    };
    if !metadata.is_dir() {
        return fs::remove_file(path);
    }
    // A restored tree can hold read-only directories, which only root could
    // otherwise empty.
    let mode = metadata.permissions().mode();
    if mode & 0o700 != 0o700 {
        fs::set_permissions(path, fs::Permissions::from_mode(mode | 0o700))?;
    }
    remove_children(path)?;
    match fs::remove_dir(path) {
        // A mount point inside the tree stays, emptied, as `rm -rf` leaves it.
        Err(e) if e.kind() == ErrorKind::ResourceBusy => Ok(()),
        result => result,
    }
}

/// Removes everything inside a directory, including dot files, and keeps the
/// directory itself. A missing directory is not an error.
pub(crate) fn clear_dir(path: &Path) -> io::Result<()> {
    match remove_children(path) {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

/// Removes what directory `path` holds, a few names at a time with no
/// directory handle open while it recurses: an archive can hold a chain
/// deeper than the open-file limit, with many entries at every level.
fn remove_children(path: &Path) -> io::Result<()> {
    const BATCH: usize = 256;
    // Mount points that `remove_any` emptied but could not remove.
    let mut kept = HashSet::new();
    loop {
        let mut batch = Vec::with_capacity(BATCH);
        for entry in fs::read_dir(path)? {
            let name = entry?.file_name();
            if !kept.contains(&name) {
                batch.push(name);
                if batch.len() == BATCH {
                    break;
                }
            }
        }
        if batch.is_empty() {
            return Ok(());
        }
        for name in batch {
            let child = path.join(&name);
            remove_any(&child)?;
            if fs::symlink_metadata(&child).is_ok() {
                kept.insert(name);
            }
        }
    }
}

/// Sets the access and modification times of a path without following a
/// final symlink.
pub(crate) fn set_path_mtime(path: &Path, mtime: Mtime) -> io::Result<()> {
    let time = Timespec {
        tv_sec: mtime.secs,
        tv_nsec: mtime.nanos.into(),
    };
    let times = Timestamps {
        last_access: time,
        last_modification: time,
    };
    Ok(rustix::fs::utimensat(
        CWD,
        path,
        &times,
        AtFlags::SYMLINK_NOFOLLOW,
    )?)
}

/// Opens directory `path` without following a symlink there; `None` when it
/// is not a directory.
pub(crate) fn open_dir_nofollow(path: &Path) -> io::Result<Option<File>> {
    use rustix::fs::{Mode, OFlags};
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    match rustix::fs::open(path, flags, Mode::empty()) {
        Ok(fd) => Ok(Some(File::from(fd))),
        Err(rustix::io::Errno::LOOP | rustix::io::Errno::NOTDIR) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

pub(crate) fn set_file_mtime(file: &File, mtime: Mtime) -> io::Result<()> {
    let time = mtime.to_system_time().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("mtime {}.{} is out of range", mtime.secs, mtime.nanos),
        )
    })?;
    file.set_times(fs::FileTimes::new().set_accessed(time).set_modified(time))
}

/// Copies `reader` into `writer` through `buf`, whose length sets the size of
/// each write.
pub(crate) fn copy_with(
    reader: &mut impl Read,
    writer: &mut impl Write,
    buf: &mut [u8],
) -> io::Result<u64> {
    let mut total = 0;
    loop {
        let n = match reader.read(buf) {
            Ok(0) => return Ok(total),
            Ok(n) => n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        writer.write_all(&buf[..n])?;
        total += n as u64;
    }
}

/// Fills `dst` with the content of `src`, which must be `size` bytes long.
pub(crate) fn clone_or_copy(
    src: &File,
    dst: &File,
    size: u64,
    mode: CloneMode,
) -> io::Result<CopyMethod> {
    #[cfg(target_os = "linux")]
    if mode == CloneMode::Reflink {
        use rustix::io::Errno;
        match rustix::fs::ioctl_ficlone(dst, src) {
            Ok(()) => return Ok(CopyMethod::Reflink),
            Err(e) if e == Errno::OPNOTSUPP || e == Errno::XDEV || e == Errno::INVAL => {}
            Err(e) => return Err(e.into()),
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = mode;
    // On Linux, io::copy between files uses copy_file_range, which can still
    // share extents, and falls back to read and write itself.
    let copied = io::copy(&mut &*src, &mut &*dst)?;
    if copied != size {
        return Err(io::Error::other(format!(
            "copied {copied} bytes where {size} were expected"
        )));
    }
    Ok(CopyMethod::Copy)
}

/// Whether the filesystem holding `dir` can clone files, probed by cloning a
/// scratch file created in it. Any failure, and any system other than Linux,
/// reads as no.
pub fn reflink_supported(dir: &Path) -> bool {
    #[cfg(target_os = "linux")]
    {
        let base = dir.join(format!(".warming-reflink-{}", std::process::id()));
        let clone = base.with_extension("clone");
        let probe = || -> io::Result<()> {
            let src = OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&base)?;
            (&src).write_all(&[0; 4096])?;
            let dst = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&clone)?;
            Ok(rustix::fs::ioctl_ficlone(&dst, &src)?)
        };
        let supported = probe().is_ok();
        let _ = fs::remove_file(&base);
        let _ = fs::remove_file(&clone);
        supported
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = dir;
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn creates_missing_parents_as_their_ancestor_is_owned() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a/b/file");
        create_file(&path).unwrap();
        let ancestor = fs::metadata(dir.path()).unwrap();
        for created in [dir.path().join("a"), dir.path().join("a/b")] {
            let metadata = fs::metadata(&created).unwrap();
            assert_eq!(
                (metadata.uid(), metadata.gid()),
                (ancestor.uid(), ancestor.gid())
            );
            assert_eq!(metadata.mode() & 0o7777, 0o755, "{}", created.display());
        }
    }

    #[test]
    fn replaces_a_file_or_empty_directory_but_not_a_populated_one() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("file");
        fs::write(&file, b"old").unwrap();
        symlink(Path::new("target"), &file).unwrap();
        assert!(
            fs::symlink_metadata(&file)
                .unwrap()
                .file_type()
                .is_symlink()
        );

        let empty = dir.path().join("empty");
        fs::create_dir(&empty).unwrap();
        symlink(Path::new("target"), &empty).unwrap();
        assert!(
            fs::symlink_metadata(&empty)
                .unwrap()
                .file_type()
                .is_symlink()
        );

        let full = dir.path().join("full");
        fs::create_dir(&full).unwrap();
        fs::write(full.join("keep"), b"keep").unwrap();
        assert!(symlink(Path::new("target"), &full).is_err());
        assert_eq!(fs::read(full.join("keep")).unwrap(), b"keep");
    }

    #[test]
    fn reflink_probe_leaves_nothing_behind() {
        let dir = tempfile::tempdir().unwrap();
        let supported = reflink_supported(dir.path());
        if cfg!(not(target_os = "linux")) {
            assert!(!supported);
        }
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
        assert!(!reflink_supported(&dir.path().join("missing")));
    }
}
