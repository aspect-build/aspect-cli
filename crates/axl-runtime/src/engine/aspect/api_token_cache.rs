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
/// is resolved to its real path, and it and every directory above it pass
/// [`check_ancestors`].
#[cfg(unix)]
fn private_dir(parent: &Path) -> Result<PathBuf, String> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};
    let uid = uid();
    let unmapped = unmapped_uid(
        fs::read_to_string("/proc/self/uid_map").ok().as_deref(),
        fs::read_to_string("/proc/sys/kernel/overflowuid")
            .ok()
            .as_deref(),
    );
    let parent = fs::canonicalize(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    check_ancestors(&parent, uid, unmapped, |path| {
        let meta = fs::metadata(path).map_err(|e| format!("{}: {e}", path.display()))?;
        Ok((meta.mode(), meta.uid()))
    })?;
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

/// An error naming the first directory from `parent` up to the root that
/// [`lets_others_replace`] what is in it, by the mode and owner `stat` gives
/// for each. Inside a user namespace, the directories above `parent` may also
/// be owned by the [`unmapped_uid`], since the namespace shows root's that way;
/// `parent` itself may not, since the namespace shows any other user's that way
/// too.
#[cfg(unix)]
fn check_ancestors(
    parent: &Path,
    uid: u32,
    unmapped: Option<u32>,
    stat: impl Fn(&Path) -> Result<(u32, u32), String>,
) -> Result<(), String> {
    for ancestor in parent.ancestors() {
        let (mode, owner) = stat(ancestor)?;
        let unmapped = unmapped.filter(|_| ancestor != parent);
        if lets_others_replace(mode, owner, uid, unmapped) {
            return Err(format!(
                "{} lets another user replace what is in it",
                ancestor.display()
            ));
        }
    }
    Ok(())
}

/// Whether a directory of `mode` owned by `owner` lets a user other than `uid`
/// and root rename what is in it: another user owns it, or one can write it
/// and it is not sticky, as `/tmp` is. An `unmapped` owner counts as root.
#[cfg(unix)]
fn lets_others_replace(mode: u32, owner: u32, uid: u32, unmapped: Option<u32>) -> bool {
    let trusted = owner == uid || owner == 0 || Some(owner) == unmapped;
    !trusted || (mode & 0o022 != 0 && mode & 0o1000 == 0)
}

/// The owner a user namespace (a sandbox's) shows for a file whose owner it
/// does not map, such as root: the overflow uid (`overflowuid`, usually 65534),
/// when `uid_map` is not the initial namespace's map of every uid to itself.
/// `None` in the initial namespace, where the overflow uid is a real user
/// (`nobody`), or when either is unknown, as off Linux.
#[cfg(unix)]
fn unmapped_uid(uid_map: Option<&str>, overflowuid: Option<&str>) -> Option<u32> {
    if uid_map?.split_whitespace().eq(["0", "0", "4294967295"]) {
        return None;
    }
    overflowuid?.trim().parse().ok()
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
    /// one or root is refused, sticky or not, since its owner can rename what
    /// is in it; an unmapped owner counts as root only where it is passed.
    #[cfg(unix)]
    #[test]
    fn a_directory_another_user_owns_lets_them_replace_it() {
        for (owner, unmapped) in [(501, None), (0, None), (65534, Some(65534))] {
            assert!(!lets_others_replace(0o755, owner, 501, unmapped), "{owner}");
            assert!(
                !lets_others_replace(0o1777, owner, 501, unmapped),
                "{owner}"
            );
            assert!(lets_others_replace(0o775, owner, 501, unmapped), "{owner}");
        }
        for owner in [502, 65534] {
            assert!(lets_others_replace(0o700, owner, 501, None), "{owner}");
            assert!(lets_others_replace(0o1777, owner, 501, None), "{owner}");
        }
        assert!(lets_others_replace(0o755, 502, 501, Some(65534)));
    }

    /// The unmapped owner is trusted for the directories above the temp dir,
    /// never for the temp dir itself, and only where it is passed.
    #[cfg(unix)]
    #[test]
    fn an_unmapped_owner_is_trusted_only_above_the_temp_dir() {
        let check = |owners: [u32; 3], unmapped| {
            check_ancestors(Path::new("/a/tmp"), 501, unmapped, |path| {
                let owner = match path.to_str().unwrap() {
                    "/" => owners[0],
                    "/a" => owners[1],
                    _ => owners[2],
                };
                Ok((0o755, owner))
            })
        };
        assert!(check([65534, 65534, 501], Some(65534)).is_ok());
        assert!(check([0, 65534, 0], Some(65534)).is_ok());
        let refused = check([65534, 0, 501], None).unwrap_err();
        assert_eq!(refused, "/ lets another user replace what is in it");
        let refused = check([0, 0, 65534], Some(65534)).unwrap_err();
        assert_eq!(refused, "/a/tmp lets another user replace what is in it");
        let refused = check([0, 65534, 501], Some(4242)).unwrap_err();
        assert_eq!(refused, "/a lets another user replace what is in it");
    }

    /// The overflow uid stands for an unmapped owner only inside a user
    /// namespace; in the initial one it is the real `nobody`.
    #[cfg(unix)]
    #[test]
    fn the_overflow_uid_is_unmapped_only_inside_a_user_namespace() {
        let initial = "         0          0 4294967295\n";
        let sandbox = "      1000       1000          1\n";
        let rootless = "         0       1000          1\n         1     100000      65536\n";
        assert_eq!(unmapped_uid(Some(initial), Some("65534\n")), None);
        assert_eq!(unmapped_uid(Some(sandbox), Some("65534\n")), Some(65534));
        assert_eq!(unmapped_uid(Some(rootless), Some("65534\n")), Some(65534));
        assert_eq!(unmapped_uid(Some(sandbox), Some("4242\n")), Some(4242));
        assert_eq!(unmapped_uid(None, Some("65534\n")), None, "no /proc");
        assert_eq!(unmapped_uid(Some(sandbox), None), None);
        assert_eq!(unmapped_uid(Some(sandbox), Some("x")), None);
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
