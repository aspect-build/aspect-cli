//! Publishing generations end to end through [`LocalStore`]: pointer
//! rotation, retiring, marking a failed archive and restoring what was
//! published.

use std::io;
use std::sync::Mutex;

use bytes::Bytes;
use tokio::sync::mpsc;

use super::*;
use crate::archive::ArchiveOptions;
use crate::archive::generation::{Generation, Rotation, archive_generation};
use crate::archive::large_files::LARGE_FILES_MANIFEST;
use crate::fallback::{Pointer, restore_with_fallback};
use crate::layout::{CACHE_POINTER, CACHE_POINTER_PREV, MANIFEST, archive_prefix};
use crate::restore::RestoreOptions;
use crate::store::lifecycle::{DELETE_MARK_SUFFIX, LifecycleStore, MarkStyle, ModifiedObject};
use crate::store::{ByteStream, ObjectInfo, Store};
use crate::{Error, Result};

/// A [`LocalStore`] that fails the writes and marks it is told to.
struct Faulty {
    inner: LocalStore,
    fail_put_suffix: Option<&'static str>,
    fail_marks: bool,
    marked: Mutex<Vec<String>>,
}

impl Faulty {
    fn new(dir: &Path) -> Self {
        Self {
            inner: LocalStore::new(dir),
            fail_put_suffix: None,
            fail_marks: false,
            marked: Mutex::new(Vec::new()),
        }
    }
}

impl Store for Faulty {
    async fn get(&self, key: &str) -> Result<Option<Bytes>> {
        self.inner.get(key).await
    }

    async fn get_stream(&self, key: &str) -> Result<ByteStream> {
        self.inner.get_stream(key).await
    }

    async fn list(&self, prefix: &str) -> Result<Vec<ObjectInfo>> {
        self.inner.list(prefix).await
    }

    async fn put(&self, key: &str, data: Bytes) -> Result<()> {
        self.inner.put(key, data).await
    }

    async fn put_stream(&self, key: &str, chunks: mpsc::Receiver<io::Result<Bytes>>) -> Result<()> {
        if self
            .fail_put_suffix
            .is_some_and(|suffix| key.ends_with(suffix))
        {
            return Err(Error::storage(key, "injected upload failure"));
        }
        self.inner.put_stream(key, chunks).await
    }
}

impl LifecycleStore for Faulty {
    fn mark_style(&self) -> MarkStyle {
        self.inner.mark_style()
    }

    async fn list_modified(&self, prefix: &str) -> Result<Vec<ModifiedObject>> {
        self.inner.list_modified(prefix).await
    }

    async fn mark_for_deletion(&self, key: &str) -> Result<()> {
        if self.fail_marks {
            return Err(Error::storage(key, "injected mark failure"));
        }
        self.marked.lock().unwrap().push(key.to_string());
        self.inner.mark_for_deletion(key).await
    }
}

fn read(bucket: &Path, key: &str) -> Option<String> {
    fs::read_to_string(bucket.join(key)).ok()
}

/// The keys under an archive's prefix, relative to it.
fn objects(bucket: &Path, version: &str) -> Vec<String> {
    let dir = bucket.join(archive_prefix(version));
    let mut names: Vec<String> = match fs::read_dir(dir) {
        Ok(entries) => entries
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect(),
        Err(_) => Vec::new(),
    };
    names.sort();
    names
}

fn all_marked(names: &[String]) -> bool {
    !names.is_empty() && names.iter().all(|n| n.ends_with(DELETE_MARK_SUFFIX))
}

async fn publish<S: LifecycleStore>(
    store: &Arc<S>,
    src: &Path,
    version: &str,
) -> Result<Generation> {
    let lines = Mutex::new(Vec::new());
    let result = archive_generation(
        store,
        &layout(src),
        version,
        &ArchiveOptions::default(),
        &|line| lines.lock().unwrap().push(line),
    )
    .await;
    assert!(!lines.lock().unwrap().is_empty());
    result
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn successive_archives_rotate_the_pointers_and_retire_the_oldest() {
    let scratch = Scratch::new();
    let src = scratch.path().join("src");
    let bucket = scratch.path().join("bucket");
    build_tree(&src);
    let store = Arc::new(LocalStore::new(&bucket));

    let first = publish(&store, &src, "100").await.unwrap();
    assert_eq!(first.rotation, Rotation::default());
    assert_eq!(read(&bucket, CACHE_POINTER).as_deref(), Some("100\n"));
    assert_eq!(read(&bucket, CACHE_POINTER_PREV), None);

    let second = publish(&store, &src, "200").await.unwrap();
    assert_eq!(
        second.rotation,
        Rotation {
            outgoing: Some("100".into()),
            retired: None
        }
    );
    assert_eq!(read(&bucket, CACHE_POINTER).as_deref(), Some("200\n"));
    assert_eq!(read(&bucket, CACHE_POINTER_PREV).as_deref(), Some("100\n"));

    let third = publish(&store, &src, "300").await.unwrap();
    assert_eq!(
        third.rotation,
        Rotation {
            outgoing: Some("200".into()),
            retired: Some("100".into())
        }
    );
    assert_eq!(read(&bucket, CACHE_POINTER).as_deref(), Some("300\n"));
    assert_eq!(read(&bucket, CACHE_POINTER_PREV).as_deref(), Some("200\n"));

    let retired = objects(&bucket, "100");
    assert!(all_marked(&retired), "{retired:?}");
    assert!(retired.contains(&format!("{MANIFEST}{DELETE_MARK_SUFFIX}")));
    for version in ["200", "300"] {
        let names = objects(&bucket, version);
        assert!(names.contains(&MANIFEST.to_string()), "{names:?}");
        assert!(
            names.contains(&LARGE_FILES_MANIFEST.to_string()),
            "{names:?}"
        );
        assert!(
            !names.iter().any(|n| n.ends_with(DELETE_MARK_SUFFIX)),
            "{names:?}"
        );
    }
    let large_files = read(
        &bucket,
        &format!("{}{LARGE_FILES_MANIFEST}", archive_prefix("300")),
    )
    .unwrap();
    assert!(
        large_files
            .lines()
            .any(|l| l.ends_with("\tmnt/ephemeral/bazel")),
        "{large_files}"
    );

    // What a runner restores is the generation just published.
    let dst = scratch.path().join("dst");
    plant_stale(&dst);
    let restored = restore_with_fallback(&store, &layout(&dst), &RestoreOptions::default()).await;
    assert_eq!(restored.outcome.exit_code, 0);
    assert_eq!(restored.outcome.restored, Some(Pointer::Current));
    assert_eq!(restored.version.as_deref(), Some("300"));
    let skip = if is_root() { vec![] } else { vec![UNREADABLE] };
    let expected = Snapshot::of(&src, &skip)
        .without_setid()
        .without_ancestors(&layout(&src));
    let actual = Snapshot::of(&dst, &[]).without_ancestors(&layout(&src));
    assert_eq!(
        expected.nodes.keys().collect::<Vec<_>>(),
        actual.nodes.keys().collect::<Vec<_>>()
    );
    for (path, node) in &expected.nodes {
        assert_eq!(Some(node), actual.nodes.get(path), "{}", path.display());
    }
    assert_eq!(expected.link_groups(), actual.link_groups());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_failed_archive_is_marked_and_moves_no_pointer() {
    let scratch = Scratch::new();
    let src = scratch.path().join("src");
    let bucket = scratch.path().join("bucket");
    build_tree(&src);
    publish(&Arc::new(LocalStore::new(&bucket)), &src, "100")
        .await
        .unwrap();

    let store = Arc::new(Faulty {
        fail_put_suffix: Some("07.tar.zst"),
        ..Faulty::new(&bucket)
    });
    let error = publish(&store, &src, "200").await.unwrap_err();
    assert!(
        error.to_string().contains("injected upload failure"),
        "{error}"
    );

    assert_eq!(read(&bucket, CACHE_POINTER).as_deref(), Some("100\n"));
    assert_eq!(read(&bucket, CACHE_POINTER_PREV), None);
    let failed = objects(&bucket, "200");
    assert!(
        all_marked(&failed),
        "every uploaded object is marked: {failed:?}"
    );
    assert!(
        !failed.iter().any(|n| n.starts_with(MANIFEST)),
        "{failed:?}"
    );
    assert!(!store.marked.lock().unwrap().is_empty());
    assert!(
        !objects(&bucket, "100")
            .iter()
            .any(|n| n.ends_with(DELETE_MARK_SUFFIX))
    );
}

/// The pointers move only once the retired generation
/// is marked, and the new archive is left as it is.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_failed_retirement_moves_no_pointer() {
    let scratch = Scratch::new();
    let src = scratch.path().join("src");
    let bucket = scratch.path().join("bucket");
    build_tree(&src);
    let local = Arc::new(LocalStore::new(&bucket));
    publish(&local, &src, "100").await.unwrap();
    publish(&local, &src, "200").await.unwrap();

    let store = Arc::new(Faulty {
        fail_marks: true,
        ..Faulty::new(&bucket)
    });
    let error = publish(&store, &src, "300").await.unwrap_err();
    assert!(
        error.to_string().contains("injected mark failure"),
        "{error}"
    );
    assert_eq!(read(&bucket, CACHE_POINTER).as_deref(), Some("200\n"));
    assert_eq!(read(&bucket, CACHE_POINTER_PREV).as_deref(), Some("100\n"));
    assert!(objects(&bucket, "300").contains(&MANIFEST.to_string()));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_previous_pointer_without_a_version_retires_nothing() {
    let scratch = Scratch::new();
    let src = scratch.path().join("src");
    let bucket = scratch.path().join("bucket");
    build_tree(&src);
    let store = Arc::new(Faulty::new(&bucket));
    publish(&store, &src, "100").await.unwrap();
    store
        .put(CACHE_POINTER_PREV, Bytes::from_static(b"\n"))
        .await
        .unwrap();

    let generation = publish(&store, &src, "200").await.unwrap();
    assert_eq!(generation.rotation.retired, None);
    assert!(store.marked.lock().unwrap().is_empty());
    assert_eq!(read(&bucket, CACHE_POINTER_PREV).as_deref(), Some("100\n"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_existing_version_is_not_archived_over() {
    let scratch = Scratch::new();
    let src = scratch.path().join("src");
    let bucket = scratch.path().join("bucket");
    build_tree(&src);
    let store = Arc::new(Faulty::new(&bucket));
    publish(&store, &src, "100").await.unwrap();
    let before = objects(&bucket, "100");

    let err = publish(&store, &src, "100").await.unwrap_err();
    assert!(err.to_string().contains("already exists"), "{err}");
    assert_eq!(objects(&bucket, "100"), before);
    assert!(store.marked.lock().unwrap().is_empty());
    assert_eq!(read(&bucket, CACHE_POINTER).as_deref(), Some("100\n"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_previous_pointer_naming_the_new_archive_retires_nothing() {
    let scratch = Scratch::new();
    let src = scratch.path().join("src");
    let bucket = scratch.path().join("bucket");
    build_tree(&src);
    let store = Arc::new(Faulty::new(&bucket));
    publish(&store, &src, "100").await.unwrap();
    store
        .put(CACHE_POINTER_PREV, Bytes::from_static(b"200\n"))
        .await
        .unwrap();

    let generation = publish(&store, &src, "200").await.unwrap();
    assert_eq!(generation.rotation.retired, None);
    assert!(store.marked.lock().unwrap().is_empty());
    assert!(!all_marked(&objects(&bucket, "200")));
    assert_eq!(read(&bucket, CACHE_POINTER).as_deref(), Some("200\n"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_previous_pointer_naming_the_current_archive_retires_nothing() {
    let scratch = Scratch::new();
    let src = scratch.path().join("src");
    let bucket = scratch.path().join("bucket");
    build_tree(&src);
    let store = Arc::new(Faulty::new(&bucket));
    publish(&store, &src, "100").await.unwrap();
    store
        .put(CACHE_POINTER_PREV, Bytes::from_static(b"100\n"))
        .await
        .unwrap();

    let generation = publish(&store, &src, "200").await.unwrap();
    assert_eq!(generation.rotation.retired, None);
    assert!(store.marked.lock().unwrap().is_empty());
    assert!(!all_marked(&objects(&bucket, "100")));
    assert_eq!(read(&bucket, CACHE_POINTER_PREV).as_deref(), Some("100\n"));
    assert_eq!(read(&bucket, CACHE_POINTER).as_deref(), Some("200\n"));
}
