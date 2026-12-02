use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use crate::{Backend, ChangeBatch, ChangeKind, Subscription, WatchConfig, watch};

fn quick_config(root: PathBuf) -> WatchConfig {
    let mut config = WatchConfig::new(root);
    config.debounce = Duration::from_millis(50);
    config
}

/// How long a test waits for an event: long, because a busy fseventsd
/// delivers seconds late, and a test that passes returns on the first batch.
const DELIVERY: Duration = Duration::from_secs(60);

fn recv_batch(sub: &mut Box<dyn Subscription>) -> ChangeBatch {
    let deadline = Instant::now() + DELIVERY;
    loop {
        if let Some(batch) = sub.try_recv().unwrap() {
            return batch;
        }
        assert!(Instant::now() < deadline, "no batch within deadline");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Discards what the subscription saw before the test's own changes, such as
/// FSEvents replaying the creation of the just-made root. A drain returns
/// once the backend has delivered every change made before it.
fn settle(sub: &mut Box<dyn Subscription>) {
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
    reports_removed_file,
    ignores_configured_prefixes,
    drain_discards_pending,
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

#[test]
fn auto_backend_detection_follows_watchmanconfig() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let nested = root.join("a/b");
    fs::create_dir_all(&nested).unwrap();
    assert!(!crate::in_watchman_project(&root));
    fs::write(root.join(".watchmanconfig"), "{}").unwrap();
    assert!(crate::in_watchman_project(&root));
    // Only the watched root itself opts in — no ancestor discovery.
    assert!(!crate::in_watchman_project(&nested));
}

fn drain_discards_pending(backend: Backend) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let mut sub = watch(backend, quick_config(root.clone())).unwrap();
    settle(&mut sub);
    fs::write(root.join("noise.txt"), "x").unwrap();
    // Drain immediately, while the event may still be queued in the backend.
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

#[test]
fn notify_drain_discards_in_flight_events() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let mut sub = watch(Backend::Notify, quick_config(root.clone())).unwrap();
    settle(&mut sub);
    fs::write(root.join("noise.txt"), "x").unwrap();
    sub.drain();
    std::thread::sleep(Duration::from_millis(500));
    let batch = sub.try_recv().unwrap();
    assert!(batch.is_none(), "{batch:?}");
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
    let deadline = Instant::now() + DELIVERY;
    loop {
        if let Some(batch) = sub.try_recv().unwrap() {
            if batch.changes.iter().any(|c| c.path == root.join("newdir")) {
                break;
            }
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
fn reports(sub: &mut Box<dyn Subscription>, path: &std::path::Path, within: Duration) -> bool {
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

/// A subscription is live when `watch` returns: a change made right after it
/// returns is reported, in every one of 30 rounds. An FSEvents stream starts
/// asynchronously, so on macOS this holds because subscribing waits for a
/// probe's round trip.
#[test]
fn a_change_made_right_after_subscribing_is_reported() {
    for round in 0..30 {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        fs::create_dir(root.join("a")).unwrap();
        let mut sub = watch(Backend::Notify, quick_config(root.clone())).unwrap();
        fs::write(root.join("a/f.txt"), "x").unwrap();
        assert!(
            reports(&mut sub, &root.join("a/f.txt"), DELIVERY),
            "round {round}: the change made right after subscribing was never reported"
        );
    }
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
    for round in 0..30 {
        fs::create_dir(root.join(format!("new{round}"))).unwrap();
        // Let the directory's creation reach the subscription before the change.
        std::thread::sleep(Duration::from_millis(100));
        let changed = root.join(format!("a/f{round}.txt"));
        fs::write(&changed, "x").unwrap();
        assert!(
            reports(&mut sub, &changed, DELIVERY),
            "round {round}: the change next to a new directory was never reported"
        );
    }
}
