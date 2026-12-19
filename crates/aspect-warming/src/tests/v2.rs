use super::*;
use crate::archive::{ArchiveOptions, ArchiveReport, DEDUP_MIN_SIZE, SLICE_COUNT, archive};
use crate::fallback::{Pointer, restore_with_fallback};
use crate::layout::{CACHE_POINTER, CACHE_POINTER_PREV, MANIFEST, archive_prefix};
use crate::manifest::Manifest;
use crate::restore::{RestoreOptions, restore_version};
use crate::store::Store;
use crate::{CloneMode, Error};

struct Env {
    _scratch: Scratch,
    src: PathBuf,
    dst: PathBuf,
    bucket: PathBuf,
}

fn env() -> Env {
    let scratch = Scratch::new();
    let src = scratch.path().join("src");
    let dst = scratch.path().join("dst");
    let bucket = scratch.path().join("bucket");
    build_tree(&src);
    plant_stale(&dst);
    Env {
        _scratch: scratch,
        src,
        dst,
        bucket,
    }
}

async fn archive_as(env: &Env, version: &str, options: &ArchiveOptions) -> ArchiveReport {
    archive(&store(&env.bucket), &layout(&env.src), version, options)
        .await
        .unwrap()
}

fn read_manifest(env: &Env, version: &str) -> Manifest {
    let path = env.bucket.join(archive_prefix(version)).join(MANIFEST);
    Manifest::decode(&fs::read(path).unwrap()).unwrap()
}

fn unreadable_skips() -> Vec<&'static str> {
    if is_root() { vec![] } else { vec![UNREADABLE] }
}

async fn round_trip(clone_mode: CloneMode) {
    let env = env();
    let report = archive_as(&env, "100", &ArchiveOptions::default()).await;
    let manifest = read_manifest(&env, "100");

    assert_eq!(manifest.slices.len(), SLICE_COUNT);
    // big_a has four copies beyond its source, big_b one in an additional
    // path, and the hard-linked hl_a/hl_b duplicates d_copy.
    assert_eq!(
        report.totals.duplicate_files, 6,
        "{:#?}",
        manifest.duplicates
    );
    assert!(manifest.duplicates.iter().all(|d| d.size >= DEDUP_MIN_SIZE));
    let hl = manifest
        .duplicates
        .iter()
        .find(|d| d.path.as_path().ends_with("hl_a"))
        .expect("hl_a is a duplicate");
    assert_eq!(hl.links.len(), 1);
    assert_eq!(report.totals.hard_links, 3);
    assert_eq!(report.totals.skipped_unreadable, u64::from(!is_root()));

    let restore_layout = layout(&env.dst);
    let chown = Arc::new(RecordingChown::default());
    let options = RestoreOptions {
        owner: Some(owner(&restore_layout, &chown)),
        clone_mode,
        ..RestoreOptions::default()
    };
    let restored = restore_version(&store(&env.bucket), &restore_layout, "100", &options)
        .await
        .unwrap();
    assert_eq!(restored.format, 2);
    assert_eq!(restored.counts.slices, manifest.slices.len() as u64);
    assert_eq!(restored.counts.duplicates, 6);
    assert_eq!(restored.counts.reflinked + restored.counts.copied, 6);
    if clone_mode == CloneMode::Copy {
        assert_eq!(restored.counts.copied, 6);
    }
    assert_eq!(restored.slices.bytes, report.slices.bytes);

    let expected = Snapshot::of(&env.src, &unreadable_skips())
        .without_setid()
        .without_ancestors(&restore_layout);
    let actual = Snapshot::of(&env.dst, &[]).without_ancestors(&restore_layout);
    assert_eq!(
        expected.nodes.keys().collect::<Vec<_>>(),
        actual.nodes.keys().collect::<Vec<_>>()
    );
    for (path, node) in &expected.nodes {
        assert_eq!(Some(node), actual.nodes.get(path), "{}", path.display());
    }
    assert_eq!(expected.link_groups(), actual.link_groups());
    assert_ownership(&env.dst, &restore_layout, &chown);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn round_trip_restores_the_tree_exactly() {
    round_trip(CloneMode::Reflink).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn round_trip_with_copied_duplicates() {
    round_trip(CloneMode::Copy).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn archive_does_not_depend_on_concurrency() {
    let env = env();
    let one = ArchiveOptions {
        concurrency: 1,
        ..ArchiveOptions::default()
    };
    let many = ArchiveOptions {
        concurrency: 8,
        ..ArchiveOptions::default()
    };
    archive_as(&env, "100", &one).await;
    archive_as(&env, "200", &many).await;
    assert_eq!(read_manifest(&env, "100"), read_manifest(&env, "200"));
}

/// Asserts the planted leftovers are still there, so nothing was cleared.
fn assert_untouched(env: &Env) {
    assert!(env.dst.join("mnt/ephemeral/bazel/stale").exists());
    assert!(env.dst.join("opt/extra/stale").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn restores_only_the_runners_warming_paths() {
    let env = env();
    archive_as(&env, "100", &ArchiveOptions::default()).await;
    // The warming set no longer names /opt/extra, which the archive holds.
    let narrower = crate::layout::WarmingLayout::new(
        crate::tests::STORAGE,
        crate::tests::STANDARD,
        "/opt/missing",
    )
    .unwrap()
    .with_root(&env.dst);
    let report = restore_version(
        &store(&env.bucket),
        &narrower,
        "100",
        &RestoreOptions::default(),
    )
    .await
    .unwrap();
    assert!(env.dst.join("mnt/ephemeral/bazel/big_a").is_file());
    assert!(!env.dst.join("mnt/ephemeral/bazel/stale").exists());
    assert!(!env.dst.join("opt/extra/b_copy").exists());
    assert!(!env.dst.join("opt/extra/sub").exists());
    // Not a warming path any more, so not cleared either.
    assert!(env.dst.join("opt/extra/stale").exists());
    assert!(report.counts.skipped >= 2, "{:?}", report.counts);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rejects_a_missing_slice_before_clearing() {
    let env = env();
    archive_as(&env, "100", &ArchiveOptions::default()).await;
    fs::remove_file(env.bucket.join(archive_prefix("100")).join("05.tar.zst")).unwrap();
    let err = restore_version(
        &store(&env.bucket),
        &layout(&env.dst),
        "100",
        &RestoreOptions::default(),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, Error::Rejected(_)), "{err}");
    assert!(err.to_string().contains("05.tar.zst is missing"), "{err}");
    assert_untouched(&env);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn checks_the_image_id() {
    let env = env();
    let options = ArchiveOptions {
        image_id: Some("ami-1".into()),
        ..ArchiveOptions::default()
    };
    archive_as(&env, "100", &options).await;
    let restore = |runner: Option<&str>| {
        let options = RestoreOptions {
            runner_image_id: runner.map(String::from),
            ..RestoreOptions::default()
        };
        let store = store(&env.bucket);
        let layout = layout(&env.dst);
        async move { restore_version(&store, &layout, "100", &options).await }
    };
    let err = restore(Some("ami-2")).await.unwrap_err();
    assert!(matches!(err, Error::Rejected(_)), "{err}");
    assert!(err.to_string().contains("'ami-1'"), "{err}");
    assert_untouched(&env);
    restore(Some("ami-1")).await.unwrap();
    restore(None).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fails_on_a_digest_mismatch() {
    let env = env();
    archive_as(&env, "100", &ArchiveOptions::default()).await;
    let mut manifest = read_manifest(&env, "100");
    manifest.slices[3].sha256 = "0".repeat(64);
    store(&env.bucket)
        .put(
            &format!("{}{MANIFEST}", archive_prefix("100")),
            manifest.encode().unwrap().into(),
        )
        .await
        .unwrap();
    let err = restore_version(
        &store(&env.bucket),
        &layout(&env.dst),
        "100",
        &RestoreOptions::default(),
    )
    .await
    .unwrap_err();
    match err {
        Error::Digest { key, algorithm, .. } => {
            assert!(key.ends_with("03.tar.zst"), "{key}");
            assert_eq!(algorithm, "sha256");
        }
        other => panic!("expected a digest mismatch, got {other}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fails_on_a_corrupt_slice() {
    let env = env();
    archive_as(&env, "100", &ArchiveOptions::default()).await;
    let manifest = read_manifest(&env, "100");
    let largest = manifest
        .slices
        .iter()
        .max_by_key(|s| s.compressed_size)
        .unwrap();
    let path = env.bucket.join(archive_prefix("100")).join(&largest.name);
    let mut bytes = fs::read(&path).unwrap();
    let middle = bytes.len() / 2;
    bytes[middle] ^= 0xff;
    fs::write(&path, bytes).unwrap();
    restore_version(
        &store(&env.bucket),
        &layout(&env.dst),
        "100",
        &RestoreOptions::default(),
    )
    .await
    .unwrap_err();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn falls_back_to_the_previous_archive_then_cold() {
    let env = env();
    let bucket = store(&env.bucket);
    archive_as(&env, "100", &ArchiveOptions::default()).await;
    archive_as(&env, "200", &ArchiveOptions::default()).await;
    bucket.put(CACHE_POINTER, "200\n".into()).await.unwrap();
    bucket
        .put(CACHE_POINTER_PREV, "100\n".into())
        .await
        .unwrap();
    fs::remove_file(env.bucket.join(archive_prefix("200")).join("00.tar.zst")).unwrap();

    let restore_layout = layout(&env.dst);
    let result = restore_with_fallback(&bucket, &restore_layout, &RestoreOptions::default()).await;
    assert_eq!(result.outcome.exit_code, 10);
    assert_eq!(result.outcome.restored, Some(Pointer::Previous));
    assert_eq!(result.version.as_deref(), Some("100"));
    assert_eq!(result.failures.len(), 1);
    assert_eq!(result.failures[0].version.as_deref(), Some("200"));
    assert!(env.dst.join("mnt/ephemeral/bazel/big_a").exists());

    fs::remove_file(env.bucket.join(archive_prefix("100")).join("00.tar.zst")).unwrap();
    let result = restore_with_fallback(&bucket, &restore_layout, &RestoreOptions::default()).await;
    assert_eq!(result.outcome.exit_code, 24);
    assert_eq!(result.clear_error, None);
    assert_eq!(
        fs::read_dir(env.dst.join("mnt/ephemeral/bazel"))
            .unwrap()
            .count(),
        0
    );
    assert_eq!(fs::read_dir(env.dst.join("opt/extra")).unwrap().count(), 0);
}

#[test]
fn clearing_keeps_an_additional_directory_and_empties_it() {
    let scratch = Scratch::new();
    let layout = layout(scratch.path());
    let extra = scratch.path().join(&layout.additional_paths()[0]);
    fs::create_dir_all(extra.join("sub")).unwrap();
    fs::write(extra.join("sub/file"), b"x").unwrap();
    fs::write(extra.join(".hidden"), b"x").unwrap();

    crate::restore::clear_warming_paths(&layout).unwrap();
    assert!(extra.is_dir());
    assert_eq!(fs::read_dir(&extra).unwrap().count(), 0);
}

#[test]
fn clearing_removes_an_additional_symlink_or_file_without_following_it() {
    let scratch = Scratch::new();
    let target = scratch.path().join("shared");
    fs::create_dir_all(&target).unwrap();
    fs::write(target.join("keep"), b"x").unwrap();
    let layout = WarmingLayout::new(STORAGE, STANDARD, "/opt/link, /opt/file")
        .unwrap()
        .with_root(scratch.path());
    let opt = scratch.path().join("opt");
    fs::create_dir_all(&opt).unwrap();
    std::os::unix::fs::symlink(&target, opt.join("link")).unwrap();
    fs::write(opt.join("file"), b"x").unwrap();

    crate::restore::clear_warming_paths(&layout).unwrap();
    assert!(fs::symlink_metadata(opt.join("link")).is_err());
    assert!(fs::symlink_metadata(opt.join("file")).is_err());
    assert!(target.join("keep").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_oversized_pointer_is_not_read() {
    let env = env();
    let bucket = store(&env.bucket);
    archive_as(&env, "100", &ArchiveOptions::default()).await;
    let pointer = format!("100\n{}", " ".repeat(65 << 10));
    bucket.put(CACHE_POINTER, pointer.into()).await.unwrap();
    let result =
        restore_with_fallback(&bucket, &layout(&env.dst), &RestoreOptions::default()).await;
    assert_eq!(result.outcome.exit_code, 20);
    assert!(
        result.failures[0].error.contains("larger than"),
        "{:?}",
        result.failures
    );
}

/// Rewrites version 100's manifest.
fn rewrite_manifest(env: &Env, change: impl FnOnce(&mut Manifest)) {
    let mut manifest = read_manifest(env, "100");
    change(&mut manifest);
    let path = env.bucket.join(archive_prefix("100")).join(MANIFEST);
    fs::write(path, manifest.encode().unwrap()).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_duplicate_is_never_copied_from_outside_the_warming_paths() {
    use crate::manifest::ArchivePath;
    let env = env();
    archive_as(&env, "100", &ArchiveOptions::default()).await;
    fs::create_dir_all(env.dst.join("etc")).unwrap();
    fs::write(env.dst.join("etc/secret"), b"secret").unwrap();
    let mut path = PathBuf::new();
    rewrite_manifest(&env, |manifest| {
        let duplicate = &mut manifest.duplicates[0];
        duplicate.source = ArchivePath(PathBuf::from("etc/secret"));
        path = duplicate.path.as_path().to_path_buf();
    });
    restore_version(
        &store(&env.bucket),
        &layout(&env.dst),
        "100",
        &RestoreOptions::default(),
    )
    .await
    .unwrap();
    let restored = env.dst.join(relative_to_root(&path));
    assert!(
        fs::read(&restored).map_or(true, |data| data != b"secret"),
        "{} holds the secret",
        restored.display()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_duplicate_link_outside_the_warming_paths_is_not_made() {
    use crate::manifest::ArchivePath;
    let env = env();
    archive_as(&env, "100", &ArchiveOptions::default()).await;
    rewrite_manifest(&env, |manifest| {
        manifest.duplicates[0]
            .links
            .push(ArchivePath(PathBuf::from("etc/planted")));
    });
    fs::create_dir_all(env.dst.join("etc")).unwrap();
    let restored = restore_version(
        &store(&env.bucket),
        &layout(&env.dst),
        "100",
        &RestoreOptions::default(),
    )
    .await
    .unwrap();
    assert!(!env.dst.join("etc/planted").exists());
    assert_eq!(restored.counts.duplicates, 6);
}

fn relative_to_root(path: &Path) -> PathBuf {
    path.components()
        .filter(|c| matches!(c, std::path::Component::Normal(_)))
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_ancestors_of_the_warming_paths_keep_the_runners_mode() {
    use std::os::unix::fs::PermissionsExt;
    let env = env();
    archive_as(&env, "100", &ArchiveOptions::default()).await;
    let mut ancestors = Vec::new();
    rewrite_manifest(&env, |manifest| {
        for directory in &mut manifest.directories {
            let path = directory.path.as_path();
            if path.components().count() == 1 {
                directory.mode = 0o777;
                ancestors.push(path.to_path_buf());
            }
        }
    });
    assert!(!ancestors.is_empty());
    for dir in &ancestors {
        fs::create_dir_all(env.dst.join(dir)).unwrap();
        fs::set_permissions(env.dst.join(dir), fs::Permissions::from_mode(0o755)).unwrap();
    }
    restore_version(
        &store(&env.bucket),
        &layout(&env.dst),
        "100",
        &RestoreOptions::default(),
    )
    .await
    .unwrap();
    for dir in &ancestors {
        let mode = fs::metadata(env.dst.join(dir))
            .unwrap()
            .permissions()
            .mode()
            & 0o7777;
        assert_eq!(mode, 0o755, "{}", dir.display());
    }
}
