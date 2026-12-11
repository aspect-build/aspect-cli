//! Lists everything under the warming paths without following symlinks.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};

use crate::manifest::{ArchivePath, Directory, Mtime};

/// A regular file's inode with every path that links to it, in walk order.
pub(crate) struct Inode {
    pub paths: Vec<PathBuf>,
    pub size: u64,
    pub mode: u32,
    pub mtime: Mtime,
}

pub(crate) struct Symlink {
    pub path: PathBuf,
    pub target: PathBuf,
    pub mode: u32,
    pub mtime: Mtime,
}

#[derive(Default)]
pub(crate) struct Inventory {
    pub paths: Vec<PathBuf>,
    pub directories: Vec<Directory>,
    pub inodes: Vec<Inode>,
    pub symlinks: Vec<Symlink>,
    pub skipped_unreadable: u64,
    pub skipped_special: u64,
}

/// Walks `paths` (relative to `root`) in sorted order, parents before
/// children. Missing paths, and paths inside another listed path, are
/// skipped. The ancestors of each path are recorded as directories too, so a
/// restore recreates them with their modes.
pub(crate) fn walk(root: &Path, paths: &[PathBuf]) -> Inventory {
    let mut walker = Walker {
        root,
        inventory: Inventory::default(),
        by_inode: HashMap::new(),
        seen_dirs: HashSet::new(),
    };
    for path in paths {
        if paths
            .iter()
            .any(|other| other != path && path.starts_with(other))
        {
            continue;
        }
        if fs::symlink_metadata(root.join(path)).is_err() {
            continue;
        }
        let mut ancestors: Vec<&Path> = path.ancestors().skip(1).collect();
        ancestors.reverse();
        for ancestor in ancestors.into_iter().filter(|a| !a.as_os_str().is_empty()) {
            if let Ok(metadata) = fs::symlink_metadata(root.join(ancestor))
                && metadata.is_dir()
            {
                walker.directory(ancestor, &metadata);
            }
        }
        walker.inventory.paths.push(path.clone());
        walker.visit(path.clone());
    }
    walker.inventory
}

struct Walker<'a> {
    root: &'a Path,
    inventory: Inventory,
    by_inode: HashMap<(u64, u64), usize>,
    seen_dirs: HashSet<PathBuf>,
}

impl Walker<'_> {
    fn visit(&mut self, start: PathBuf) {
        let mut stack = vec![start];
        while let Some(rel) = stack.pop() {
            let abs = self.root.join(&rel);
            let metadata = match fs::symlink_metadata(&abs) {
                Ok(metadata) => metadata,
                Err(_) => {
                    self.inventory.skipped_unreadable += 1;
                    continue;
                }
            };
            let file_type = metadata.file_type();
            if file_type.is_dir() {
                self.directory(&rel, &metadata);
                match read_sorted(&abs) {
                    // Reversed so the stack pops children in sorted order.
                    Ok(names) => stack.extend(names.into_iter().rev().map(|name| rel.join(name))),
                    Err(_) => self.inventory.skipped_unreadable += 1,
                }
            } else if file_type.is_file() {
                self.file(rel, &metadata);
            } else if file_type.is_symlink() {
                match fs::read_link(&abs) {
                    Ok(target) => self.inventory.symlinks.push(Symlink {
                        path: rel,
                        target,
                        mode: metadata.mode() & 0o7777,
                        mtime: Mtime::of(&metadata),
                    }),
                    Err(_) => self.inventory.skipped_unreadable += 1,
                }
            } else if file_type.is_fifo()
                || file_type.is_socket()
                || file_type.is_block_device()
                || file_type.is_char_device()
            {
                self.inventory.skipped_special += 1;
            }
        }
    }

    fn directory(&mut self, rel: &Path, metadata: &fs::Metadata) {
        if self.seen_dirs.insert(rel.to_path_buf()) {
            self.inventory.directories.push(Directory {
                path: ArchivePath(rel.to_path_buf()),
                mode: metadata.mode() & 0o7777,
                mtime: Mtime::of(metadata),
            });
        }
    }

    fn file(&mut self, rel: PathBuf, metadata: &fs::Metadata) {
        let key = (metadata.dev(), metadata.ino());
        if metadata.nlink() > 1
            && let Some(&index) = self.by_inode.get(&key)
        {
            self.inventory.inodes[index].paths.push(rel);
            return;
        }
        if metadata.nlink() > 1 {
            self.by_inode.insert(key, self.inventory.inodes.len());
        }
        self.inventory.inodes.push(Inode {
            paths: vec![rel],
            size: metadata.len(),
            mode: metadata.mode() & 0o7777,
            mtime: Mtime::of(metadata),
        });
    }
}

fn read_sorted(dir: &Path) -> io::Result<Vec<std::ffi::OsString>> {
    let mut names = fs::read_dir(dir)?
        .map(|entry| entry.map(|e| e.file_name()))
        .collect::<io::Result<Vec<_>>>()?;
    names.sort();
    Ok(names)
}
