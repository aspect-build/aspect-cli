//! Format 1 archives built the way the shell archiver built them, restored by the
//! crate.

use std::collections::HashMap;
use std::io::Write;

use sha1::Digest;
use tar::{EntryType, Header};

use super::*;
use crate::Error;
use crate::layout::archive_prefix;
use crate::restore::{RestoreOptions, hex, restore_version};

/// Mirrors the shell archiver: `find -type d` plus every ancestor into `dirs.tgz`,
/// `find -not -type d` split round-robin into `slices` uncompressed tars
/// written with `--owner=0 --group=0 --ignore-failed-read`, a `.sha1` beside
/// each, and the `image_id` and `slice_count` objects.
fn write_v1(src: &Path, layout: &WarmingLayout, bucket: &Path, version: &str, slices: usize) {
    let dir = bucket.join(archive_prefix(version));
    fs::create_dir_all(&dir).unwrap();
    let mut dirs = Vec::new();
    let mut files = Vec::new();
    for path in layout.warming_paths() {
        if fs::symlink_metadata(src.join(path)).is_ok() {
            find(src, path.to_path_buf(), &mut dirs, &mut files);
        }
    }
    let mut ancestors: Vec<PathBuf> = layout
        .warming_paths()
        .filter(|p| src.join(p).exists())
        .flat_map(|p| p.ancestors().map(Path::to_path_buf).collect::<Vec<_>>())
        .filter(|p| !p.as_os_str().is_empty())
        .collect();
    ancestors.sort();
    ancestors.dedup();
    dirs.extend(ancestors);

    for slice in 0..slices {
        let chunk: Vec<&PathBuf> = files.iter().skip(slice).step_by(slices).collect();
        let tar = gnu_tar(src, &chunk);
        put_with_sha1(&dir, &format!("{slice:02}.tar"), &tar);
    }
    let dirs_tar = gnu_tar(src, &dirs.iter().collect::<Vec<_>>());
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    gz.write_all(&dirs_tar).unwrap();
    put_with_sha1(&dir, "dirs.tgz", &gz.finish().unwrap());
    fs::write(dir.join("image_id"), "img-1\n").unwrap();
    fs::write(dir.join("slice_count"), format!("{slices}\n")).unwrap();
    fs::write(dir.join("large_files_manifest.txt"), "1.0M\tsomething\n").unwrap();
}

fn find(root: &Path, rel: PathBuf, dirs: &mut Vec<PathBuf>, files: &mut Vec<PathBuf>) {
    let metadata = fs::symlink_metadata(root.join(&rel)).unwrap();
    if !metadata.is_dir() {
        files.push(rel);
        return;
    }
    dirs.push(rel.clone());
    let mut names: Vec<_> = fs::read_dir(root.join(&rel))
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    names.sort();
    for name in names {
        find(root, rel.join(name), dirs, files);
    }
}

/// A GNU tar of exactly `paths` (no recursion), padded to tar's 10 KiB
/// record. A second path to an inode already in this tar becomes a hard
/// link entry, as GNU tar writes it.
fn gnu_tar(root: &Path, paths: &[&PathBuf]) -> Vec<u8> {
    let mut builder = tar::Builder::new(Vec::new());
    let mut seen: HashMap<(u64, u64), PathBuf> = HashMap::new();
    for rel in paths {
        let abs = root.join(rel);
        let metadata = fs::symlink_metadata(&abs).unwrap();
        let mut header = Header::new_gnu();
        header.set_mode(metadata.mode() & 0o7777);
        header.set_uid(0);
        header.set_gid(0);
        header.set_mtime(metadata.mtime().max(0) as u64);
        header.set_size(0);
        let file_type = metadata.file_type();
        if file_type.is_dir() {
            header.set_entry_type(EntryType::Directory);
            builder.append_data(&mut header, rel, io::empty()).unwrap();
        } else if file_type.is_symlink() {
            header.set_entry_type(EntryType::Symlink);
            builder
                .append_link(&mut header, rel, fs::read_link(&abs).unwrap())
                .unwrap();
        } else if let Some(first) = seen.get(&(metadata.dev(), metadata.ino())) {
            header.set_entry_type(EntryType::Link);
            builder.append_link(&mut header, rel, first).unwrap();
        } else if let Ok(data) = fs::read(&abs) {
            header.set_entry_type(EntryType::Regular);
            header.set_size(data.len() as u64);
            builder
                .append_data(&mut header, rel, data.as_slice())
                .unwrap();
            if metadata.nlink() > 1 {
                seen.insert((metadata.dev(), metadata.ino()), rel.to_path_buf());
            }
        }
    }
    let mut tar = builder.into_inner().unwrap();
    tar.resize(tar.len().div_ceil(10240) * 10240, 0);
    tar
}

fn put_with_sha1(dir: &Path, name: &str, data: &[u8]) {
    fs::write(dir.join(name), data).unwrap();
    let digest = hex(&sha1::Sha1::digest(data));
    fs::write(dir.join(format!("{name}.sha1")), format!("{digest}  -\n")).unwrap();
}

struct Env {
    _scratch: Scratch,
    src: PathBuf,
    dst: PathBuf,
    bucket: PathBuf,
}

fn env(slices: usize) -> Env {
    let scratch = Scratch::new();
    let src = scratch.path().join("src");
    let dst = scratch.path().join("dst");
    let bucket = scratch.path().join("bucket");
    build_tree(&src);
    plant_stale(&dst);
    write_v1(&src, &layout(&src), &bucket, "100", slices);
    Env {
        _scratch: scratch,
        src,
        dst,
        bucket,
    }
}

async fn restore(env: &Env, runner_image_id: Option<&str>) -> crate::Result<()> {
    let options = RestoreOptions {
        runner_image_id: runner_image_id.map(String::from),
        ..RestoreOptions::default()
    };
    restore_version(&store(&env.bucket), &layout(&env.dst), "100", &options)
        .await
        .map(|_| ())
}

/// Format 1 keeps whole, non-negative seconds only.
fn truncate(node: &Node) -> Node {
    let whole = |m: &Mtime| Mtime {
        secs: m.secs.max(0),
        nanos: 0,
    };
    match node {
        Node::File {
            content,
            mode,
            mtime,
        } => Node::File {
            content: content.clone(),
            mode: *mode,
            mtime: whole(mtime),
        },
        Node::Symlink { target, mtime } => Node::Symlink {
            target: target.clone(),
            mtime: whole(mtime),
        },
        Node::Dir { mode, mtime } => Node::Dir {
            mode: *mode,
            mtime: whole(mtime),
        },
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn restores_a_format_1_archive() {
    let env = env(3);
    let restore_layout = layout(&env.dst);
    let chown = Arc::new(RecordingChown::default());
    let options = RestoreOptions {
        runner_image_id: Some("img-1".into()),
        owner: Some(owner(&restore_layout, &chown)),
        ..RestoreOptions::default()
    };
    let report = restore_version(&store(&env.bucket), &restore_layout, "100", &options)
        .await
        .unwrap();
    assert_eq!(report.format, 1);
    assert_eq!(report.counts.slices, 3);
    assert!(report.directories.bytes > 0);

    let skip: Vec<&str> = if is_root() { vec![] } else { vec![UNREADABLE] };
    let expected = Snapshot::of(&env.src, &skip)
        .without_setid()
        .without_ancestors(&restore_layout);
    let actual = Snapshot::of(&env.dst, &[]).without_ancestors(&restore_layout);
    assert_eq!(
        expected.nodes.keys().collect::<Vec<_>>(),
        actual.nodes.keys().collect::<Vec<_>>()
    );
    for (path, node) in &expected.nodes {
        assert_eq!(
            Some(&truncate(node)),
            actual.nodes.get(path),
            "{}",
            path.display()
        );
    }
    assert_ownership(&env.dst, &restore_layout, &chown);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rejects_a_format_1_archive_on_another_image() {
    let env = env(2);
    let err = restore(&env, Some("img-2")).await.unwrap_err();
    assert!(matches!(err, Error::Rejected(_)), "{err}");
    assert!(env.dst.join("mnt/ephemeral/bazel/stale").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rejects_a_format_1_archive_missing_a_slice() {
    let env = env(3);
    let dir = env.bucket.join(archive_prefix("100"));
    fs::remove_file(dir.join("01.tar")).unwrap();
    let err = restore(&env, None).await.unwrap_err();
    assert!(
        err.to_string().contains("built from 3 tar slices but 2"),
        "{err}"
    );
    assert!(env.dst.join("mnt/ephemeral/bazel/stale").exists());

    // Without a recorded count only an empty archive is rejected.
    fs::remove_file(dir.join("slice_count")).unwrap();
    restore(&env, None).await.unwrap();
    for name in ["00.tar", "02.tar"] {
        fs::remove_file(dir.join(name)).unwrap();
    }
    let err = restore(&env, None).await.unwrap_err();
    assert!(err.to_string().contains("no tar slices"), "{err}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fails_on_a_format_1_digest_mismatch() {
    let env = env(2);
    let sha = env.bucket.join(archive_prefix("100")).join("01.tar.sha1");
    fs::write(&sha, format!("{}  -\n", "a".repeat(40))).unwrap();
    match restore(&env, None).await.unwrap_err() {
        Error::Digest { key, algorithm, .. } => {
            assert!(key.ends_with("01.tar"), "{key}");
            assert_eq!(algorithm, "sha1");
        }
        other => panic!("expected a digest mismatch, got {other}"),
    }
}

/// A tar entry: path, type, mode, link target and content.
type Entry<'a> = (&'a str, EntryType, u32, Option<&'a Path>, &'a [u8]);

/// One uncompressed slice of `entries` and an empty `dirs.tgz`.
fn write_entries(bucket: &Path, entries: &[Entry]) {
    fn tar_of(entries: &[Entry]) -> Vec<u8> {
        let mut builder = tar::Builder::new(Vec::new());
        for (path, kind, mode, target, data) in entries {
            let mut header = Header::new_gnu();
            header.set_mode(*mode);
            header.set_mtime(1);
            header.set_entry_type(*kind);
            header.set_size(data.len() as u64);
            match target {
                Some(target) => builder.append_link(&mut header, path, target).unwrap(),
                None => builder.append_data(&mut header, path, *data).unwrap(),
            }
        }
        builder.into_inner().unwrap()
    }
    write_slice(bucket, &tar_of(entries));
}

/// One uncompressed slice holding `tar` and an empty `dirs.tgz`.
fn write_slice(bucket: &Path, tar: &[u8]) {
    let dir = bucket.join(archive_prefix("100"));
    fs::create_dir_all(&dir).unwrap();
    put_with_sha1(&dir, "00.tar", tar);
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    gz.write_all(&tar::Builder::new(Vec::new()).into_inner().unwrap())
        .unwrap();
    put_with_sha1(&dir, "dirs.tgz", &gz.finish().unwrap());
    fs::write(dir.join("slice_count"), "1\n").unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn nothing_is_written_through_a_restored_symlink() {
    let scratch = Scratch::new();
    let dst = scratch.path().join("dst");
    let outside = scratch.path().join("outside");
    fs::create_dir_all(&outside).unwrap();
    fs::set_permissions(&outside, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(outside.join("shadow"), b"secret").unwrap();
    fs::create_dir_all(dst.join("mnt/ephemeral/bazel")).unwrap();
    fs::create_dir_all(dst.join("opt")).unwrap();
    fs::set_permissions(dst.join("opt"), fs::Permissions::from_mode(0o755)).unwrap();
    let bucket = scratch.path().join("bucket");
    write_entries(
        &bucket,
        &[
            ("opt", EntryType::Directory, 0o777, None, b""),
            (
                "mnt/ephemeral/bazel/d",
                EntryType::Directory,
                0o777,
                None,
                b"",
            ),
            (
                "mnt/ephemeral/bazel/d",
                EntryType::Symlink,
                0o777,
                Some(&outside),
                b"",
            ),
            (
                "mnt/ephemeral/bazel/x",
                EntryType::Symlink,
                0o777,
                Some(&outside),
                b"",
            ),
            (
                "mnt/ephemeral/bazel/x/pwned",
                EntryType::Regular,
                0o644,
                None,
                b"pwned",
            ),
            (
                "mnt/ephemeral/bazel/sh",
                EntryType::Link,
                0o644,
                Some(Path::new("mnt/ephemeral/bazel/x/shadow")),
                b"",
            ),
        ],
    );
    let result = restore_version(
        &store(&bucket),
        &layout(&dst),
        "100",
        &RestoreOptions::default(),
    )
    .await;
    assert!(result.is_err());
    assert!(!outside.join("pwned").exists());
    assert_eq!(fs::metadata(outside.join("shadow")).unwrap().nlink(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_ancestors_of_the_warming_paths_keep_the_runners_mode_and_mtime() {
    let scratch = Scratch::new();
    let dst = scratch.path().join("dst");
    fs::create_dir_all(dst.join("mnt/ephemeral/bazel")).unwrap();
    fs::create_dir_all(dst.join("opt")).unwrap();
    let ancestors = ["mnt", "mnt/ephemeral", "opt"];
    for dir in ancestors {
        fs::set_permissions(dst.join(dir), fs::Permissions::from_mode(0o755)).unwrap();
    }
    let before: Vec<_> = ancestors
        .iter()
        .map(|dir| fs::metadata(dst.join(dir)).unwrap().modified().unwrap())
        .collect();
    let bucket = scratch.path().join("bucket");
    write_entries(
        &bucket,
        &[
            ("mnt", EntryType::Directory, 0o777, None, b""),
            ("mnt/ephemeral", EntryType::Directory, 0o777, None, b""),
            ("opt", EntryType::Directory, 0o777, None, b""),
            (
                "mnt/ephemeral/bazel/f",
                EntryType::Regular,
                0o644,
                None,
                b"f",
            ),
        ],
    );
    restore_version(
        &store(&bucket),
        &layout(&dst),
        "100",
        &RestoreOptions::default(),
    )
    .await
    .unwrap();
    assert_eq!(fs::read(dst.join("mnt/ephemeral/bazel/f")).unwrap(), b"f");
    for (dir, before) in ancestors.iter().zip(before) {
        let metadata = fs::metadata(dst.join(dir)).unwrap();
        assert_eq!(metadata.permissions().mode() & 0o7777, 0o755, "{dir}");
        assert_eq!(metadata.modified().unwrap(), before, "{dir}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_directory_mode_is_not_applied_through_the_symlink_that_replaced_it() {
    let scratch = Scratch::new();
    let dst = scratch.path().join("dst");
    let outside = scratch.path().join("outside");
    fs::create_dir_all(&outside).unwrap();
    fs::set_permissions(&outside, fs::Permissions::from_mode(0o755)).unwrap();
    fs::create_dir_all(dst.join("mnt/ephemeral/bazel")).unwrap();
    let bucket = scratch.path().join("bucket");
    write_entries(
        &bucket,
        &[
            (
                "mnt/ephemeral/bazel/d",
                EntryType::Directory,
                0o777,
                None,
                b"",
            ),
            (
                "mnt/ephemeral/bazel/d",
                EntryType::Symlink,
                0o777,
                Some(&outside),
                b"",
            ),
        ],
    );
    restore_version(
        &store(&bucket),
        &layout(&dst),
        "100",
        &RestoreOptions::default(),
    )
    .await
    .unwrap();
    assert_eq!(
        fs::read_link(dst.join("mnt/ephemeral/bazel/d")).unwrap(),
        outside
    );
    let mode = fs::metadata(&outside).unwrap().permissions().mode() & 0o7777;
    assert_eq!(mode, 0o755);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_symlink_in_place_of_a_warming_path_is_not_restored() {
    let scratch = Scratch::new();
    let dst = scratch.path().join("dst");
    let outside = scratch.path().join("outside");
    fs::create_dir_all(&outside).unwrap();
    fs::write(outside.join("victim"), b"v").unwrap();
    fs::create_dir_all(dst.join("mnt/ephemeral/bazel")).unwrap();
    let bucket = scratch.path().join("bucket");
    write_entries(
        &bucket,
        &[
            (
                "mnt/ephemeral/bazel",
                EntryType::Symlink,
                0o777,
                Some(&outside),
                b"",
            ),
            (
                "mnt/ephemeral/bazel/kept",
                EntryType::Regular,
                0o644,
                None,
                b"k",
            ),
        ],
    );
    let report = restore_version(
        &store(&bucket),
        &layout(&dst),
        "100",
        &RestoreOptions::default(),
    )
    .await
    .unwrap();
    assert_eq!(report.counts.skipped, 1);
    assert!(dst.join("mnt/ephemeral/bazel").is_dir());
    assert!(
        !fs::symlink_metadata(dst.join("mnt/ephemeral/bazel"))
            .unwrap()
            .file_type()
            .is_symlink()
    );
    // A later clear empties the real directory, never the symlink's target.
    crate::restore::clear_warming_paths(&layout(&dst)).unwrap();
    assert!(outside.join("victim").exists());
}

#[test]
fn clearing_refuses_a_standard_path_that_is_a_symlink() {
    let scratch = Scratch::new();
    let dst = scratch.path().join("dst");
    let outside = scratch.path().join("outside");
    fs::create_dir_all(&outside).unwrap();
    fs::write(outside.join("victim"), b"v").unwrap();
    fs::create_dir_all(dst.join("mnt/ephemeral")).unwrap();
    std::os::unix::fs::symlink(&outside, dst.join("mnt/ephemeral/bazel")).unwrap();
    let err = crate::restore::clear_warming_paths(&layout(&dst)).unwrap_err();
    assert!(err.to_string().contains("is a symlink"), "{err}");
    assert!(outside.join("victim").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_archive_with_nothing_in_the_warming_paths_is_rejected() {
    let scratch = Scratch::new();
    let dst = scratch.path().join("dst");
    let bucket = scratch.path().join("bucket");
    write_entries(
        &bucket,
        &[(
            "data/ephemeral/bazel/f",
            EntryType::Regular,
            0o644,
            None,
            b"f",
        )],
    );
    let err = restore_version(
        &store(&bucket),
        &layout(&dst),
        "100",
        &RestoreOptions::default(),
    )
    .await
    .unwrap_err();
    assert!(
        err.to_string().contains("none of the archive's 1 entries"),
        "{err}"
    );
}

fn nested_layout(dst: &Path) -> WarmingLayout {
    WarmingLayout::new(
        STORAGE,
        STANDARD,
        "/opt/a/b/c, /opt/a, /mnt/ephemeral/caches",
    )
    .unwrap()
    .with_root(dst)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn only_directories_stand_at_standard_paths_and_ancestors_of_warming_paths() {
    let scratch = Scratch::new();
    let dst = scratch.path().join("dst");
    let outside = scratch.path().join("outside");
    fs::create_dir_all(outside.join("c")).unwrap();
    fs::write(outside.join("c/victim"), b"v").unwrap();
    let bucket = scratch.path().join("bucket");
    write_entries(
        &bucket,
        &[
            ("opt/a/b", EntryType::Symlink, 0o777, Some(&outside), b""),
            (
                "mnt/ephemeral/caches/repository",
                EntryType::Symlink,
                0o777,
                Some(&outside),
                b"",
            ),
            ("mnt/ephemeral/bazel", EntryType::Regular, 0o644, None, b"f"),
            ("opt/a/kept", EntryType::Regular, 0o644, None, b"k"),
        ],
    );
    let layout = nested_layout(&dst);
    let report = restore_version(&store(&bucket), &layout, "100", &RestoreOptions::default())
        .await
        .unwrap();
    assert_eq!(report.counts.skipped, 3);
    assert_eq!(report.counts.files, 1);
    for path in [
        "opt/a/b",
        "mnt/ephemeral/caches/repository",
        "mnt/ephemeral/bazel",
    ] {
        let meta = fs::symlink_metadata(dst.join(path));
        assert!(meta.is_err() || meta.unwrap().is_dir(), "{path}");
    }
    crate::restore::clear_warming_paths(&layout).unwrap();
    assert!(outside.join("c/victim").exists());
}

#[test]
fn clearing_skips_a_path_nested_in_another() {
    let scratch = Scratch::new();
    let dst = scratch.path().join("dst");
    let outside = scratch.path().join("outside");
    fs::create_dir_all(outside.join("c")).unwrap();
    fs::write(outside.join("c/victim"), b"v").unwrap();
    fs::create_dir_all(dst.join("opt/a")).unwrap();
    std::os::unix::fs::symlink(&outside, dst.join("opt/a/b")).unwrap();
    crate::restore::clear_warming_paths(&nested_layout(&dst)).unwrap();
    assert!(outside.join("c/victim").exists());
    assert!(fs::symlink_metadata(dst.join("opt/a/b")).is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_symlink_at_an_additional_path_is_restored() {
    let scratch = Scratch::new();
    let dst = scratch.path().join("dst");
    let bucket = scratch.path().join("bucket");
    write_entries(
        &bucket,
        &[(
            "opt/extra",
            EntryType::Symlink,
            0o777,
            Some(Path::new("/srv/extra")),
            b"",
        )],
    );
    restore_version(
        &store(&bucket),
        &layout(&dst),
        "100",
        &RestoreOptions::default(),
    )
    .await
    .unwrap();
    assert_eq!(
        fs::read_link(dst.join("opt/extra")).unwrap(),
        Path::new("/srv/extra")
    );
    crate::restore::clear_warming_paths(&layout(&dst)).unwrap();
    assert!(fs::symlink_metadata(dst.join("opt/extra")).is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn restored_files_lose_setuid_and_setgid_everywhere() {
    let scratch = Scratch::new();
    let dst = scratch.path().join("dst");
    let bucket = scratch.path().join("bucket");
    write_entries(
        &bucket,
        &[
            (
                "opt/extra/suid",
                EntryType::Regular,
                0o6755,
                None,
                b"#!/bin/sh\n",
            ),
            (
                "mnt/ephemeral/bazel/sh",
                EntryType::Link,
                0o6755,
                Some(Path::new("opt/extra/suid")),
                b"",
            ),
        ],
    );
    restore_version(
        &store(&bucket),
        &layout(&dst),
        "100",
        &RestoreOptions::default(),
    )
    .await
    .unwrap();
    let mode = fs::metadata(dst.join("opt/extra/suid"))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o7777, 0o755);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_hard_link_to_a_symlink_restores_as_a_symlink() {
    let scratch = Scratch::new();
    let dst = scratch.path().join("dst");
    let bucket = scratch.path().join("bucket");
    write_entries(
        &bucket,
        &[
            (
                "mnt/ephemeral/bazel/f",
                EntryType::Regular,
                0o644,
                None,
                b"f",
            ),
            (
                "mnt/ephemeral/bazel/l1",
                EntryType::Symlink,
                0o777,
                Some(Path::new("f")),
                b"",
            ),
            (
                "mnt/ephemeral/bazel/l2",
                EntryType::Link,
                0o777,
                Some(Path::new("mnt/ephemeral/bazel/l1")),
                b"",
            ),
            (
                "mnt/ephemeral/bazel/d/l3",
                EntryType::Link,
                0o777,
                Some(Path::new("mnt/ephemeral/bazel/l1")),
                b"",
            ),
        ],
    );
    let report = restore_version(
        &store(&bucket),
        &layout(&dst),
        "100",
        &RestoreOptions::default(),
    )
    .await
    .unwrap();
    assert_eq!(report.counts.symlinks, 3);
    assert_eq!(
        fs::read_link(dst.join("mnt/ephemeral/bazel/d/l3")).unwrap(),
        Path::new("f")
    );
    assert_eq!(
        fs::read_link(dst.join("mnt/ephemeral/bazel/l2")).unwrap(),
        Path::new("f")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn restored_directories_lose_setuid_and_setgid() {
    let scratch = Scratch::new();
    let dst = scratch.path().join("dst");
    let bucket = scratch.path().join("bucket");
    write_entries(
        &bucket,
        &[
            ("opt/extra/d", EntryType::Directory, 0o6777, None, b""),
            (
                "mnt/ephemeral/bazel/d",
                EntryType::Directory,
                0o2777,
                None,
                b"",
            ),
        ],
    );
    restore_version(
        &store(&bucket),
        &layout(&dst),
        "100",
        &RestoreOptions::default(),
    )
    .await
    .unwrap();
    let mode = |p: &str| fs::metadata(dst.join(p)).unwrap().permissions().mode() & 0o7777;
    assert_eq!(mode("opt/extra/d"), 0o777);
    assert_eq!(mode("mnt/ephemeral/bazel/d"), 0o777);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_directory_listed_twice_counts_once() {
    let scratch = Scratch::new();
    let dst = scratch.path().join("dst");
    let bucket = scratch.path().join("bucket");
    write_entries(
        &bucket,
        &[
            (
                "mnt/ephemeral/bazel/d",
                EntryType::Directory,
                0o755,
                None,
                b"",
            ),
            (
                "mnt/ephemeral/bazel/d",
                EntryType::Directory,
                0o700,
                None,
                b"",
            ),
        ],
    );
    let report = restore_version(
        &store(&bucket),
        &layout(&dst),
        "100",
        &RestoreOptions::default(),
    )
    .await
    .unwrap();
    assert_eq!(report.counts.directories, 1);
    let mode = fs::metadata(dst.join("mnt/ephemeral/bazel/d"))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o7777, 0o700);
}

#[test]
fn a_standard_path_that_is_a_symlink_is_unusable() {
    let scratch = Scratch::new();
    let dst = scratch.path().join("dst");
    fs::create_dir_all(dst.join("mnt/ephemeral")).unwrap();
    std::os::unix::fs::symlink(scratch.path(), dst.join("mnt/ephemeral/bazel")).unwrap();
    let err = layout(&dst).check_host().unwrap_err();
    assert!(err.to_string().contains("is a symlink"), "{err}");
    fs::remove_file(dst.join("mnt/ephemeral/bazel")).unwrap();
    layout(&dst).check_host().unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn long_names_and_link_targets_restore() {
    let scratch = Scratch::new();
    let dst = scratch.path().join("dst");
    fs::create_dir_all(dst.join("mnt/ephemeral/bazel")).unwrap();
    let bucket = scratch.path().join("bucket");
    let file = format!("mnt/ephemeral/bazel/{}", "f".repeat(150));
    let link = format!("mnt/ephemeral/bazel/{}", "l".repeat(150));
    let target = PathBuf::from("t".repeat(200));
    write_entries(
        &bucket,
        &[
            (&file, EntryType::Regular, 0o644, None, b"x"),
            (&link, EntryType::Symlink, 0o777, Some(&target), b""),
        ],
    );
    restore_version(
        &store(&bucket),
        &layout(&dst),
        "100",
        &RestoreOptions::default(),
    )
    .await
    .unwrap();
    assert_eq!(fs::read(dst.join(&file)).unwrap(), b"x");
    assert_eq!(fs::read_link(dst.join(&link)).unwrap(), target);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_oversized_tar_record_is_refused_before_it_is_read() {
    use crate::extract::{MAX_LONG_NAME, MAX_PAX};
    for (kind, size) in [
        (EntryType::GNULongName, MAX_LONG_NAME + 1),
        (EntryType::GNULongLink, MAX_LONG_NAME + 1),
        (EntryType::XHeader, MAX_PAX + 1),
    ] {
        let scratch = Scratch::new();
        let dst = scratch.path().join("dst");
        fs::create_dir_all(dst.join("mnt/ephemeral/bazel")).unwrap();
        let bucket = scratch.path().join("bucket");
        // The header alone: the record's declared bytes never arrive.
        let mut header = Header::new_gnu();
        header.set_path("././@LongLink").unwrap();
        header.set_entry_type(kind);
        header.set_size(size);
        header.set_cksum();
        write_slice(&bucket, header.as_bytes());
        let err = restore_version(
            &store(&bucket),
            &layout(&dst),
            "100",
            &RestoreOptions::default(),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("larger than"), "{kind:?}: {err}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_oversized_digest_object_is_not_read() {
    let scratch = Scratch::new();
    let dst = scratch.path().join("dst");
    fs::create_dir_all(dst.join("mnt/ephemeral/bazel")).unwrap();
    let bucket = scratch.path().join("bucket");
    write_entries(
        &bucket,
        &[(
            "mnt/ephemeral/bazel/f",
            EntryType::Regular,
            0o644,
            None,
            b"x",
        )],
    );
    let sha1 = bucket.join(archive_prefix("100")).join("00.tar.sha1");
    let mut text = fs::read_to_string(&sha1).unwrap();
    text.push_str(&" ".repeat(65 << 10));
    fs::write(&sha1, text).unwrap();
    let err = restore_version(
        &store(&bucket),
        &layout(&dst),
        "100",
        &RestoreOptions::default(),
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("larger than"), "{err}");
}

/// A PAX record line, whose length counts itself.
fn pax_record(key: &str, value: &str) -> Vec<u8> {
    let body = format!(" {key}={value}\n");
    let mut len = body.len() + 1;
    while format!("{len}{body}").len() != len {
        len += 1;
    }
    format!("{len}{body}").into_bytes()
}

/// Appends a raw entry: `kind` at `path` with `link` and `data`, preceded by
/// a PAX record of `pax` when given.
fn raw_entry(
    builder: &mut tar::Builder<Vec<u8>>,
    path: &str,
    kind: EntryType,
    link: Option<&str>,
    data: &[u8],
    pax: &[(&str, &str)],
) {
    if !pax.is_empty() {
        let record: Vec<u8> = pax.iter().flat_map(|(k, v)| pax_record(k, v)).collect();
        let mut header = Header::new_ustar();
        header.set_path("PaxHeader").unwrap();
        header.set_entry_type(EntryType::XHeader);
        header.set_size(record.len() as u64);
        header.set_cksum();
        builder.append(&header, record.as_slice()).unwrap();
    }
    let mut header = Header::new_gnu();
    header.set_path(path).unwrap();
    header.set_entry_type(kind);
    header.set_mode(0o644);
    header.set_mtime(1);
    header.set_size(data.len() as u64);
    if let Some(link) = link {
        header.set_link_name(link).unwrap();
    }
    header.set_cksum();
    builder.append(&header, data).unwrap();
}

/// Restores `tar` as version 100 onto a root holding `etc/secret`.
async fn restore_raw(tar: Vec<u8>) -> (Scratch, PathBuf, crate::Result<()>) {
    let scratch = Scratch::new();
    let dst = scratch.path().join("dst");
    fs::create_dir_all(dst.join("mnt/ephemeral/bazel")).unwrap();
    fs::create_dir_all(dst.join("etc")).unwrap();
    fs::write(dst.join("etc/secret"), b"secret").unwrap();
    let bucket = scratch.path().join("bucket");
    write_slice(&bucket, &tar);
    let result = restore_version(
        &store(&bucket),
        &layout(&dst),
        "100",
        &RestoreOptions::default(),
    )
    .await
    .map(|_| ());
    (scratch, dst, result)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pax_path_or_linkpath_outside_the_warming_paths_is_skipped() {
    let mut builder = tar::Builder::new(Vec::new());
    raw_entry(
        &mut builder,
        "mnt/ephemeral/bazel/kept",
        EntryType::Regular,
        None,
        b"k",
        &[],
    );
    // In scope by its header name, outside by its PAX path.
    raw_entry(
        &mut builder,
        "mnt/ephemeral/bazel/f",
        EntryType::Regular,
        None,
        b"planted",
        &[("path", "etc/planted")],
    );
    // A hard link whose PAX linkpath names a file outside.
    raw_entry(
        &mut builder,
        "mnt/ephemeral/bazel/h",
        EntryType::Link,
        Some("mnt/ephemeral/bazel/kept"),
        b"",
        &[("linkpath", "etc/secret")],
    );
    let (_scratch, dst, result) = restore_raw(builder.into_inner().unwrap()).await;
    result.unwrap();
    assert!(!dst.join("etc/planted").exists());
    assert!(!dst.join("mnt/ephemeral/bazel/f").exists());
    assert!(!dst.join("mnt/ephemeral/bazel/h").exists());
    assert_eq!(fs::metadata(dst.join("etc/secret")).unwrap().nlink(), 1);
    assert_eq!(
        fs::read(dst.join("mnt/ephemeral/bazel/kept")).unwrap(),
        b"k"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn malformed_tar_records_are_refused() {
    let sparse = {
        let mut builder = tar::Builder::new(Vec::new());
        raw_entry(
            &mut builder,
            "mnt/ephemeral/bazel/s",
            EntryType::GNUSparse,
            None,
            b"",
            &[],
        );
        builder.into_inner().unwrap()
    };
    let repeated = {
        let mut builder = tar::Builder::new(Vec::new());
        let record = pax_record("path", "mnt/ephemeral/bazel/x");
        for _ in 0..2 {
            let mut header = Header::new_ustar();
            header.set_path("PaxHeader").unwrap();
            header.set_entry_type(EntryType::XHeader);
            header.set_size(record.len() as u64);
            header.set_cksum();
            builder.append(&header, record.as_slice()).unwrap();
        }
        raw_entry(
            &mut builder,
            "mnt/ephemeral/bazel/x",
            EntryType::Regular,
            None,
            b"x",
            &[],
        );
        builder.into_inner().unwrap()
    };
    let trailing = {
        let mut builder = tar::Builder::new(Vec::new());
        raw_entry(
            &mut builder,
            "mnt/ephemeral/bazel/x",
            EntryType::Regular,
            None,
            b"x",
            &[],
        );
        let record = pax_record("path", "mnt/ephemeral/bazel/y");
        let mut header = Header::new_ustar();
        header.set_path("PaxHeader").unwrap();
        header.set_entry_type(EntryType::XHeader);
        header.set_size(record.len() as u64);
        header.set_cksum();
        builder.append(&header, record.as_slice()).unwrap();
        builder.into_inner().unwrap()
    };
    for (name, tar, expected) in [
        ("sparse", sparse, "sparse"),
        ("repeated", repeated, "two tar"),
        ("trailing", trailing, "ends with records"),
    ] {
        let (_scratch, _dst, result) = restore_raw(tar).await;
        let err = result.unwrap_err().to_string();
        assert!(err.contains(expected), "{name}: {err}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn symlinks_are_created_deepest_first() {
    // Shallowest first, `x` would become a symlink before `x/planted` is
    // created, and `planted` would land in `outside`.
    let scratch = Scratch::new();
    let dst = scratch.path().join("dst");
    let outside = scratch.path().join("outside");
    fs::create_dir_all(&outside).unwrap();
    fs::create_dir_all(dst.join("mnt/ephemeral/bazel")).unwrap();
    let bucket = scratch.path().join("bucket");
    write_entries(
        &bucket,
        &[
            (
                "mnt/ephemeral/bazel/x",
                EntryType::Symlink,
                0o777,
                Some(&outside),
                b"",
            ),
            (
                "mnt/ephemeral/bazel/x/planted",
                EntryType::Symlink,
                0o777,
                Some(Path::new("/payload")),
                b"",
            ),
        ],
    );
    let _ = restore_version(
        &store(&bucket),
        &layout(&dst),
        "100",
        &RestoreOptions::default(),
    )
    .await;
    assert!(fs::symlink_metadata(outside.join("planted")).is_err());
}

#[test]
fn system_chown_does_not_follow_a_symlink() {
    use std::os::unix::fs::MetadataExt;

    use crate::restore::{Chown, SystemChown};
    let scratch = Scratch::new();
    let link = scratch.path().join("link");
    std::os::unix::fs::symlink(scratch.path().join("missing"), &link).unwrap();
    let owner = fs::metadata(scratch.path()).unwrap();
    // Following the dangling link would fail with ENOENT.
    SystemChown.lchown(&link, owner.uid(), owner.gid()).unwrap();
}
