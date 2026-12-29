use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::{Backend, ChangeBatch, ChangeKind, Subscription, WatchConfig, watch};

fn quick_config(root: PathBuf) -> WatchConfig {
    let mut config = WatchConfig::new(root);
    config.debounce = Duration::from_millis(50);
    config
}

/// How long a test waits for an event: long, because a busy fseventsd
/// delivers seconds late, and a test that passes returns on the first batch.
const DELIVERY_TIMEOUT: Duration = Duration::from_secs(60);

fn recv_batch(sub: &mut Box<dyn Subscription>) -> ChangeBatch {
    let deadline = Instant::now() + DELIVERY_TIMEOUT;
    loop {
        if let Some(batch) = sub.try_recv().unwrap() {
            return batch;
        }
        assert!(Instant::now() < deadline, "no batch within deadline");
        std::thread::sleep(Duration::from_millis(20));
    }
}

// Watch backends need a moment after `watch()` returns before events flow:
// an FSEvents stream starts asynchronously. Wait for it to come up, then
// discard whatever arrived.
fn settle(sub: &mut Box<dyn Subscription>) {
    std::thread::sleep(Duration::from_millis(500));
    sub.drain();
}

fn watchman_available() -> bool {
    std::process::Command::new("watchman")
        .arg("version")
        .output()
        .is_ok_and(|out| out.status.success())
}

/// Skip watchman tests (with a note) on machines without the binary.
macro_rules! backend_tests {
    ($($name:ident),* $(,)?) => {
        mod notify {
            $(#[test]
            fn $name() {
                super::$name(crate::Backend::Notify);
            })*
        }
        mod watchman {
            $(#[test]
            fn $name() {
                if !super::watchman_available() {
                    eprintln!("watchman not on PATH; skipping");
                    return;
                }
                super::$name(crate::Backend::Watchman);
            })*
        }
    };
}

backend_tests!(
    reports_created_file,
    reports_rewritten_file,
    reports_removed_file,
    ignores_configured_prefixes,
    ignore_prefixes_match_whole_components,
    drain_discards_pending,
    pending_tracks_a_change_until_released_or_drained,
);

fn reports_created_file(backend: Backend) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let mut sub = watch(backend, quick_config(root.clone())).unwrap();
    settle(&mut sub);
    fs::write(root.join("a.txt"), "hello").unwrap();
    let batch = recv_batch(&mut sub);
    assert!(
        batch.changes.iter().any(|c| c.path == root.join("a.txt")),
        "missing a.txt in {batch:?}"
    );
}

/// A file there before the watch started, rewritten after it, is
/// reported: on APFS the rewrite moves its status-change time past the
/// FSEvents cutoff.
fn reports_rewritten_file(backend: Backend) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    fs::write(root.join("a.txt"), "hello").unwrap();
    let mut sub = watch(backend, quick_config(root.clone())).unwrap();
    settle(&mut sub);
    fs::write(root.join("a.txt"), "edited").unwrap();
    let batch = recv_batch(&mut sub);
    assert!(
        batch
            .changes
            .iter()
            .any(|c| c.path == root.join("a.txt") && c.kind != ChangeKind::Removed),
        "missing a.txt in {batch:?}"
    );
}

fn reports_removed_file(backend: Backend) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    fs::write(root.join("a.txt"), "hello").unwrap();
    let mut sub = watch(backend, quick_config(root.clone())).unwrap();
    settle(&mut sub);
    fs::remove_file(root.join("a.txt")).unwrap();
    let batch = recv_batch(&mut sub);
    let change = batch
        .changes
        .iter()
        .find(|c| c.path == root.join("a.txt"))
        .unwrap_or_else(|| panic!("missing a.txt in {batch:?}"));
    assert_eq!(change.kind, ChangeKind::Removed);
}

fn ignores_configured_prefixes(backend: Backend) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    fs::create_dir(root.join("ignored")).unwrap();
    let mut config = quick_config(root.clone());
    config.ignore_prefixes = vec![root.join("ignored")];
    let mut sub = watch(backend, config).unwrap();
    settle(&mut sub);
    fs::write(root.join("ignored/a.txt"), "x").unwrap();
    fs::write(root.join("kept.txt"), "x").unwrap();
    let batch = recv_batch(&mut sub);
    assert!(
        batch
            .changes
            .iter()
            .any(|c| c.path == root.join("kept.txt")),
        "{batch:?}"
    );
    assert!(
        !batch
            .changes
            .iter()
            .any(|c| c.path.starts_with(root.join("ignored"))),
        "{batch:?}"
    );
}

/// An ignore prefix covers its own path and what is below it, by whole path
/// components: `skip` leaves out `skip/a.txt` but not a sibling `skipX.txt`,
/// and an ignored file is left out.
fn ignore_prefixes_match_whole_components(backend: Backend) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    fs::create_dir(root.join("skip")).unwrap();
    let mut config = quick_config(root.clone());
    config.ignore_prefixes = vec![root.join("skip"), root.join("ignored.txt")];
    let mut sub = watch(backend, config).unwrap();
    settle(&mut sub);
    fs::write(root.join("skip/a.txt"), "x").unwrap();
    fs::write(root.join("ignored.txt"), "x").unwrap();
    fs::write(root.join("skipX.txt"), "x").unwrap();
    let mut seen = Vec::new();
    let deadline = Instant::now() + DELIVERY_TIMEOUT;
    while !seen.contains(&root.join("skipX.txt")) {
        assert!(
            Instant::now() < deadline,
            "skipX.txt never reported: {seen:?}"
        );
        if let Some(batch) = sub.try_recv().unwrap() {
            seen.extend(batch.changes.into_iter().map(|c| c.path));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        !seen
            .iter()
            .any(|p| p.starts_with(root.join("skip")) || *p == root.join("ignored.txt")),
        "{seen:?}"
    );
}

#[test]
fn auto_backend_detection_follows_watchmanconfig() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let nested = root.join("a/b");
    fs::create_dir_all(&nested).unwrap();
    assert!(!crate::in_watchman_project(&root));
    fs::write(root.join(".watchmanconfig"), "{}").unwrap();
    assert!(crate::in_watchman_project(&root));
    // Only the watched root itself opts in: no ancestor discovery.
    assert!(!crate::in_watchman_project(&nested));
}

/// A drain discards what was made before it. One made right before it may
/// still be queued in the backend; an FSEvents drain keeps the stream, so
/// there the change is let arrive before the drain, and
/// [`notify_drain_right_after_a_change_leaves_nothing`] covers what arrives
/// late.
fn drain_discards_pending(backend: Backend) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let mut sub = watch(backend, quick_config(root.clone())).unwrap();
    settle(&mut sub);
    fs::write(root.join("noise.txt"), "x").unwrap();
    if backend == Backend::Notify && crate::notify_backend::uses_fsevents() {
        std::thread::sleep(Duration::from_millis(500));
    }
    sub.drain();
    std::thread::sleep(Duration::from_millis(500));
    assert!(sub.try_recv().unwrap().is_none());
    fs::write(root.join("signal.txt"), "x").unwrap();
    let batch = recv_batch(&mut sub);
    assert!(
        batch
            .changes
            .iter()
            .any(|c| c.path == root.join("signal.txt")),
        "{batch:?}"
    );
}

/// Waits for the subscription to record a change.
fn wait_until_pending(sub: &dyn Subscription) {
    let deadline = Instant::now() + DELIVERY_TIMEOUT;
    while !sub.pending() {
        assert!(Instant::now() < deadline, "nothing pending after a change");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// A change on disk is pending before its batch settles; releasing the
/// batch leaves nothing pending again, and so does a drain. A backend
/// can report a change late, after the batch it belongs to (FSEvents by
/// seconds), and such a report counts until a `try_recv` or a drain takes
/// it, so both checks wait for late reports to pass rather than expect
/// nothing pending at once.
fn pending_tracks_a_change_until_released_or_drained(backend: Backend) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let mut sub = watch(backend, quick_config(root.clone())).unwrap();
    settle(&mut sub);
    fs::write(root.join("a.txt"), "x").unwrap();
    wait_until_pending(sub.as_ref());
    recv_batch(&mut sub);
    let deadline = Instant::now() + DELIVERY_TIMEOUT;
    while sub.pending() {
        assert!(
            Instant::now() < deadline,
            "pending after its batch was released"
        );
        sub.try_recv().unwrap();
        std::thread::sleep(Duration::from_millis(20));
    }
    fs::write(root.join("b.txt"), "x").unwrap();
    wait_until_pending(sub.as_ref());
    let deadline = Instant::now() + DELIVERY_TIMEOUT;
    loop {
        sub.drain();
        if !sub.pending() {
            break;
        }
        assert!(Instant::now() < deadline, "pending after a drain");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A drain right after a change, while its event may still be in flight:
/// inotify's rebuilt watcher discards it. An FSEvents drain keeps the
/// stream, so the change, or a late replay of the root's own creation, may
/// arrive after it; on APFS it is dropped as a change made before the
/// drain, and elsewhere it may come through as a spurious change, and
/// nothing else.
#[test]
fn notify_drain_right_after_a_change_leaves_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let mut sub = watch(Backend::Notify, quick_config(root.clone())).unwrap();
    settle(&mut sub);
    fs::write(root.join("noise.txt"), "x").unwrap();
    sub.drain();
    std::thread::sleep(Duration::from_millis(500));
    let batch = sub.try_recv().unwrap();
    if crate::notify_backend::uses_fsevents() && crate::notify_backend::apfs_device(&root).is_none()
    {
        assert!(
            batch.as_ref().is_none_or(|b| !b.rescan
                && b.changes
                    .iter()
                    .all(|c| c.path == root.join("noise.txt") || c.path == root)),
            "{batch:?}"
        );
    } else {
        assert!(batch.is_none(), "{batch:?}");
    }
}

#[cfg(unix)]
#[test]
fn notify_preserves_symlinked_root_spelling() {
    let dir = tempfile::tempdir().unwrap();
    let actual = dir.path().join("actual");
    let root = dir.path().join("root-link");
    fs::create_dir(&actual).unwrap();
    fs::create_dir(actual.join("ignored")).unwrap();
    std::os::unix::fs::symlink(&actual, &root).unwrap();

    let mut config = quick_config(root.clone());
    config.ignore_prefixes = vec![root.join("ignored")];
    let mut sub = watch(Backend::Notify, config).unwrap();
    settle(&mut sub);
    fs::write(actual.join("ignored/noise.txt"), "x").unwrap();
    fs::write(actual.join("kept.txt"), "x").unwrap();
    let batch = recv_batch(&mut sub);

    assert!(
        batch
            .changes
            .iter()
            .any(|c| c.path == root.join("kept.txt")),
        "{batch:?}"
    );
    assert!(
        !batch
            .changes
            .iter()
            .any(|c| c.path.ends_with("ignored/noise.txt")),
        "{batch:?}"
    );
}

#[test]
fn new_top_level_directory_gets_watched() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let mut sub = watch(Backend::default(), quick_config(root.clone())).unwrap();
    settle(&mut sub);
    fs::create_dir(root.join("newdir")).unwrap();
    // Drain until the creation lands and the recursive watch is registered.
    let deadline = Instant::now() + DELIVERY_TIMEOUT;
    loop {
        if let Some(batch) = sub.try_recv().unwrap()
            && batch.changes.iter().any(|c| c.path == root.join("newdir"))
        {
            break;
        }
        assert!(Instant::now() < deadline, "newdir creation never observed");
        std::thread::sleep(Duration::from_millis(20));
    }
    fs::write(root.join("newdir/inner.txt"), "x").unwrap();
    let batch = recv_batch(&mut sub);
    assert!(
        batch
            .changes
            .iter()
            .any(|c| c.path == root.join("newdir/inner.txt")),
        "missing inner.txt in {batch:?}"
    );
}

/// Whether `sub` reports a change to `path`, or a rescan, within `within`.
fn reports(sub: &mut Box<dyn Subscription>, path: &Path, within: Duration) -> bool {
    let deadline = Instant::now() + within;
    while Instant::now() < deadline {
        if let Some(batch) = sub.try_recv().unwrap()
            && (batch.rescan || batch.changes.iter().any(|c| c.path == path))
        {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    false
}

/// A directory created under the root costs the watch no change elsewhere,
/// in every one of 30 rounds. Adding a path to an FSEvents stream restarts
/// it and loses what it had not delivered, so on macOS one stream watches
/// the whole root.
#[test]
fn a_new_top_level_directory_loses_no_change_elsewhere() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    fs::create_dir(root.join("a")).unwrap();
    let mut sub = watch(Backend::Notify, quick_config(root.clone())).unwrap();
    settle(&mut sub);
    for round in 0..30 {
        fs::create_dir(root.join(format!("new{round}"))).unwrap();
        // Let the directory's creation reach the subscription before the change.
        std::thread::sleep(Duration::from_millis(100));
        let changed = root.join(format!("a/f{round}.txt"));
        fs::write(&changed, "x").unwrap();
        assert!(
            reports(&mut sub, &changed, DELIVERY_TIMEOUT),
            "round {round}: the change next to a new directory was never reported"
        );
    }
}
