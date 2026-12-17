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
    let expected = Snapshot::of(&env.src, &skip).owned_by_runner(&restore_layout);
    let actual = Snapshot::of(&env.dst, &[]);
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
