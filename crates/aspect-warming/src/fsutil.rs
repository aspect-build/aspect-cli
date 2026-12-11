//! Filesystem operations shared by extraction and duplicate creation.
//!
//! Creation replaces whatever is already at a path and creates missing
//! parents, as `tar -x` does, so a restore over leftovers still succeeds.

use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, ErrorKind, Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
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
            remove_any(path)?;
            create()
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)?;
            }
            create()
        }
        result => result,
    }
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
    for entry in fs::read_dir(path)? {
        remove_any(&entry?.path())?;
    }
    fs::remove_dir(path)
}

/// Removes everything inside a directory, including dot files, and keeps the
/// directory itself. A missing directory is not an error.
pub(crate) fn clear_dir(path: &Path) -> io::Result<()> {
    let entries = match fs::read_dir(path) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        result => result?,
    };
    for entry in entries {
        remove_any(&entry?.path())?;
    }
    Ok(())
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

pub(crate) fn set_file_mtime(file: &File, mtime: Mtime) -> io::Result<()> {
    let time = mtime.to_system_time();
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
