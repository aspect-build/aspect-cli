//! What a watch session's first cycle listed, so that a watcher's report of
//! a write made before the session started watching, which that cycle read,
//! can be told from a change made since.
//!
//! While a [`Snapshot`] is open, the directory listings record in it each
//! directory they list, with its entries, and each file they keep, before
//! the cycle reads it: the path's status ([`Stat`]: device, inode, mode,
//! size, modification and status change times) and, when that status alone
//! cannot prove a later write would change it, the file's content hash.
//! [`Snapshot::unchanged`] then takes a path as the cycle read it only when
//! it was recorded and:
//!
//! - its status is the same now, with times settled: both fall far enough
//!   before the session started reading the repository ([`Snapshot::new`]'s
//!   `since`) that a write after it gets other times ([`may_follow`]);
//! - it is a file whose status and content hash (or a symbolic link's
//!   target) are the same now; or
//! - it is the same directory, listing the same entries now but for files
//!   the session wrote itself, whose writes change its status.
//!
//! A write in the same timestamp granule as the one before it keeps the
//! status (a file system with whole-second times stamps both in the same
//! second), so only the hash can tell them apart. A hash, or a directory's
//! entries, proves what the cycle read only when taken before the cycle
//! read the path otherwise: the cycle can read a path before its directory
//! is listed (`ctx.extract`, `ctx.list_dir`, `ctx.glob`,
//! `ctx.read_build_file`, a `directive_file`), and [`Snapshot::note_read`]
//! records those reads so that a later listing records no content for them,
//! nor for the entries of a directory read so: one made between that read
//! and the listing is one the cycle did not see.
//! The setup and the languages read their files before any listing, so
//! [`Snapshot::close`] drops the content recorded of those. A path without
//! it counts as unchanged only when its status is the same and settled.
//!
//! A path the cycle did not list (a new file, one the walk leaves out, one
//! gone before it started) never counts as unchanged, nor does one a later
//! cycle read again ([`Snapshot::forget`]): the session's view of it is then
//! what that cycle read, which a rename back to what this one read does not
//! restore.

use std::collections::{BTreeMap, HashSet};
use std::io::Read as _;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::watch::{COARSE_MARGIN, RESCAN_MARGIN};

/// A path's status, not following a symbolic link: what changes when it is
/// written, renamed over or replaced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Stat {
    dev: u64,
    ino: u64,
    mode: u32,
    size: u64,
    mtime: (i64, i64),
    ctime: (i64, i64),
}

impl Stat {
    /// The status of `meta`, from `symlink_metadata`.
    pub(crate) fn of(meta: &std::fs::Metadata) -> Stat {
        Stat {
            dev: meta.dev(),
            ino: meta.ino(),
            mode: meta.mode(),
            size: meta.size(),
            mtime: (meta.mtime(), meta.mtime_nsec()),
            ctime: (meta.ctime(), meta.ctime_nsec()),
        }
    }

    /// Whether a write at or after `since` would give the path other
    /// times: both times are stamped too long before `since` to be one.
    fn settled(&self, since: SystemTime) -> bool {
        [self.mtime, self.ctime]
            .into_iter()
            .all(|(secs, nanos)| at(secs, nanos).is_some_and(|t| !may_follow(t, since)))
    }
}

/// The time `secs` and `nanos` after the Unix epoch, or None when it is
/// before it.
fn at(secs: i64, nanos: i64) -> Option<SystemTime> {
    let secs = u64::try_from(secs).ok()?;
    let nanos = u32::try_from(nanos).ok()?;
    Some(UNIX_EPOCH + Duration::new(secs, nanos))
}

/// Whether a change a file system stamped `t` may have happened at or after
/// `since`. A stamp lags the clock by up to a scheduler tick
/// ([`RESCAN_MARGIN`]); one in whole seconds is rounded down by up to two
/// (FAT keeps modification times in two-second steps), so it may follow
/// `since` when within [`COARSE_MARGIN`] before it.
pub(crate) fn may_follow(t: SystemTime, since: SystemTime) -> bool {
    let whole = t
        .duration_since(UNIX_EPOCH)
        .is_ok_and(|d| d.subsec_nanos() == 0);
    let margin = if whole { COARSE_MARGIN } else { RESCAN_MARGIN };
    t + margin > since
}

/// What a listing recorded of one path.
#[derive(Debug, Clone)]
struct Seen {
    stat: Stat,
    /// What the cycle read of it, when the listing read it before the cycle
    /// read it otherwise.
    content: Option<Content>,
}

#[derive(Debug, Clone)]
enum Content {
    /// A file's content hash, kept only when its status is not settled.
    Hash([u8; 32]),
    /// A directory's entries, each name and whether it is a directory,
    /// sorted by name.
    Entries(Box<[(String, bool)]>),
}

#[derive(Default)]
struct State {
    seen: BTreeMap<String, Seen>,
    /// The paths the cycle read before a listing recorded them.
    read: HashSet<String>,
}

impl State {
    /// Whether the cycle read `rel`, or the directory it is in, before a
    /// listing recorded it.
    fn read_before_listed(&self, rel: &str) -> bool {
        self.read.contains(rel) || self.read.contains(crate::walk::parent(rel))
    }
}

/// What a watch session's first cycle listed; see the module docs.
pub(crate) struct Snapshot {
    /// When the session started reading the repository.
    since: SystemTime,
    open: AtomicBool,
    state: Mutex<State>,
}

impl Snapshot {
    /// An open snapshot of a session that started reading the repository
    /// at `since`, its languages included.
    pub(crate) fn new(since: SystemTime) -> Snapshot {
        Snapshot {
            since,
            open: AtomicBool::new(true),
            state: Mutex::default(),
        }
    }

    fn is_open(&self) -> bool {
        self.open.load(Ordering::Acquire)
    }

    /// Records the directory `rel`, relative to the repository root `root`,
    /// whose listing read `entries` (each name and whether it is a
    /// directory, sorted by name), unless recorded already.
    pub(crate) fn record_dir(&self, root: &Path, rel: &str, entries: &[(String, bool)]) {
        if !self.is_open() {
            return;
        }
        let Ok(meta) = std::fs::symlink_metadata(root.join(rel)) else {
            return;
        };
        let stat = Stat::of(&meta);
        let mut state = self.state.lock().unwrap();
        if state.seen.contains_key(rel) {
            return;
        }
        let content = (!state.read_before_listed(rel)).then(|| Content::Entries(entries.into()));
        state.seen.insert(rel.to_owned(), Seen { stat, content });
    }

    /// Records the file `rel`, relative to the repository root `root`,
    /// unless recorded already. Call it before the listing reads it.
    pub(crate) fn record_file(&self, root: &Path, rel: &str) {
        if !self.is_open() {
            return;
        }
        let path = root.join(rel);
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            return;
        };
        let stat = Stat::of(&meta);
        let settled = stat.settled(self.since);
        let mut state = self.state.lock().unwrap();
        if state.seen.contains_key(rel) {
            return;
        }
        // Hashed under the lock, so a read noted on another thread comes
        // after the hash or keeps it from being taken.
        let content = if settled || state.read_before_listed(rel) {
            None
        } else {
            file_hash(&path, &meta).map(Content::Hash)
        };
        state.seen.insert(rel.to_owned(), Seen { stat, content });
    }

    /// Notes that the cycle is about to read `rel`, a file or a directory,
    /// relative to the repository root, maybe before a listing records it.
    pub(crate) fn note_read(&self, rel: &str) {
        if !self.is_open() {
            return;
        }
        let mut state = self.state.lock().unwrap();
        if !state.seen.contains_key(rel) {
            state.read.insert(rel.to_owned());
        }
    }

    /// Stops recording, once the cycle has run, dropping what was recorded
    /// of the content of the paths `read_before` says it may have read
    /// before listing them (what the setup and the languages read).
    pub(crate) fn close(&self, read_before: impl Fn(&str) -> bool) {
        self.open.store(false, Ordering::Release);
        let mut state = self.state.lock().unwrap();
        state.read = HashSet::new();
        for (rel, seen) in state.seen.iter_mut() {
            if seen.content.is_some() && read_before(rel) {
                seen.content = None;
            }
        }
    }

    /// Forgets `rel`, relative to the repository root, and what is below
    /// it, and with `dir` its directory too, once a later cycle has read
    /// them again: what that cycle read is the session's view of them now,
    /// not what this one read.
    pub(crate) fn forget(&self, rel: &str, dir: bool) {
        let mut state = self.state.lock().unwrap();
        if rel.is_empty() {
            state.seen.clear();
            return;
        }
        if dir {
            state.seen.remove(crate::walk::parent(rel));
        }
        let below: Vec<String> = state
            .seen
            .range(rel.to_owned()..)
            .map(|(k, _)| k)
            .take_while(|k| k.starts_with(rel))
            .filter(|k| k.len() == rel.len() || k.as_bytes()[rel.len()] == b'/')
            .cloned()
            .collect();
        for k in below {
            state.seen.remove(&k);
        }
    }

    /// Whether the cycle read `rel`, relative to the repository root
    /// `root`, as it is now; see the module docs. `own` says whether a file
    /// is one the session wrote, still as written.
    pub(crate) fn unchanged(&self, root: &Path, rel: &str, own: impl Fn(&str) -> bool) -> bool {
        let Some(seen) = self.state.lock().unwrap().seen.get(rel).cloned() else {
            return false;
        };
        let path = root.join(rel);
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            return false;
        };
        let stat = Stat::of(&meta);
        if stat == seen.stat && seen.stat.settled(self.since) {
            return true;
        }
        match seen.content {
            Some(Content::Entries(then)) => {
                meta.is_dir()
                    && (stat.dev, stat.ino) == (seen.stat.dev, seen.stat.ino)
                    && dir_listing(&path).is_some_and(|now| same_entries(&then, &now, rel, own))
            }
            Some(Content::Hash(hash)) => stat == seen.stat && file_hash(&path, &meta) == Some(hash),
            None => false,
        }
    }
}

/// Whether a directory `rel` that listed `then` lists `now`, but for files
/// added that `own` says the session wrote.
fn same_entries(
    then: &[(String, bool)],
    now: &[(String, bool)],
    rel: &str,
    own: impl Fn(&str) -> bool,
) -> bool {
    let mut then = then.iter().peekable();
    for entry in now {
        if then.peek() == Some(&entry) {
            then.next();
        } else if entry.1 || !own(&crate::walk::join(rel, &entry.0)) {
            return false;
        }
    }
    then.next().is_none()
}

/// The entries of the directory `path` as a listing reads them: each name
/// that is UTF-8 and whether it is a directory, sorted by name.
fn dir_listing(path: &Path) -> Option<Vec<(String, bool)>> {
    let mut entries: Vec<(String, bool)> = std::fs::read_dir(path)
        .ok()?
        .flatten()
        .filter_map(|e| {
            Some((
                e.file_name().into_string().ok()?,
                e.file_type().ok()?.is_dir(),
            ))
        })
        .collect();
    entries.sort();
    Some(entries)
}

/// The hash of the file at `path`, whose status is `meta`: its content, or
/// a symbolic link's target. None when it cannot be read.
fn file_hash(path: &Path, meta: &std::fs::Metadata) -> Option<[u8; 32]> {
    let mut h = blake3::Hasher::new();
    if meta.file_type().is_symlink() {
        h.update(
            std::fs::read_link(path)
                .ok()?
                .as_os_str()
                .as_encoded_bytes(),
        );
    } else {
        let mut f = std::fs::File::open(path).ok()?;
        let mut buf = [0u8; 64 * 1024];
        loop {
            let n = f.read(&mut buf).ok()?;
            if n == 0 {
                break;
            }
            h.update(&buf[..n]);
        }
    }
    Some(*h.finalize().as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn not_own(_: &str) -> bool {
        false
    }

    fn snapshot_of(root: &Path, since: SystemTime, files: &[&str]) -> Snapshot {
        let s = Snapshot::new(since);
        for f in files {
            s.record_file(root, f);
        }
        s
    }

    /// Stands in for a file system that stamped the last write of `rel` as
    /// the one before: the status recorded is the status now.
    fn keep_status(s: &Snapshot, root: &Path, rel: &str) {
        let now = Stat::of(&std::fs::symlink_metadata(root.join(rel)).unwrap());
        s.state.lock().unwrap().seen.get_mut(rel).unwrap().stat = now;
    }

    /// A file the snapshot did not record, such as one made after the
    /// listing, never counts as unchanged, nor does one removed since.
    #[test]
    fn a_path_not_listed_counts_as_changed() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a"), "a").unwrap();
        let s = snapshot_of(dir.path(), SystemTime::now(), &["a"]);
        std::fs::write(dir.path().join("b"), "b").unwrap();
        assert!(s.unchanged(dir.path(), "a", not_own));
        assert!(!s.unchanged(dir.path(), "b", not_own));
        std::fs::remove_file(dir.path().join("a")).unwrap();
        assert!(!s.unchanged(dir.path(), "a", not_own), "a removed file");
    }

    /// A settled status that is the same now proves the file unchanged
    /// without reading it, so none is hashed.
    #[test]
    fn a_settled_status_needs_no_hash() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a"), "a").unwrap();
        let since = SystemTime::now() + COARSE_MARGIN + Duration::from_secs(1);
        let s = snapshot_of(dir.path(), since, &["a"]);
        assert!(s.state.lock().unwrap().seen["a"].content.is_none());
        assert!(s.unchanged(dir.path(), "a", not_own));
        std::fs::write(dir.path().join("a"), "ab").unwrap();
        assert!(
            !s.unchanged(dir.path(), "a", not_own),
            "a write changes the status"
        );
    }

    /// Where the status is not settled, the hash decides: a write of the
    /// same size that keeps the status, as one in the same whole second
    /// does, counts as a change; the same content does not.
    #[test]
    fn a_write_that_keeps_the_status_is_caught_by_the_hash() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a");
        std::fs::write(&path, "one").unwrap();
        let s = snapshot_of(dir.path(), SystemTime::now(), &["a"]);
        assert!(s.unchanged(dir.path(), "a", not_own));
        std::fs::write(&path, "two").unwrap();
        keep_status(&s, dir.path(), "a");
        assert!(
            !s.unchanged(dir.path(), "a", not_own),
            "same status, other content"
        );
        std::fs::write(&path, "one").unwrap();
        keep_status(&s, dir.path(), "a");
        assert!(
            s.unchanged(dir.path(), "a", not_own),
            "same status, same content"
        );
    }

    /// A directory counts as unchanged when it lists what it listed, but
    /// for files the session wrote, whatever its status.
    #[test]
    fn a_directory_is_compared_by_its_entries() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("d")).unwrap();
        std::fs::write(dir.path().join("d/a"), "").unwrap();
        let s = Snapshot::new(SystemTime::now());
        let entries = dir_listing(&dir.path().join("d")).unwrap();
        s.record_dir(dir.path(), "d", &entries);
        assert!(s.unchanged(dir.path(), "d", not_own));
        std::fs::write(dir.path().join("d/BUILD"), "").unwrap();
        assert!(
            s.unchanged(dir.path(), "d", |p| p == "d/BUILD"),
            "an own write"
        );
        assert!(!s.unchanged(dir.path(), "d", not_own), "a file added");
        std::fs::create_dir(dir.path().join("d/BUILD.d")).unwrap();
        assert!(
            !s.unchanged(dir.path(), "d", |p| p.starts_with("d/BUILD")),
            "a directory added"
        );
        std::fs::remove_dir(dir.path().join("d/BUILD.d")).unwrap();
        std::fs::remove_file(dir.path().join("d/a")).unwrap();
        assert!(
            !s.unchanged(dir.path(), "d", |p| p == "d/BUILD"),
            "a file removed"
        );
    }

    /// A path the cycle read before its listing, or that the setup or the
    /// languages read, keeps no content, so only a settled status proves it
    /// unchanged; a closed snapshot records nothing.
    #[test]
    fn a_path_read_before_its_listing_keeps_no_content() {
        let dir = tempfile::tempdir().unwrap();
        for f in ["a", "b", "c"] {
            std::fs::write(dir.path().join(f), f).unwrap();
        }
        std::fs::create_dir(dir.path().join("d")).unwrap();
        let s = Snapshot::new(SystemTime::now());
        s.note_read("a");
        s.note_read("d");
        s.record_file(dir.path(), "a");
        s.record_file(dir.path(), "b");
        s.record_dir(dir.path(), "d", &[]);
        assert!(!s.unchanged(dir.path(), "a", not_own));
        assert!(!s.unchanged(dir.path(), "d", not_own));
        assert!(s.unchanged(dir.path(), "b", not_own));
        s.close(|rel| rel == "b");
        assert!(!s.unchanged(dir.path(), "b", not_own));
        s.record_file(dir.path(), "c");
        assert!(!s.unchanged(dir.path(), "c", not_own));
    }

    /// A file or directory made between the cycle's read of its directory
    /// and that directory's listing is one the cycle did not see, so the
    /// listing keeps no content of what is in a directory read before it;
    /// one read below it does not count.
    #[test]
    fn the_entries_of_a_directory_read_before_its_listing_keep_no_content() {
        let dir = tempfile::tempdir().unwrap();
        for d in ["d", "d/e", "d/e/f"] {
            std::fs::create_dir(dir.path().join(d)).unwrap();
        }
        for f in ["a", "d/a", "d/e/a"] {
            std::fs::write(dir.path().join(f), f).unwrap();
        }
        let s = Snapshot::new(SystemTime::now());
        s.note_read("");
        s.note_read("d");
        for d in ["d/e", "d/e/f"] {
            s.record_dir(dir.path(), d, &dir_listing(&dir.path().join(d)).unwrap());
        }
        for f in ["a", "d/a", "d/e/a"] {
            s.record_file(dir.path(), f);
        }
        for rel in ["a", "d/a", "d/e"] {
            assert!(!s.unchanged(dir.path(), rel, not_own), "{rel}");
        }
        for rel in ["d/e/a", "d/e/f"] {
            assert!(s.unchanged(dir.path(), rel, not_own), "{rel}");
        }
    }

    /// A path a later cycle read again and what is below it are forgotten,
    /// and its directory when asked; a sibling sharing its name as a prefix
    /// is not.
    #[test]
    fn a_path_read_again_is_forgotten_with_what_is_below_it() {
        let dir = tempfile::tempdir().unwrap();
        for d in ["d", "d/e", "d.x"] {
            std::fs::create_dir(dir.path().join(d)).unwrap();
        }
        for f in ["d/e/a", "d.x/b", "c"] {
            std::fs::write(dir.path().join(f), f).unwrap();
        }
        let s = Snapshot::new(SystemTime::now());
        for d in ["", "d", "d/e", "d.x"] {
            s.record_dir(dir.path(), d, &dir_listing(&dir.path().join(d)).unwrap());
        }
        for f in ["d/e/a", "d.x/b", "c"] {
            s.record_file(dir.path(), f);
        }
        s.forget("d/e", false);
        let left: Vec<String> = s.state.lock().unwrap().seen.keys().cloned().collect();
        assert_eq!(left, ["", "c", "d", "d.x", "d.x/b"]);
        s.forget("d", true);
        let left: Vec<String> = s.state.lock().unwrap().seen.keys().cloned().collect();
        assert_eq!(left, ["c", "d.x", "d.x/b"]);
        s.forget("", false);
        assert!(s.state.lock().unwrap().seen.is_empty());
    }

    /// Whole-second stamps may follow a time up to two seconds after them;
    /// finer ones only up to a scheduler tick.
    #[test]
    fn whole_second_stamps_get_the_coarse_margin() {
        let t = UNIX_EPOCH + Duration::from_secs(1_000);
        assert!(may_follow(t, t + Duration::from_millis(1_500)));
        assert!(!may_follow(t, t + COARSE_MARGIN));
        let fine = t + Duration::from_millis(1);
        assert!(may_follow(fine, fine + Duration::from_millis(50)));
        assert!(!may_follow(fine, fine + RESCAN_MARGIN));
    }
}
