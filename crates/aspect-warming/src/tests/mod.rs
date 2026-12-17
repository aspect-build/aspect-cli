//! Round trips through [`LocalStore`] on trees built in temporary
//! directories. Ownership is asserted through a recording [`Chown`], so the
//! tests run unprivileged; when they do run as root the unreadable fixture
//! file is readable and expected back.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::io;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::fsutil;
use crate::layout::WarmingLayout;
use crate::manifest::Mtime;
use crate::restore::{Chown, Owner};
use crate::store::LocalStore;

mod generation;
mod v2;

mod v1;

pub(crate) const STORAGE: &str = "/mnt/ephemeral";
/// The standard paths a runner publishes.
pub(crate) const STANDARD: &str = "/mnt/ephemeral/caches/repository,/mnt/ephemeral/bazel,\
    /mnt/ephemeral/output,/mnt/ephemeral/caches/aspect-launcher,/mnt/ephemeral/caches/aspect-cli";
pub(crate) const ADDITIONAL: &str = "/opt/extra, /opt/missing";
pub(crate) const UID: u32 = 4242;
pub(crate) const GID: u32 = 4343;
const T0: i64 = 1_700_000_000;
/// Bazel's install base keeps mtimes about ten years ahead.
const FUTURE: i64 = 2_100_000_000;
const BIG: usize = 200 << 10;

/// A temporary directory removed even when the tests left read-only
/// directories in it.
pub(crate) struct Scratch(tempfile::TempDir);

impl Scratch {
    pub(crate) fn new() -> Self {
        Self(tempfile::tempdir().unwrap())
    }

    pub(crate) fn path(&self) -> &Path {
        self.0.path()
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fsutil::remove_any(self.0.path());
    }
}

pub(crate) fn is_root() -> bool {
    // SAFETY: geteuid has no preconditions.
    unsafe { libc::geteuid() == 0 }
}

pub(crate) fn layout(root: &Path) -> WarmingLayout {
    WarmingLayout::new(STORAGE, STANDARD, ADDITIONAL)
        .unwrap()
        .with_root(root)
}

pub(crate) fn store(dir: &Path) -> Arc<LocalStore> {
    Arc::new(LocalStore::new(dir))
}

#[derive(Default)]
pub(crate) struct RecordingChown(Mutex<Vec<(PathBuf, u32, u32)>>);

impl Chown for RecordingChown {
    fn lchown(&self, path: &Path, uid: u32, gid: u32) -> io::Result<()> {
        fs::symlink_metadata(path)?;
        self.0.lock().unwrap().push((path.to_path_buf(), uid, gid));
        Ok(())
    }
}

pub(crate) fn owner(layout: &WarmingLayout, chown: &Arc<RecordingChown>) -> Owner {
    Owner {
        chown: Arc::clone(chown) as Arc<dyn Chown>,
        ..Owner::of_standard_paths(layout, UID, GID)
    }
}

fn mtime(secs: i64, nanos: u32) -> Mtime {
    Mtime { secs, nanos }
}

pub(crate) fn content(seed: u32, len: usize) -> Vec<u8> {
    let mut state = seed.wrapping_mul(2_654_435_761).wrapping_add(1);
    (0..len)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            state as u8
        })
        .collect()
}

fn write(root: &Path, rel: &str, data: &[u8], mode: u32, when: Mtime) {
    let path = root.join(rel);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, data).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
    fsutil::set_path_mtime(&path, when).unwrap();
}

fn symlink(root: &Path, rel: &str, target: &str, when: Mtime) {
    let path = root.join(rel);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(target, &path).unwrap();
    fsutil::set_path_mtime(&path, when).unwrap();
}

/// The unreadable file of [`build_tree`], relative to the root.
pub(crate) const UNREADABLE: &str = "mnt/ephemeral/bazel/unreadable";

/// Builds the fixture tree under `root`: duplicates of 64 KiB or more
/// (including three or more copies, a copy in an additional path and a
/// hard-linked duplicate), small duplicates, hard links, symlinks to a file,
/// a directory and nowhere, empty files and directories, future and
/// pre-1970 mtimes, setuid, sticky and read-only modes, an unreadable file,
/// a deep path and a long name.
pub(crate) fn build_tree(root: &Path) {
    let bazel = "mnt/ephemeral/bazel";
    let a = content(1, BIG);
    let b = content(2, BIG);
    let d = content(4, 100 << 10);
    let small = content(5, 1 << 10);

    write(root, &format!("{bazel}/big_a"), &a, 0o644, mtime(T0, 1));
    write(
        root,
        &format!("{bazel}/dup/a_copy1"),
        &a,
        0o755,
        mtime(T0 + 1, 2),
    );
    write(
        root,
        &format!("{bazel}/dup/a_copy2"),
        &a,
        0o600,
        mtime(FUTURE, 3),
    );
    write(
        root,
        &format!("{bazel}/more/a_copy3"),
        &a,
        0o444,
        mtime(T0 + 3, 0),
    );
    write(
        root,
        "mnt/ephemeral/caches/repository/content_addressable/sha256/aa/file",
        &a,
        0o644,
        mtime(T0 + 4, 999_999_999),
    );
    write(root, &format!("{bazel}/big_b"), &b, 0o644, mtime(T0 + 5, 0));
    write(root, "opt/extra/b_copy", &b, 0o640, mtime(T0 + 6, 6));
    // Same size as big_a, different content: hashed, but not a duplicate.
    write(
        root,
        &format!("{bazel}/same_size"),
        &content(3, BIG),
        0o644,
        mtime(T0 + 7, 0),
    );

    // A hard-linked file whose content duplicates another hard-linked file.
    write(
        root,
        &format!("{bazel}/d_copy"),
        &d,
        0o640,
        mtime(T0 + 8, 8),
    );
    fs::create_dir_all(root.join(format!("{bazel}/links"))).unwrap();
    fs::hard_link(
        root.join(format!("{bazel}/d_copy")),
        root.join(format!("{bazel}/links/d_copy_link")),
    )
    .unwrap();
    write(root, &format!("{bazel}/hl_a"), &d, 0o600, mtime(T0 + 9, 9));
    fs::hard_link(
        root.join(format!("{bazel}/hl_a")),
        root.join(format!("{bazel}/hl_b")),
    )
    .unwrap();
    // A small hard-linked pair, stored in a slice.
    write(
        root,
        &format!("{bazel}/small_hl"),
        b"linked",
        0o644,
        mtime(T0, 0),
    );
    fs::hard_link(
        root.join(format!("{bazel}/small_hl")),
        root.join(format!("{bazel}/links/small_hl2")),
    )
    .unwrap();

    write(
        root,
        &format!("{bazel}/small_1"),
        &small,
        0o644,
        mtime(T0 + 10, 0),
    );
    write(
        root,
        &format!("{bazel}/small_2"),
        &small,
        0o644,
        mtime(T0 + 11, 0),
    );
    write(
        root,
        &format!("{bazel}/empty"),
        b"",
        0o644,
        mtime(T0 + 12, 0),
    );
    write(
        root,
        &format!("{bazel}/empty2"),
        b"",
        0o600,
        mtime(-1000, 5),
    );
    write(
        root,
        &format!("{bazel}/suid"),
        b"#!/bin/sh\n",
        0o4755,
        mtime(T0 + 13, 0),
    );
    write(
        root,
        &format!("{bazel}/install/future"),
        b"bazel",
        0o555,
        mtime(FUTURE, 0),
    );
    write(root, UNREADABLE, b"secret", 0o000, mtime(T0, 0));
    write(
        root,
        &format!("{bazel}/ro_dir/inner"),
        b"inner",
        0o444,
        mtime(T0, 0),
    );

    symlink(
        root,
        &format!("{bazel}/link_file"),
        "big_a",
        mtime(T0 + 20, 20),
    );
    symlink(root, &format!("{bazel}/link_dir"), "dup", mtime(T0 + 21, 0));
    symlink(
        root,
        &format!("{bazel}/dangling"),
        "nowhere/missing",
        mtime(T0 + 22, 0),
    );
    symlink(
        root,
        &format!("{bazel}/long_target"),
        &"t".repeat(200),
        mtime(T0, 0),
    );

    let deep = (0..30)
        .map(|i| format!("level{i}"))
        .collect::<Vec<_>>()
        .join("/");
    write(
        root,
        &format!("{bazel}/{deep}/leaf"),
        b"deep",
        0o644,
        mtime(T0, 0),
    );
    write(
        root,
        &format!("{bazel}/{}", "n".repeat(200)),
        b"long",
        0o644,
        mtime(T0, 0),
    );

    fs::create_dir_all(root.join(format!("{bazel}/empty_dir"))).unwrap();
    fs::create_dir_all(root.join(format!("{bazel}/sticky"))).unwrap();
    write(
        root,
        "mnt/ephemeral/output/o.txt",
        b"output",
        0o644,
        mtime(T0, 0),
    );
    write(root, "opt/extra/sub/small", &small, 0o644, mtime(T0, 0));

    let modes: HashMap<String, u32> = [
        (format!("{bazel}/empty_dir"), 0o750),
        (format!("{bazel}/sticky"), 0o1777),
        (format!("{bazel}/ro_dir"), 0o555),
        (format!("{bazel}/install"), 0o555),
    ]
    .into_iter()
    .collect();
    let mut dirs = Vec::new();
    collect_dirs(root, Path::new(""), &mut dirs);
    dirs.sort_by_key(|d| std::cmp::Reverse(d.components().count()));
    for (i, dir) in dirs.iter().enumerate() {
        let path = root.join(dir);
        if let Some(mode) = modes.get(dir.to_str().unwrap()) {
            fs::set_permissions(&path, fs::Permissions::from_mode(*mode)).unwrap();
        }
        fsutil::set_path_mtime(&path, mtime(T0 + 100 + i as i64, 123)).unwrap();
    }
}

fn collect_dirs(root: &Path, rel: &Path, out: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(root.join(rel)).unwrap() {
        let entry = entry.unwrap();
        if entry.file_type().unwrap().is_dir() {
            let child = rel.join(entry.file_name());
            collect_dirs(root, &child, out);
            out.push(child);
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Node {
    File {
        content: Vec<u8>,
        mode: u32,
        mtime: Mtime,
    },
    Symlink {
        target: PathBuf,
        mtime: Mtime,
    },
    Dir {
        mode: u32,
        mtime: Mtime,
    },
}

pub(crate) struct Snapshot {
    pub nodes: BTreeMap<PathBuf, Node>,
    pub inodes: BTreeMap<PathBuf, (u64, u64)>,
}

impl Snapshot {
    /// This snapshot as a restore leaves it: files lose setuid and setgid.
    pub(crate) fn without_setid(mut self) -> Self {
        for node in self.nodes.values_mut() {
            if let Node::File { mode, .. } = node {
                *mode &= !0o6000;
            }
        }
        self
    }

    /// This snapshot without the directories that are only ancestors of
    /// `layout`'s warming paths, which a restore leaves as the runner has them.
    pub(crate) fn without_ancestors(mut self, layout: &WarmingLayout) -> Self {
        let paths: Vec<_> = layout.warming_paths().collect();
        self.nodes.retain(|node, _| {
            !paths
                .iter()
                .any(|p| *p != node.as_path() && p.starts_with(node))
        });
        self
    }

    /// Every entry under `root` except `skip`, keyed by relative path.
    pub(crate) fn of(root: &Path, skip: &[&str]) -> Self {
        let mut snapshot = Snapshot {
            nodes: BTreeMap::new(),
            inodes: BTreeMap::new(),
        };
        snapshot.visit(root, Path::new(""), skip);
        snapshot
    }

    fn visit(&mut self, root: &Path, rel: &Path, skip: &[&str]) {
        let mut names: Vec<_> = fs::read_dir(root.join(rel))
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        names.sort();
        for name in names {
            let child = rel.join(name);
            if skip.iter().any(|s| Path::new(s) == child) {
                continue;
            }
            let path = root.join(&child);
            let metadata = fs::symlink_metadata(&path).unwrap();
            let mtime = Mtime::of(&metadata);
            let mode = metadata.mode() & 0o7777;
            let node = if metadata.is_dir() {
                self.visit(root, &child, skip);
                Node::Dir { mode, mtime }
            } else if metadata.file_type().is_symlink() {
                Node::Symlink {
                    target: fs::read_link(&path).unwrap(),
                    mtime,
                }
            } else {
                self.inodes
                    .insert(child.clone(), (metadata.dev(), metadata.ino()));
                Node::File {
                    content: fs::read(&path).unwrap(),
                    mode,
                    mtime,
                }
            };
            self.nodes.insert(child, node);
        }
    }

    /// Paths that share an inode, as sorted groups.
    pub(crate) fn link_groups(&self) -> BTreeSet<Vec<PathBuf>> {
        let mut by_inode: BTreeMap<(u64, u64), Vec<PathBuf>> = BTreeMap::new();
        for (path, inode) in &self.inodes {
            by_inode.entry(*inode).or_default().push(path.clone());
        }
        by_inode.into_values().filter(|g| g.len() > 1).collect()
    }
}

/// Asserts that every entry under the owned roots was chowned to the runner
/// user (a hard link through the inode it shares) and nothing else was.
pub(crate) fn assert_ownership(root: &Path, layout: &WarmingLayout, chown: &RecordingChown) {
    let calls = chown.0.lock().unwrap();
    let owned = |rel: &Path| layout.standard_paths().iter().any(|r| rel.starts_with(r));
    let mut chowned = BTreeSet::new();
    for (path, uid, gid) in calls.iter() {
        let rel = path.strip_prefix(root).unwrap().to_path_buf();
        assert_eq!((*uid, *gid), (UID, GID), "{}", rel.display());
        assert!(
            owned(&rel),
            "chowned outside the owned roots: {}",
            rel.display()
        );
        chowned.insert(rel);
    }
    let snapshot = Snapshot::of(root, &[]);
    let chowned_inodes: BTreeSet<_> = chowned
        .iter()
        .filter_map(|p| snapshot.inodes.get(p))
        .collect();
    for path in snapshot.nodes.keys().filter(|p| owned(p)) {
        let via_inode = snapshot
            .inodes
            .get(path)
            .is_some_and(|inode| chowned_inodes.contains(inode));
        assert!(
            chowned.contains(path) || via_inode,
            "not chowned: {}",
            path.display()
        );
    }
    for root_path in layout.standard_paths() {
        if snapshot.nodes.contains_key(root_path) {
            assert!(chowned.contains(root_path), "{}", root_path.display());
        }
    }
}

/// Leftovers a restore must remove: one inside a standard path and one in an
/// additional path.
pub(crate) fn plant_stale(root: &Path) {
    write(
        root,
        "mnt/ephemeral/bazel/stale",
        b"stale",
        0o644,
        mtime(T0, 0),
    );
    write(
        root,
        "mnt/ephemeral/bazel/.hidden",
        b"stale",
        0o644,
        mtime(T0, 0),
    );
    write(root, "opt/extra/stale", b"stale", 0o644, mtime(T0, 0));
}
