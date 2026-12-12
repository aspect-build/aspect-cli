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
//! job's token to the next.
//!
//! Every process of this user's can read the directory, other jobs on a
//! persistent runner included, so each file is sealed ([`Seal`]) with a key
//! derived from a secret only the processes it is meant for hold, and which
//! lets its holder do the lookup itself: the API token, or the Buildkite job's
//! agent token. A file another process cannot open, or that was written
//! without that secret, reads as nothing there, so neither a reader nor a
//! forger without it learns or decides anything. Files whose token has expired,
//! and any a day old other than a lock in use, are removed whenever one is
//! written ([`prune`]).

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ring::aead;
use serde::{Deserialize, Serialize};

/// How long a key's files are kept after they were last written.
const KEEP: Duration = Duration::from_secs(24 * 60 * 60);

/// The extension of a key's file.
const EXTENSION: &str = "sealed";

/// What a key's file holds: the exchanged token, or `None` for a job that
/// defines no token.
#[derive(Serialize, Deserialize)]
struct Cached {
    access_token: Option<String>,
}

/// The length of a file's header: when its token expires, as big-endian Unix
/// seconds, `0` for none. Not secret, so [`prune`] reads it without the key;
/// sealed as associated data, so it cannot be changed unnoticed.
const HEADER: usize = 8;

/// The HKDF `info` a [`Seal`]'s key is derived with, which no other use of
/// the same secret shares.
const SEAL_INFO: &[u8] = b"aspect-cli api-token-cache aes-256-gcm v1";

/// The key a lookup's file is sealed with: AES-256-GCM, its key derived with
/// HKDF-SHA256 from a secret ([`Seal::new`]). A file is its header, a random
/// nonce, then the sealed [`Cached`], authenticated together with the file's
/// key name and header, so a file moved to another key's name, or whose
/// header was changed, does not open.
pub(super) struct Seal(aead::LessSafeKey);

impl Seal {
    /// The seal for files whose readers all hold `secret`.
    pub(super) fn new(secret: &[u8]) -> Self {
        let prk = ring::hkdf::Salt::new(ring::hkdf::HKDF_SHA256, &[]).extract(secret);
        let okm = prk
            .expand(&[SEAL_INFO], &aead::AES_256_GCM)
            .expect("an AES-256 key is within HKDF-SHA256's output limit");
        Seal(aead::LessSafeKey::new(aead::UnboundKey::from(okm)))
    }

    /// `plain` sealed as `name`'s file, with `expires` as its header.
    fn seal(&self, name: &str, expires: u64, plain: &[u8]) -> std::io::Result<Vec<u8>> {
        use ring::rand::SecureRandom;
        let mut nonce = [0u8; aead::NONCE_LEN];
        ring::rand::SystemRandom::new()
            .fill(&mut nonce)
            .map_err(|_| std::io::Error::other("no random nonce"))?;
        let header = expires.to_be_bytes();
        let mut sealed = plain.to_vec();
        self.0
            .seal_in_place_append_tag(
                aead::Nonce::assume_unique_for_key(nonce),
                aead::Aad::from(associated(name, &header)),
                &mut sealed,
            )
            .map_err(|_| std::io::Error::other("sealing failed"))?;
        Ok([&header[..], &nonce, &sealed].concat())
    }

    /// What `name`'s file `bytes` holds, or `None` when they do not open
    /// with this seal: sealed with another secret, changed, or cut short.
    fn open(&self, name: &str, bytes: &[u8]) -> Option<Vec<u8>> {
        let (header, rest) = bytes.split_at_checked(HEADER)?;
        let (nonce, sealed) = rest.split_at_checked(aead::NONCE_LEN)?;
        let nonce = aead::Nonce::try_assume_unique_for_key(nonce).ok()?;
        let mut sealed = sealed.to_vec();
        let plain = self
            .0
            .open_in_place(
                nonce,
                aead::Aad::from(associated(name, header)),
                &mut sealed,
            )
            .ok()?;
        Some(plain.to_vec())
    }
}

/// The data a file's seal authenticates beside what it holds: its key name and
/// its header.
fn associated(name: &str, header: &[u8]) -> Vec<u8> {
    [name.as_bytes(), b"\0", header].concat()
}

/// When the key's file at `path` says its token expires, in Unix seconds,
/// read from its header alone; `None` for one with no expiry or no header.
fn expiry(path: &Path) -> Option<u64> {
    use std::io::Read;
    let mut header = [0u8; HEADER];
    fs::File::open(path).ok()?.read_exact(&mut header).ok()?;
    Some(u64::from_be_bytes(header)).filter(|&expires| expires != 0)
}

/// This user's directory for shared lookups under the temp dir, made if
/// missing. Checked each time it is asked for, once per shareable lookup that
/// memory cannot answer, so a long-lived process never goes on using one that
/// has since been removed, and perhaps made again by another user. `None`
/// (traced) when it cannot be made, when it or the temp dir fails
/// [`private_dir`]'s checks, or off Unix.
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

/// A key's file, with its lock held until dropped, and the seal it is
/// read and written with.
pub(super) struct Held {
    path: PathBuf,
    name: String,
    seal: Seal,
    _lock: crate::user_config::FileLock,
}

/// Why [`lock`] gave up: another process held the key's lock until the
/// deadline.
#[derive(Debug)]
pub(super) struct StillHeld;

/// Take `key`'s lock in `dir`, polling until `deadline`, since `flock` takes no
/// timeout, to read and write its file with `seal`. `Ok(None)` (traced) when
/// no lock can be taken there, and the caller goes on without sharing. A lock
/// taken on a file [`prune`] removed meanwhile is let go and taken again
/// ([`take`]).
pub(super) fn lock(
    dir: &Path,
    key: &str,
    seal: Seal,
    deadline: Instant,
) -> Result<Option<Held>, StillHeld> {
    const POLL: Duration = Duration::from_millis(20);
    let path = dir.join(format!("{key}.{EXTENSION}"));
    loop {
        match take(&path) {
            Ok(Some(lock)) => {
                return Ok(Some(Held {
                    path,
                    name: key.to_string(),
                    seal,
                    _lock: lock,
                }));
            }
            Ok(None) => {}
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

/// `path`'s lock, taken without waiting, when no other process holds it and
/// it is on the file now at its lock path ([`is_current`]); `Ok(None)`
/// otherwise.
fn take(path: &Path) -> Result<Option<crate::user_config::FileLock>, String> {
    Ok(crate::user_config::try_lock(path)?.filter(|lock| is_current(lock, path)))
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
    /// What the key's file holds: `None` when it has none that opens with
    /// this seal, `Some(None)` when the job defines no token.
    pub(super) fn read(&self) -> Option<Option<String>> {
        let bytes = fs::read(&self.path).ok()?;
        let plain = self.seal.open(&self.name, &bytes)?;
        let cached: Cached = serde_json::from_slice(&plain).ok()?;
        Some(cached.access_token)
    }

    /// Replace the key's file with `access_token`, which expires at
    /// `expires` (Unix seconds) when given, or `None` for a job that defines
    /// no token. Best effort (traced): a process that cannot write it still
    /// has its answer, and the next one looks the token up again.
    pub(super) fn write(&self, access_token: Option<&str>, expires: Option<u64>) {
        let cached = Cached {
            access_token: access_token.map(str::to_owned),
        };
        let written = serde_json::to_vec(&cached)
            .map_err(std::io::Error::from)
            .and_then(|plain| self.seal.seal(&self.name, expires.unwrap_or(0), &plain))
            .and_then(|sealed| replace(&self.path, &sealed));
        if let Err(e) = written {
            crate::trace!("CI API token lookup not shared: {e}");
        }
        if let Some(dir) = self.path.parent() {
            prune(dir, &self.path);
        }
    }
}

/// Write `bytes` to `path` through a `0600` temp file beside it, which only
/// the holder of `path`'s lock writes.
fn replace(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let temp = path.with_extension(format!("{EXTENSION}.tmp"));
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(&temp)?;
    file.write_all(bytes)?;
    drop(file);
    fs::rename(&temp, path)
}

/// Remove the files in `dir` that are done with, other than `written` and its
/// lock: a key's file whose token has expired, by its header ([`expiry`]),
/// and any file last written [`KEEP`] ago or more, the lookups and locks of
/// jobs long finished. A file removed just as its key's holder replaces it
/// costs that key one more lookup. A lock is never written, so one in use can
/// be that old too (a token kept for weeks); it is removed only while this
/// process holds the file at its path ([`take`]), so no other process loses a
/// lock it holds to a fresh file in its place, and one that locks it after it
/// is gone takes the fresh one instead ([`lock`]).
fn prune(dir: &Path, written: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let own = written.file_name().unwrap_or_default().to_string_lossy();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.contains(&*own) {
            continue;
        }
        let expired = || {
            name.ends_with(&format!(".{EXTENSION}"))
                && expiry(&entry.path()).is_some_and(|expires| expires <= now)
        };
        let stale = entry
            .metadata()
            .and_then(|meta| meta.modified())
            .is_ok_and(|modified| modified.elapsed().is_ok_and(|age| age >= KEEP));
        if !stale && !expired() {
            continue;
        }
        let _free = match name.strip_prefix('.').and_then(|n| n.strip_suffix(".lock")) {
            Some(locked) => match take(&dir.join(locked)) {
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

    /// The seal of the lookups of the source secret `secret`.
    fn seal(secret: &str) -> Seal {
        Seal::new(secret.as_bytes())
    }

    /// `key`'s lock in `dir`, sealed with `secret`, taken at once.
    fn held(dir: &Path, key: &str, secret: &str) -> Held {
        lock(dir, key, seal(secret), Instant::now())
            .unwrap()
            .unwrap()
    }

    /// Now, in Unix seconds.
    fn now() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs()
    }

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

    /// The directory is checked each time it is asked for: a long-lived
    /// process never goes on using one that has since stopped passing the
    /// checks, or been removed (and perhaps made again by another user), and
    /// makes it again once removed. Runs in a child of this test binary with
    /// a temp dir of its own, so it neither reads nor changes the machine's.
    #[cfg(unix)]
    #[test]
    fn the_directory_is_checked_each_time_it_is_asked_for() {
        use std::os::unix::fs::PermissionsExt;
        const CHILD: &str = "ASPECT_API_TOKEN_CACHE_TEST_CHILD";
        const NAME: &str = "engine::aspect::api_token_cache::tests::the_directory_is_checked_each_time_it_is_asked_for";
        if std::env::var_os(CHILD).is_some() {
            let made = dir().expect("the directory is made");
            fs::set_permissions(&made, fs::Permissions::from_mode(0o755)).unwrap();
            assert_eq!(dir(), None, "one others can enter is refused");
            fs::remove_dir(&made).unwrap();
            assert_eq!(dir(), Some(made), "a removed one is made again");
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([NAME, "--exact", "--test-threads=1"])
            .env(CHILD, "1")
            .env("TMPDIR", temp.path())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "the child ran no test"
        );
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

        let held = held(dir.path(), "k", "source");
        assert_eq!(held.read(), None, "nothing written yet");
        held.write(Some("jwt.payload.sig"), Some(now() + 3600));
        assert_eq!(held.read(), Some(Some("jwt.payload.sig".to_string())));
        let bytes = fs::read(dir.path().join("k.sealed")).unwrap();
        assert!(
            !bytes.windows(7).any(|w| w == b"payload"),
            "the token is sealed"
        );
        held.write(None, None);
        assert_eq!(held.read(), Some(None), "a job with no token");

        let mode = fs::metadata(dir.path().join("k.sealed"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    /// A file sealed with one source secret reads as nothing with another:
    /// a process that does not hold the secret learns nothing from it, and
    /// goes on to look the token up itself.
    #[cfg(unix)]
    #[test]
    fn a_file_sealed_with_another_secret_reads_as_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let written = held(dir.path(), "k", "token-a");
        written.write(Some("jwt"), Some(now() + 3600));
        written.write(None, None);
        drop(written);

        assert_eq!(held(dir.path(), "k", "token-b").read(), None);
        assert_eq!(held(dir.path(), "k", "token-a").read(), Some(None));
    }

    /// A file changed after it was sealed, one moved to another key's name,
    /// and one another process wrote without the secret (a forged answer that
    /// the job defines no token, say) all read as nothing.
    #[cfg(unix)]
    #[test]
    fn a_file_changed_moved_or_forged_reads_as_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("k.sealed");
        held(dir.path(), "k", "source").write(Some("jwt"), Some(now() + 3600));
        let sealed = fs::read(&path).unwrap();

        for at in [0, HEADER, HEADER + aead::NONCE_LEN, sealed.len() - 1] {
            let mut changed = sealed.clone();
            changed[at] ^= 1;
            fs::write(&path, &changed).unwrap();
            assert_eq!(held(dir.path(), "k", "source").read(), None, "byte {at}");
        }
        fs::write(&path, &sealed[..sealed.len() - 1]).unwrap();
        assert_eq!(held(dir.path(), "k", "source").read(), None, "cut short");

        fs::write(dir.path().join("other.sealed"), &sealed).unwrap();
        assert_eq!(held(dir.path(), "other", "source").read(), None, "moved");

        fs::write(&path, br#"{"access_token":null}"#).unwrap();
        assert_eq!(held(dir.path(), "k", "source").read(), None, "forged");
        let forged = seal("guess").seal("k", 0, br#"{"access_token":null}"#);
        fs::write(&path, forged.unwrap()).unwrap();
        assert_eq!(
            held(dir.path(), "k", "source").read(),
            None,
            "sealed by a guess"
        );

        fs::write(&path, &sealed).unwrap();
        assert_eq!(
            held(dir.path(), "k", "source").read(),
            Some(Some("jwt".to_string()))
        );
    }

    /// Writing removes another key's file once its token has expired, by its
    /// header, and keeps one still current and one with no token.
    #[cfg(unix)]
    #[test]
    fn writing_removes_files_whose_token_has_expired() {
        let dir = tempfile::tempdir().unwrap();
        held(dir.path(), "expired", "a").write(Some("jwt"), Some(now() - 1));
        held(dir.path(), "current", "b").write(Some("jwt"), Some(now() + 3600));
        held(dir.path(), "no-token", "c").write(None, None);

        held(dir.path(), "k", "d").write(Some("jwt"), Some(now() + 3600));

        assert!(!dir.path().join("expired.sealed").exists());
        assert!(dir.path().join("current.sealed").exists());
        assert!(dir.path().join("no-token.sealed").exists());
        assert!(dir.path().join("k.sealed").exists());
    }

    /// A second taker of a held key waits for it, and gives up at its deadline.
    /// The wait runs on a thread of its own, so a lock that ignored its
    /// deadline fails the test rather than hanging it.
    #[cfg(unix)]
    #[test]
    fn a_held_key_is_waited_for_until_the_deadline() {
        let dir = tempfile::tempdir().unwrap();
        let held = lock(
            dir.path(),
            "k",
            seal("s"),
            Instant::now() + Duration::from_secs(5),
        )
        .unwrap()
        .unwrap();

        let started = Instant::now();
        let waited = Duration::from_millis(300);
        let (sender, receiver) = std::sync::mpsc::channel();
        let path = dir.path().to_path_buf();
        std::thread::spawn(move || {
            let _ = sender.send(lock(&path, "k", seal("s"), started + waited).is_err());
        });
        let gave_up = receiver
            .recv_timeout(waited + Duration::from_secs(5))
            .expect("the wait ignored its deadline");
        assert!(gave_up);
        assert!(started.elapsed() >= waited);
        assert!(
            lock(dir.path(), "other", seal("s"), Instant::now())
                .unwrap()
                .is_some(),
            "another key is not held up"
        );

        drop(held);
        assert!(
            lock(dir.path(), "k", seal("s"), Instant::now())
                .unwrap()
                .is_some()
        );
    }

    /// A lock on a lock file that is gone, or that another file has replaced,
    /// is not current: its holder shares it with no one ([`prune`]).
    #[cfg(unix)]
    #[test]
    fn a_lock_on_a_removed_lock_file_is_not_current() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("k.sealed");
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
        let old = dir.path().join("old.sealed");
        let recent = dir.path().join("recent.sealed");
        fs::write(&old, "{}").unwrap();
        fs::write(&recent, "{}").unwrap();
        let day_ago = std::time::SystemTime::now() - KEEP - Duration::from_secs(60);
        fs::File::options()
            .write(true)
            .open(&old)
            .unwrap()
            .set_modified(day_ago)
            .unwrap();

        let held = held(dir.path(), "k", "s");
        held.write(Some("jwt"), None);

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
        let in_use = lock(dir.path(), "in-use", seal("s"), deadline)
            .unwrap()
            .unwrap();
        let free = lock(dir.path(), "free", seal("s"), deadline)
            .unwrap()
            .unwrap();
        drop(free);
        let day_ago = std::time::SystemTime::now() - KEEP - Duration::from_secs(60);
        for key in ["in-use", "free"] {
            fs::File::options()
                .write(true)
                .open(dir.path().join(format!(".{key}.sealed.lock")))
                .unwrap()
                .set_modified(day_ago)
                .unwrap();
        }

        held(dir.path(), "k", "s").write(Some("jwt"), None);

        assert!(dir.path().join(".in-use.sealed.lock").exists());
        assert!(!dir.path().join(".free.sealed.lock").exists());
        assert!(
            lock(dir.path(), "in-use", seal("s"), Instant::now()).is_err(),
            "the lock in use is still the one held"
        );
        drop(in_use);
    }

    /// A day-old lock path is removed only while the file this process
    /// locked is the one at it. Two writers pruning one lock at once can
    /// leave the second holding the file the first removed, while a third
    /// process has made a new one there and holds it; removing the path then
    /// would take the third's lock from under it. A link at the lock path
    /// makes the file locked another one here, as that race does.
    #[cfg(unix)]
    #[test]
    fn writing_keeps_a_lock_path_whose_file_it_did_not_lock() {
        let dir = tempfile::tempdir().unwrap();
        let elsewhere = dir.path().join("elsewhere");
        fs::write(&elsewhere, "").unwrap();
        let linked = dir.path().join(".linked.sealed.lock");
        std::os::unix::fs::symlink(&elsewhere, &linked).unwrap();
        let day_ago =
            nix::sys::time::TimeSpec::new((now() - KEEP.as_secs() - 60).try_into().unwrap(), 0);
        nix::sys::stat::utimensat(
            nix::fcntl::AT_FDCWD,
            &linked,
            &day_ago,
            &day_ago,
            nix::sys::stat::UtimensatFlags::NoFollowSymlink,
        )
        .unwrap();

        held(dir.path(), "k", "s").write(Some("jwt"), None);

        assert!(fs::symlink_metadata(&linked).is_ok(), "removed");
    }
}
