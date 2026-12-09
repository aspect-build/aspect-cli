//! The lookup of CI's API token, shared by the processes of one CI job
//! (`auth`'s `lookup_api_token`). Bazel starts a credential helper per remote
//! host, and again for each command, each a process of its own; without this,
//! each would read the token from the Buildkite secret store and exchange it
//! again.
//!
//! A file per key in a directory of this user's under the temp dir ([`dir`]),
//! which is used only while this user owns it, no one else can enter it, and
//! no directory above it lets another user replace it ([`private_dir`]).
//! A file holds the exchanged token, short-lived, or that the job defines no
//! token, never the API token itself, and is written `0600` under an exclusive
//! `flock` of its own ([`lock`]): the first process holds it over its lookup,
//! the rest wait for it and read what that one wrote. The key is a digest that
//! names the job or the token it is for, so a persistent runner never hands one
//! job's token to the next. Files a day old, other than a lock in use, are
//! removed whenever one is written ([`prune`]).

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

/// How long a key's files are kept after they were last written.
const KEEP: Duration = Duration::from_secs(24 * 60 * 60);

/// What a key's file holds: the exchanged token, or `None` for a job that
/// defines no token.
#[derive(Serialize, Deserialize)]
struct Cached {
    access_token: Option<String>,
}

/// This user's directory for shared lookups under the temp dir, made if
/// missing. `None` (traced) when it cannot be made, when it or the temp dir
/// fails [`private_dir`]'s checks, or off Unix.
pub(super) fn dir() -> Option<PathBuf> {
    private_dir(&std::env::temp_dir())
        .inspect_err(|e| crate::trace!("CI API token lookup not shared: {e}"))
        .ok()
}

/// `aspect-api-tokens-<uid>` under `parent`, made `0700` if missing, when it
/// is a directory, not a link, that this user owns and no one else can enter.
/// Files in it are opened by path, so no directory on that path may let
/// another user rename what is in it and put their own in its place: `parent`
/// is resolved to its real path, and no directory from it up to the root
/// [`lets_others_replace`] what is in it.
#[cfg(unix)]
fn private_dir(parent: &Path) -> Result<PathBuf, String> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};
    let uid = uid();
    let owners = trusted_owners(uid);
    let parent = fs::canonicalize(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    for ancestor in parent.ancestors() {
        let meta = fs::metadata(ancestor).map_err(|e| format!("{}: {e}", ancestor.display()))?;
        if lets_others_replace(meta.mode(), meta.uid(), &owners) {
            return Err(format!(
                "{} lets another user replace what is in it",
                ancestor.display()
            ));
        }
    }
    let dir = parent.join(format!("aspect-api-tokens-{uid}"));
    match fs::DirBuilder::new().mode(0o700).create(&dir) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(format!("{}: {e}", dir.display())),
    }
    let meta = fs::symlink_metadata(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    if !meta.is_dir() || meta.uid() != uid || meta.mode() & 0o077 != 0 {
        return Err(format!(
            "{} is not a directory of this user's that only it can enter",
            dir.display()
        ));
    }
    Ok(dir)
}

/// Whether a directory of `mode` owned by `owner` lets a user not among
/// `owners` rename what is in it: another user owns it, or one can write it
/// and it is not sticky, as `/tmp` is.
#[cfg(unix)]
fn lets_others_replace(mode: u32, owner: u32, owners: &[u32]) -> bool {
    !owners.contains(&owner) || (mode & 0o022 != 0 && mode & 0o1000 == 0)
}

/// Who may own a directory on the temp dir's path: this user, root, and on
/// Linux the overflow uid (`nobody`), which a user namespace (a sandbox's)
/// shows as the owner of root's directories and any other it does not map.
#[cfg(unix)]
fn trusted_owners(uid: u32) -> Vec<u32> {
    let overflow = fs::read_to_string("/proc/sys/kernel/overflowuid")
        .ok()
        .and_then(|id| id.trim().parse().ok());
    [uid, 0].into_iter().chain(overflow).collect()
}

/// This process's effective user, who owns what it makes.
#[cfg(unix)]
fn uid() -> u32 {
    // SAFETY: geteuid has no preconditions and cannot fail.
    unsafe { libc::geteuid() }
}

#[cfg(not(unix))]
fn private_dir(_parent: &Path) -> Result<PathBuf, String> {
    Err("no private directory off Unix".to_string())
}

/// A key's file, with its lock held until dropped.
pub(super) struct Held {
    path: PathBuf,
    _lock: crate::user_config::FileLock,
}

/// Why [`lock`] gave up: another process held the key's lock until the
/// deadline.
#[derive(Debug)]
pub(super) struct StillHeld;

/// Take `key`'s lock in `dir`, polling until `deadline`, since `flock` takes no
/// timeout. `Ok(None)` (traced) when no lock can be taken there, and the
/// caller goes on without sharing. A lock taken on a file [`prune`] removed
/// meanwhile is let go and taken again ([`is_current`]).
pub(super) fn lock(dir: &Path, key: &str, deadline: Instant) -> Result<Option<Held>, StillHeld> {
    const POLL: Duration = Duration::from_millis(20);
    let path = dir.join(format!("{key}.json"));
    loop {
        match crate::user_config::try_lock(&path) {
            Ok(Some(lock)) if is_current(&lock, &path) => {
                return Ok(Some(Held { path, _lock: lock }));
            }
            Ok(_) => {}
            Err(e) => {
                crate::trace!("CI API token lookup not shared: {e}");
                return Ok(None);
            }
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(StillHeld);
        }
        std::thread::sleep(POLL.min(left));
    }
}

/// Whether `lock` is on the file now at `path`'s lock path. [`prune`] removes
/// an old lock file while holding it, so a process that opened that file just
/// before and locks it just after would hold a lock no other process can see,
/// while the next one makes a new file there and locks that.
#[cfg(unix)]
fn is_current(lock: &crate::user_config::FileLock, path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let linked = fs::symlink_metadata(crate::user_config::lock_path(path));
    match (lock.metadata(), linked) {
        (Ok(held), Ok(linked)) => held.dev() == linked.dev() && held.ino() == linked.ino(),
        _ => false,
    }
}

#[cfg(not(unix))]
fn is_current(_lock: &crate::user_config::FileLock, _path: &Path) -> bool {
    true
}

impl Held {
    /// What the key's file holds: `None` when it has none to read, `Some(None)`
    /// when the job defines no token.
    pub(super) fn read(&self) -> Option<Option<String>> {
        let text = fs::read_to_string(&self.path).ok()?;
        let cached: Cached = serde_json::from_str(&text).ok()?;
        Some(cached.access_token)
    }

    /// Replace the key's file with `access_token`, `None` for a job that
    /// defines no token. Best effort (traced): a process that cannot write it
    /// still has its answer, and the next one looks the token up again.
    pub(super) fn write(&self, access_token: Option<&str>) {
        let cached = Cached {
            access_token: access_token.map(str::to_owned),
        };
        if let Err(e) = replace(&self.path, &cached) {
            crate::trace!("CI API token lookup not shared: {e}");
        }
        if let Some(dir) = self.path.parent() {
            prune(dir, &self.path);
        }
    }
}

/// Write `cached` to `path` through a `0600` temp file beside it, which only
/// the holder of `path`'s lock writes.
fn replace(path: &Path, cached: &Cached) -> std::io::Result<()> {
    let temp = path.with_extension("json.tmp");
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(&temp)?;
    file.write_all(&serde_json::to_vec(cached)?)?;
    drop(file);
    fs::rename(&temp, path)
}

/// Remove the files in `dir` last written [`KEEP`] ago or more, other than
/// `written` and its lock: the lookups of jobs long finished, and their locks.
/// A lock is never written, so one in use can be that old too (a token kept
/// for weeks); it is removed only while this process holds it, so no other
/// process loses a lock it holds to a fresh file in its place, and one that
/// locks it after it is gone takes the fresh one instead ([`lock`]).
fn prune(dir: &Path, written: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let own = written.file_name().unwrap_or_default().to_string_lossy();
    for entry in entries.flatten() {
        let stale = entry
            .metadata()
            .and_then(|meta| meta.modified())
            .is_ok_and(|modified| modified.elapsed().is_ok_and(|age| age >= KEEP));
        let name = entry.file_name().to_string_lossy().into_owned();
        if !stale || name.contains(&*own) {
            continue;
        }
        let _free = match name.strip_prefix('.').and_then(|n| n.strip_suffix(".lock")) {
            Some(locked) => match crate::user_config::try_lock(&dir.join(locked)) {
                Ok(Some(lock)) => Some(lock),
                _ => continue,
            },
            None => None,
        };
        let _ = fs::remove_file(entry.path());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn the_directory_is_private_to_this_user() {
        use std::os::unix::fs::PermissionsExt;
        let parent = tempfile::tempdir().unwrap();

        let dir = private_dir(parent.path()).unwrap();
        let mode = fs::metadata(&dir).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
        assert_eq!(
            private_dir(parent.path()).unwrap(),
            dir,
            "made once, then reused"
        );

        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        let refused = private_dir(parent.path()).unwrap_err();
        assert!(refused.contains("only it can enter"), "{refused}");
    }

    /// A temp dir another user could rename the directory in is refused,
    /// unless it is sticky, as `/tmp` is.
    #[cfg(unix)]
    #[test]
    fn a_temp_dir_others_can_write_is_refused_unless_sticky() {
        use std::os::unix::fs::PermissionsExt;
        let parent = tempfile::tempdir().unwrap();

        fs::set_permissions(parent.path(), fs::Permissions::from_mode(0o777)).unwrap();
        let refused = private_dir(parent.path()).unwrap_err();
        assert!(refused.contains("another user"), "{refused}");
        assert!(
            !parent
                .path()
                .join(format!("aspect-api-tokens-{}", uid()))
                .exists(),
            "nothing is made there"
        );

        fs::set_permissions(parent.path(), fs::Permissions::from_mode(0o1777)).unwrap();
        assert!(private_dir(parent.path()).is_ok());
    }

    /// A temp dir under a directory another user could rename it in is
    /// refused too, whether named directly or through a link.
    #[cfg(unix)]
    #[test]
    fn a_temp_dir_under_one_others_can_write_is_refused() {
        use std::os::unix::fs::PermissionsExt;
        let above = tempfile::tempdir().unwrap();
        let parent = above.path().join("tmp");
        fs::create_dir(&parent).unwrap();
        let link = tempfile::tempdir().unwrap();
        let linked = link.path().join("tmp");
        std::os::unix::fs::symlink(&parent, &linked).unwrap();
        assert!(private_dir(&linked).is_ok());

        fs::set_permissions(above.path(), fs::Permissions::from_mode(0o777)).unwrap();
        for named in [&parent, &linked] {
            let refused = private_dir(named).unwrap_err();
            assert!(refused.contains("another user"), "{refused}");
        }
    }

    /// A directory on the temp dir's path owned by a user other than this
    /// one, root or the overflow uid is refused, sticky or not, since its owner
    /// can rename what is in it.
    #[cfg(unix)]
    #[test]
    fn a_directory_another_user_owns_lets_them_replace_it() {
        let owners = [501, 0, 65534];
        for owner in owners {
            assert!(!lets_others_replace(0o755, owner, &owners), "{owner}");
            assert!(!lets_others_replace(0o1777, owner, &owners), "{owner}");
            assert!(lets_others_replace(0o775, owner, &owners), "{owner}");
        }
        assert!(lets_others_replace(0o700, 502, &owners));
        assert!(lets_others_replace(0o1777, 502, &owners));
    }

    #[cfg(unix)]
    #[test]
    fn a_link_in_place_of_the_directory_is_refused() {
        let parent = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        let uid = uid();
        std::os::unix::fs::symlink(
            elsewhere.path(),
            parent.path().join(format!("aspect-api-tokens-{uid}")),
        )
        .unwrap();

        assert!(private_dir(parent.path()).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn a_written_lookup_reads_back_and_its_file_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);

        let held = lock(dir.path(), "k", deadline).unwrap().unwrap();
        assert_eq!(held.read(), None, "nothing written yet");
        held.write(Some("jwt"));
        assert_eq!(held.read(), Some(Some("jwt".to_string())));
        held.write(None);
        assert_eq!(held.read(), Some(None), "a job with no token");

        let mode = fs::metadata(dir.path().join("k.json"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    /// A second taker of a held key waits for it, and gives up at its deadline.
    /// The wait runs on a thread of its own, so a lock that ignored its
    /// deadline fails the test rather than hanging it.
    #[cfg(unix)]
    #[test]
    fn a_held_key_is_waited_for_until_the_deadline() {
        let dir = tempfile::tempdir().unwrap();
        let held = lock(dir.path(), "k", Instant::now() + Duration::from_secs(5))
            .unwrap()
            .unwrap();

        let started = Instant::now();
        let waited = Duration::from_millis(300);
        let (sender, receiver) = std::sync::mpsc::channel();
        let path = dir.path().to_path_buf();
        std::thread::spawn(move || {
            let _ = sender.send(lock(&path, "k", started + waited).is_err());
        });
        let gave_up = receiver
            .recv_timeout(waited + Duration::from_secs(5))
            .expect("the wait ignored its deadline");
        assert!(gave_up);
        assert!(started.elapsed() >= waited);
        assert!(
            lock(dir.path(), "other", Instant::now()).unwrap().is_some(),
            "another key is not held up"
        );

        drop(held);
        assert!(lock(dir.path(), "k", Instant::now()).unwrap().is_some());
    }

    /// A lock on a lock file that is gone, or that another file has replaced,
    /// is not current: its holder shares it with no one ([`prune`]).
    #[cfg(unix)]
    #[test]
    fn a_lock_on_a_removed_lock_file_is_not_current() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("k.json");
        let lock_file = crate::user_config::lock_path(&path);
        let old = crate::user_config::try_lock(&path).unwrap().unwrap();
        assert!(is_current(&old, &path));

        fs::remove_file(&lock_file).unwrap();
        assert!(!is_current(&old, &path), "removed");
        let new = crate::user_config::try_lock(&path).unwrap().unwrap();
        assert!(!is_current(&old, &path), "replaced");
        assert!(is_current(&new, &path));
    }

    #[cfg(unix)]
    #[test]
    fn writing_removes_files_a_day_old() {
        let dir = tempfile::tempdir().unwrap();
        let old = dir.path().join("old.json");
        let recent = dir.path().join("recent.json");
        fs::write(&old, "{}").unwrap();
        fs::write(&recent, "{}").unwrap();
        let day_ago = std::time::SystemTime::now() - KEEP - Duration::from_secs(60);
        fs::File::options()
            .write(true)
            .open(&old)
            .unwrap()
            .set_modified(day_ago)
            .unwrap();

        let held = lock(dir.path(), "k", Instant::now()).unwrap().unwrap();
        held.write(Some("jwt"));

        assert!(!old.exists());
        assert!(recent.exists());
        assert_eq!(held.read(), Some(Some("jwt".to_string())));
    }

    /// A day-old lock is removed only while no process holds it: a key in use
    /// for longer than a day keeps its lock, and so stays held by one process.
    #[cfg(unix)]
    #[test]
    fn writing_keeps_an_old_lock_that_is_held() {
        let dir = tempfile::tempdir().unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let in_use = lock(dir.path(), "in-use", deadline).unwrap().unwrap();
        let free = lock(dir.path(), "free", deadline).unwrap().unwrap();
        drop(free);
        let day_ago = std::time::SystemTime::now() - KEEP - Duration::from_secs(60);
        for key in ["in-use", "free"] {
            fs::File::options()
                .write(true)
                .open(dir.path().join(format!(".{key}.json.lock")))
                .unwrap()
                .set_modified(day_ago)
                .unwrap();
        }

        lock(dir.path(), "k", deadline)
            .unwrap()
            .unwrap()
            .write(Some("jwt"));

        assert!(dir.path().join(".in-use.json.lock").exists());
        assert!(!dir.path().join(".free.json.lock").exists());
        assert!(
            lock(dir.path(), "in-use", Instant::now()).is_err(),
            "the lock in use is still the one held"
        );
        drop(in_use);
    }
}
