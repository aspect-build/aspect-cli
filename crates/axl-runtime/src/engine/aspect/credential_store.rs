//! Persistent credential storage for `aspect auth`: a `{ profile: T }` map held in
//! one of two backends behind [`CredentialStore`].
//!
//! Generic in `T`, and deliberately incurious about it — `auth` stores a map of
//! its own (a credential per deployment) as the value, which this never has to
//! know. What it owns is backend selection, whole-map read/write, and the
//! tolerance rules below.
//!
//! - **keyring** - the OS secret service (macOS Keychain, the Linux kernel's
//!   session keyring, Windows Credential Manager), holding the whole map as one
//!   entry. The default on developer machines.
//! - **file** - a `0600` JSON file. The fallback where no secret service is
//!   available (a CI container with no session keyring, a macOS daemon or
//!   fresh `HOME` with no default keychain, or a default keychain whose file
//!   was deleted), or when forced via `$ASPECT_CREDENTIALS_FILE`.
//!
//! CI relies on the file backend: `aspect auth login --with-api-token` persists
//! the exchanged JWT, and a later step of the same job reads it back. A `0600`
//! file on the job's filesystem survives between steps and is torn down with the
//! job; persistence only needs to span steps within one job. (The
//! `$ASPECT_API_TOKEN` env var is a separate in-memory path that never persists.)
//!
//! Backend selection (`CredentialStore::resolve`): `$ASPECT_CREDENTIALS_FILE`
//! forces the file backend at that path; otherwise the keyring is used when its
//! store exists ([`keyring_available`], probed once per process), else the file
//! backend at the default path.
//!
//! Read/write semantics: an absent entry/file reads as "no credentials". A
//! genuine read failure — the secret service unreachable, or a file that can't be
//! read — is surfaced as an error (never an empty map), so a subsequent whole-set
//! `save_all` cannot silently overwrite credentials it only failed to read. A
//! stored value that *is* readable but unparseable (a legacy/corrupt layout) also
//! reads as "no credentials" (see [`parse_stored_map`]), so it means "re-run
//! login" rather than a hard error blocking every command.
//!
//! Keychain dialogs (macOS): a Keychain access may need the user to answer a
//! dialog first (access for a binary macOS has not approved, which a
//! development build is after every rebuild, or a locked keychain). Where no
//! one can answer one, on CI, over SSH or under a coding agent
//! ([`unattended_from`]), the process's accesses run with dialogs off
//! ([`dialogs_off`]) and one that needed a dialog fails with
//! [`KeychainNeedsDialog`]. A best-effort reader (`credentials`, `list` or
//! `deployment_summary` with `required = False`) takes it as "logged out"; a
//! required one ends its task with its message, without a traceback.
//! Elsewhere the dialog shows, and an access still waiting on it after a
//! moment says so ([`keychain_access`]).
//!
//! An empty keyring falls back to the default-path file, where releases before
//! the keyring backend stored credentials in an older layout that only the
//! caller can read; see [`migrate_legacy_file`].

use std::collections::HashMap;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use serde::Serialize;
use serde::de::DeserializeOwned;

/// Keyring service name under which all profile entries are stored.
const KEYRING_SERVICE: &str = "Aspect";

/// Environment variable forcing the file backend at a given path (headless CI).
const CREDENTIALS_FILE_ENV: &str = "ASPECT_CREDENTIALS_FILE";

/// The default file-backend path, also where releases before the keyring backend
/// stored credentials.
fn default_file_path() -> anyhow::Result<PathBuf> {
    let home =
        dirs::home_dir().ok_or_else(|| anyhow::anyhow!("unable to determine home directory"))?;
    Ok(home.join(".aspect").join("credentials.json"))
}

/// Where credentials for a profile are persisted. One value type (`T`) is stored
/// per profile name; `T` is (de)serialized as JSON.
pub(crate) enum CredentialStore {
    /// OS secret service; the whole `{ profile: T }` map is one entry under
    /// [`KEYRING_SERVICE`] / [`KEYRING_ACCOUNT`].
    Keyring,
    /// A single `0600` JSON file holding `{ profile: T }`.
    File(PathBuf),
}

impl CredentialStore {
    /// Resolve the active backend: `$ASPECT_CREDENTIALS_FILE` forces the file
    /// backend; otherwise prefer the keyring when it has a store
    /// ([`keyring_available`]), else fall back to the default file path.
    pub(crate) fn resolve() -> anyhow::Result<Self> {
        Self::resolve_with(std::env::var_os(CREDENTIALS_FILE_ENV))
    }

    /// [`resolve`](Self::resolve) with the `$ASPECT_CREDENTIALS_FILE` value
    /// passed in.
    fn resolve_with(file_override: Option<std::ffi::OsString>) -> anyhow::Result<Self> {
        if let Some(path) = file_override {
            return Ok(Self::File(PathBuf::from(path)));
        }
        if keyring_available() {
            Ok(Self::Keyring)
        } else {
            Ok(Self::File(default_file_path()?))
        }
    }

    /// All stored profile → value pairs. An absent entry/file is an empty map
    /// (not logged in). An IO/service read failure (secret service unreachable, a
    /// file that can't be read) is an error rather than an empty map, so a
    /// subsequent `save_all` never overwrites good credentials it merely failed to
    /// read. A readable-but-unparseable stored value (a legacy/corrupt layout) is
    /// treated as empty on both backends — see [`parse_stored_map`] — so it means
    /// "re-run login", not a hard error on every command.
    ///
    /// An empty keyring reads the default-path file through `parse_legacy`, moving
    /// what it recognizes into the keyring; see [`migrate_legacy_file`].
    pub(crate) fn load_all<T, P>(&self, parse_legacy: P) -> anyhow::Result<HashMap<String, T>>
    where
        T: DeserializeOwned + Serialize,
        P: FnOnce(&str) -> Option<HashMap<String, T>>,
    {
        match self {
            Self::Keyring => {
                let map = keyring_load_all()?;
                if !map.is_empty() {
                    return Ok(map);
                }
                match default_file_path() {
                    Ok(path) => Ok(migrate_legacy_file(
                        &path,
                        parse_legacy,
                        keyring_save_all,
                        keyring_load_all,
                    )),
                    Err(_) => Ok(map),
                }
            }
            Self::File(path) => file_load_all(path),
        }
    }

    /// The file whose lock ([`crate::user_config::lock`]) serializes this
    /// store's writers: the file itself, or, for the keyring, the file
    /// backend's default path, which a keyring store never writes to.
    pub(crate) fn lock_anchor(&self) -> anyhow::Result<PathBuf> {
        match self {
            Self::Keyring => default_file_path(),
            Self::File(path) => Ok(path.clone()),
        }
    }

    /// Replace the entire stored set with `map`.
    pub(crate) fn save_all<T: Serialize>(&self, map: &HashMap<String, T>) -> anyhow::Result<()> {
        match self {
            Self::Keyring => keyring_save_all(map),
            Self::File(path) => file_save_all(path, map),
        }
    }
}

/// Keyring account under which the whole credential set is stored as one JSON
/// blob. Storing the full `{ profile: T }` map in a single entry makes writes
/// atomic (one `set_password`), removes the need for a separate profile index,
/// and lets a read cleanly distinguish "no credentials yet" (entry absent) from
/// "service unavailable" (any other error) — so a transient read failure never
/// causes a save to overwrite good credentials with a partial set.
const KEYRING_ACCOUNT: &str = "credentials";

fn keyring_entry() -> anyhow::Result<keyring::Entry> {
    keyring::Entry::new(KEYRING_SERVICE, KEYRING_ACCOUNT)
        .map_err(|e| anyhow::anyhow!("failed to open keyring entry: {e}"))
}

/// Whether the OS secret service can hold credentials, probed once per process.
///
/// Opening the entry fails where no service exists at all (Linux opens the
/// session keyring up front, so a container without one fails here). Other
/// platforms open lazily, so a missing store only shows on first access:
/// [`store_present`] checks for one and [`keyring_usable`] judges the result.
fn keyring_available() -> bool {
    static AVAILABLE: OnceLock<bool> = OnceLock::new();
    *AVAILABLE.get_or_init(|| keyring_entry().is_ok_and(|entry| store_present(&entry)))
}

/// Whether the user's default keychain exists. Looks the keychain up the way
/// keyring does before every access, then asks for its status, without
/// reading the entry, so the probe never raises a keychain access or unlock
/// prompt. The status catches a default that names a keychain file since
/// deleted (`errSecNoSuchKeychain`), which the lookup alone does not: saving
/// to it fails, and keyring reports it as `NoStorageAccess`.
#[cfg(target_os = "macos")]
fn store_present(_: &keyring::Entry) -> bool {
    use security_framework::os::macos::keychain::{SecKeychain, SecPreferencesDomain};
    keyring_usable(
        &SecKeychain::default_for_domain(SecPreferencesDomain::User)
            .and_then(|keychain| keychain_status(&keychain))
            .map_err(keyring::macos::decode_error),
    )
}

/// `SecKeychainGetStatus`, which security-framework does not wrap. Fails for a
/// keychain whose file is gone; a locked keychain is a status, not a failure.
#[cfg(target_os = "macos")]
fn keychain_status(
    keychain: &security_framework::os::macos::keychain::SecKeychain,
) -> security_framework::base::Result<()> {
    use core_foundation::base::TCFType;
    unsafe extern "C" {
        fn SecKeychainGetStatus(keychain: *const std::ffi::c_void, status: *mut u32) -> i32;
    }
    let mut status = 0;
    // SAFETY: a live keychain reference and a valid out-pointer.
    match unsafe { SecKeychainGetStatus(keychain.as_CFTypeRef(), &mut status) } {
        0 => Ok(()),
        code => Err(security_framework::base::Error::from_code(code)),
    }
}

/// Whether a read of the entry finds a store (Windows reports a missing logon
/// session only on access).
#[cfg(not(target_os = "macos"))]
fn store_present(entry: &keyring::Entry) -> bool {
    keyring_usable(&entry.get_password())
}

/// Whether a keyring access leaves the keyring usable. Only a missing store rules
/// it out (`NoStorageAccess`, or macOS's "no default keychain", which keyring
/// reports as a `PlatformFailure`): there is nothing stored there to lose. Any
/// other failure keeps the keyring, so [`CredentialStore::load_all`] reports it
/// instead of reading an empty file over credentials it holds.
fn keyring_usable<T>(access: &keyring::Result<T>) -> bool {
    match access {
        Err(keyring::Error::NoStorageAccess(_)) => false,
        Err(keyring::Error::PlatformFailure(e)) => !no_default_keychain(e.as_ref()),
        _ => true,
    }
}

/// Whether `err` is macOS's `errSecNoDefaultKeychain`: the user has no default
/// keychain, as under a daemon or a fresh `HOME`.
#[cfg(target_os = "macos")]
fn no_default_keychain(err: &(dyn std::error::Error + Send + Sync + 'static)) -> bool {
    const ERR_SEC_NO_DEFAULT_KEYCHAIN: i32 = -25307;
    err.downcast_ref::<security_framework::base::Error>()
        .is_some_and(|e| e.code() == ERR_SEC_NO_DEFAULT_KEYCHAIN)
}

#[cfg(not(target_os = "macos"))]
fn no_default_keychain(_: &(dyn std::error::Error + Send + Sync + 'static)) -> bool {
    false
}

/// Parse a stored `{ profile: T }` blob, treating an unparseable one (a corrupt or
/// differently-shaped layout) as "no credentials" rather than an error, so the user
/// re-runs `aspect auth login` instead of every command hard-failing. Shared by
/// both backends so the tolerance is identical.
fn parse_stored_map<T: DeserializeOwned>(raw: &str) -> HashMap<String, T> {
    serde_json::from_str(raw).unwrap_or_default()
}

fn keyring_load_all<T: DeserializeOwned>() -> anyhow::Result<HashMap<String, T>> {
    let entry = keyring_entry()?;
    match keychain_access(|| entry.get_password()) {
        Ok(raw) => Ok(parse_stored_map(&raw)),
        Err(keyring::Error::NoEntry) => Ok(HashMap::new()),
        Err(e) => Err(access_error("failed to read credentials from keyring", e)),
    }
}

/// The credentials in the legacy file at `path`, moved into the keyring through
/// `save` so upgrading users stay logged in.
///
/// `parse` decides what is legacy: it returns `None` for anything it does not
/// recognize as an older layout, the current layout included. A current-layout
/// file at the default path is the file backend's own store, written on a run
/// where the keyring was unreachable, and must stay put so such a run still finds
/// it.
///
/// The credentials are returned only once `load` reads every profile back, and
/// the file is deleted then too. A failed or partial write returns nothing and
/// keeps the file for the next run: handing the credentials out anyway would let
/// a later keyring write adopt them while the file survives, so a logout would
/// bring them back. An unreadable file reads as nothing to migrate rather than
/// failing every command.
fn migrate_legacy_file<T, P, S, L>(path: &Path, parse: P, save: S, load: L) -> HashMap<String, T>
where
    P: FnOnce(&str) -> Option<HashMap<String, T>>,
    S: FnOnce(&HashMap<String, T>) -> anyhow::Result<()>,
    L: FnOnce() -> anyhow::Result<HashMap<String, T>>,
{
    let raw = match fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return HashMap::new(),
        Err(e) => {
            tracing::warn!(
                "not migrating legacy credentials from {}: {e}",
                path.display()
            );
            return HashMap::new();
        }
    };
    let Some(legacy) = parse(&raw).filter(|m| !m.is_empty()) else {
        return HashMap::new();
    };
    let complete = save(&legacy)
        .and_then(|()| load())
        .map(|stored| legacy.keys().all(|k| stored.contains_key(k)));
    match complete {
        Ok(true) => {}
        Ok(false) => {
            tracing::warn!("legacy credentials did not read back from the keyring");
            return HashMap::new();
        }
        Err(e) => {
            tracing::warn!("could not migrate legacy credentials into the keyring: {e}");
            return HashMap::new();
        }
    }
    match fs::remove_file(path) {
        Ok(()) => {}
        // A concurrent invocation migrated the same file first.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => tracing::warn!(
            "migrated credentials but could not remove {}: {e}",
            path.display()
        ),
    }
    legacy
}

fn keyring_save_all<T: Serialize>(map: &HashMap<String, T>) -> anyhow::Result<()> {
    let entry = keyring_entry()?;
    if map.is_empty() {
        // `logout --all`: remove the entry entirely (a NoEntry on next load is
        // simply "no credentials").
        return match keychain_access(|| entry.delete_credential()) {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(e) => Err(access_error("failed to clear credentials from keyring", e)),
        };
    }
    let json = serde_json::to_string(map)
        .map_err(|e| anyhow::anyhow!("failed to serialize credentials: {e}"))?;
    keychain_access(|| entry.set_password(&json))
        .map_err(|e| access_error("failed to write credentials to keyring", e))
}

/// Why no one can answer a macOS Keychain dialog, or `None` when someone may:
/// a CI job, an SSH session (the dialog opens on the Mac's own screen, not the
/// remote user's), or a coding agent running the CLI. `var` reads one
/// environment variable.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn unattended_from(var: impl Fn(&str) -> Option<OsString>) -> Option<&'static str> {
    if crate::ci::is_ci_from(&var) {
        Some("a CI job")
    } else if crate::ssh::in_ssh_session(&var) {
        Some("an SSH session")
    } else if crate::agent::detected(&var) {
        Some("a coding agent")
    } else {
        None
    }
}

/// A Keychain access that needed a dialog answered (access for this binary,
/// which macOS asks for again after every rebuild of a development build, or
/// the keychain unlocked) where no one can answer one ([`unattended_from`]).
#[derive(Debug)]
pub(crate) struct KeychainNeedsDialog {
    /// What runs the CLI, from [`unattended_from`].
    pub(crate) why: &'static str,
}

impl std::fmt::Display for KeychainNeedsDialog {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "the macOS Keychain needs a dialog answered before this binary can use \
             Aspect's credentials, and no one can answer it in {}: approve the binary (run \
             an aspect command once in a terminal on this Mac and choose Always Allow) or \
             unlock the keychain (`security unlock-keychain`), or set \
             {CREDENTIALS_FILE_ENV} to keep credentials in a file",
            self.why
        )
    }
}

impl std::error::Error for KeychainNeedsDialog {}

/// A failed keyring access as an error ([`access_error_with`] for this
/// process's [`dialogs_off`]).
fn access_error(what: &str, e: keyring::Error) -> anyhow::Error {
    access_error_with(dialogs_off(), what, e)
}

/// A failed keyring access as an error: [`KeychainNeedsDialog`] where the access ran
/// with dialogs off (`off` says why) and macOS refused it for want of one,
/// else `what` and the access's own error.
fn access_error_with(off: Option<&'static str>, what: &str, e: keyring::Error) -> anyhow::Error {
    match off.filter(|_| interaction_refused(&e)) {
        Some(why) => KeychainNeedsDialog { why }.into(),
        None => anyhow::anyhow!("{what}: {e}"),
    }
}

/// Why this process's Keychain accesses run with dialogs off, or `None` when
/// they may show one. Decided on the first access: where no one can answer a
/// dialog ([`unattended_from`]), macOS is told to show none for the rest of
/// the process, so every access, on any thread (an MCP server's tool calls),
/// runs with them off. `None` too should turning them off fail; the accesses
/// may then show a dialog, as an attended run's do.
#[cfg(target_os = "macos")]
fn dialogs_off() -> Option<&'static str> {
    use security_framework::os::macos::keychain::SecKeychain;
    static OFF: OnceLock<Option<&'static str>> = OnceLock::new();
    *OFF.get_or_init(|| {
        let why = unattended_from(|name| std::env::var_os(name))?;
        let guard = SecKeychain::disable_user_interaction().ok()?;
        std::mem::forget(guard);
        Some(why)
    })
}

#[cfg(not(target_os = "macos"))]
fn dialogs_off() -> Option<&'static str> {
    None
}

/// How long a Keychain access waits on a dialog before the CLI says so.
const DIALOG_NOTICE_AFTER: std::time::Duration = std::time::Duration::from_secs(2);

/// Run one Keychain access. With dialogs off ([`dialogs_off`]) one that needs
/// a dialog fails at once ([`interaction_refused`]). Otherwise the dialog
/// shows, and an access still waiting after [`DIALOG_NOTICE_AFTER`] says what
/// it waits on.
fn keychain_access<T>(access: impl FnOnce() -> keyring::Result<T>) -> keyring::Result<T> {
    if !cfg!(target_os = "macos") || dialogs_off().is_some() {
        return access();
    }
    with_notice(DIALOG_NOTICE_AFTER, access, || {
        crate::diag::info(&format!(
            "waiting for the macOS Keychain to let this binary use Aspect's credentials: \
             answer its dialog, or set {CREDENTIALS_FILE_ENV} to keep credentials in a file"
        ))
    })
}

/// Run `work`, calling `notice` once should it still be running after `after`.
/// `notice` can still run as `work` returns, but never after `with_notice` has.
fn with_notice<T>(
    after: std::time::Duration,
    work: impl FnOnce() -> T,
    notice: impl FnOnce() + Send + 'static,
) -> T {
    let (done, waiting) = std::sync::mpsc::channel::<()>();
    let timer = std::thread::spawn(move || {
        if waiting.recv_timeout(after) == Err(std::sync::mpsc::RecvTimeoutError::Timeout) {
            notice();
        }
    });
    let result = work();
    drop(done);
    let _ = timer.join();
    result
}

/// Whether `e` is how macOS refuses an access that needed a dialog while
/// dialogs are off: `errSecInteractionNotAllowed` for a locked keychain,
/// `errSecAuthFailed` for an item whose access list does not name this binary
/// (seen on macOS 26). Asked only where dialogs are off ([`access_error`]), so
/// an authentication failure elsewhere reports as its own error.
#[cfg(target_os = "macos")]
fn interaction_refused(e: &keyring::Error) -> bool {
    const ERR_SEC_AUTH_FAILED: i32 = -25293;
    const ERR_SEC_INTERACTION_NOT_ALLOWED: i32 = -25308;
    matches!(e, keyring::Error::PlatformFailure(inner)
    if inner.downcast_ref::<security_framework::base::Error>().is_some_and(|e| {
        matches!(e.code(), ERR_SEC_AUTH_FAILED | ERR_SEC_INTERACTION_NOT_ALLOWED)
    }))
}

#[cfg(not(target_os = "macos"))]
fn interaction_refused(_: &keyring::Error) -> bool {
    false
}

fn file_load_all<T: DeserializeOwned>(path: &Path) -> anyhow::Result<HashMap<String, T>> {
    match fs::read_to_string(path) {
        Ok(content) => Ok(parse_stored_map(&content)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(HashMap::new()),
        Err(e) => Err(anyhow::anyhow!("failed to read {}: {e}", path.display())),
    }
}

fn file_save_all<T: Serialize>(path: &Path, map: &HashMap<String, T>) -> anyhow::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| anyhow::anyhow!("failed to create {}: {e}", parent.display()))?;
    }
    let json = serde_json::to_string_pretty(map)
        .map_err(|e| anyhow::anyhow!("failed to serialize credentials: {e}"))?;
    fs::write(path, &json)
        .map_err(|e| anyhow::anyhow!("failed to write {}: {e}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))
            .map_err(|e| anyhow::anyhow!("failed to set credentials permissions: {e}"))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A legacy `credentials.json` in a fresh temp dir holding one profile, in
    /// a layout [`legacy`] recognizes.
    fn legacy_file() -> (tempfile::TempDir, PathBuf, HashMap<String, String>) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("credentials.json");
        fs::write(&path, r#"{"default": 7}"#).unwrap();
        let migrated = HashMap::from([("default".to_string(), "7".to_string())]);
        (dir, path, migrated)
    }

    /// A stand-in legacy parser: integer values are the older layout, string
    /// values (what this store would write) are current and yield `None`.
    fn legacy(raw: &str) -> Option<HashMap<String, String>> {
        let old: HashMap<String, i64> = serde_json::from_str(raw).ok()?;
        Some(old.into_iter().map(|(k, v)| (k, v.to_string())).collect())
    }

    #[test]
    fn migration_moves_the_legacy_file_into_the_keyring() {
        let (_dir, path, migrated) = legacy_file();
        let written = std::cell::RefCell::new(HashMap::new());
        let got = migrate_legacy_file(
            &path,
            legacy,
            |m: &HashMap<String, String>| {
                *written.borrow_mut() = m.clone();
                Ok(())
            },
            || Ok(written.borrow().clone()),
        );
        assert_eq!(got, migrated);
        assert_eq!(*written.borrow(), migrated);
        assert!(
            !path.exists(),
            "a completed migration removes the legacy file"
        );
    }

    #[test]
    fn a_failed_keyring_write_keeps_the_file_and_returns_nothing() {
        let (_dir, path, _) = legacy_file();
        let got = migrate_legacy_file(
            &path,
            legacy,
            |_: &HashMap<String, String>| Err(anyhow::anyhow!("keyring locked")),
            || unreachable!("nothing to read back after a failed write"),
        );
        assert!(got.is_empty());
        assert!(path.exists());
    }

    #[test]
    fn a_partial_read_back_keeps_the_file_and_returns_nothing() {
        let (_dir, path, _) = legacy_file();
        let got = migrate_legacy_file(
            &path,
            legacy,
            |_: &HashMap<String, String>| Ok(()),
            || Ok(HashMap::new()),
        );
        assert!(got.is_empty());
        assert!(path.exists());
    }

    #[test]
    fn a_current_layout_file_is_left_for_the_file_backend() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("credentials.json");
        let current = HashMap::from([("default".to_string(), "tok".to_string())]);
        file_save_all(&path, &current).unwrap();
        let got = migrate_legacy_file(
            &path,
            legacy,
            |_: &HashMap<String, String>| unreachable!("nothing to write"),
            || unreachable!("nothing to read back"),
        );
        assert!(got.is_empty());
        assert_eq!(file_load_all::<String>(&path).unwrap(), current);
    }

    #[test]
    fn a_file_removed_by_a_concurrent_migration_still_migrates() {
        let (_dir, path, migrated) = legacy_file();
        let got = migrate_legacy_file(
            &path,
            legacy,
            |_: &HashMap<String, String>| {
                fs::remove_file(&path).unwrap();
                Ok(())
            },
            || Ok(migrated.clone()),
        );
        assert_eq!(got, migrated);
    }

    #[test]
    fn no_legacy_file_means_nothing_to_migrate() {
        let dir = tempfile::tempdir().unwrap();
        let got: HashMap<String, String> = migrate_legacy_file(
            &dir.path().join("credentials.json"),
            legacy,
            |_| unreachable!("nothing to write"),
            || unreachable!("nothing to read back"),
        );
        assert!(got.is_empty());
    }

    #[test]
    fn file_backend_round_trips_and_is_empty_when_absent() {
        let dir = std::env::temp_dir().join(format!("aspect-cred-test-{}", std::process::id()));
        let path = dir.join("credentials.json");
        let store = CredentialStore::File(path.clone());

        // Absent file → empty, not an error.
        let loaded: HashMap<String, String> = store.load_all(legacy).unwrap();
        assert!(loaded.is_empty());

        let mut map = HashMap::new();
        map.insert("default".to_string(), "tok-a".to_string());
        map.insert("acme".to_string(), "tok-b".to_string());
        store.save_all(&map).unwrap();

        let back: HashMap<String, String> = store.load_all(legacy).unwrap();
        assert_eq!(back, map);

        // Saving a smaller set replaces the whole file (logout semantics).
        let mut one = HashMap::new();
        one.insert("acme".to_string(), "tok-b".to_string());
        store.save_all(&one).unwrap();
        let back: HashMap<String, String> = store.load_all(legacy).unwrap();
        assert_eq!(back, one);

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn file_backend_is_0600() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("aspect-cred-perm-{}", std::process::id()));
        let path = dir.join("credentials.json");
        let store = CredentialStore::File(path.clone());
        let mut map = HashMap::new();
        map.insert("default".to_string(), "tok".to_string());
        store.save_all(&map).unwrap();
        let mode = fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        let _ = fs::remove_dir_all(&dir);
    }

    #[derive(serde::Deserialize)]
    struct FakeEntry {
        #[allow(dead_code)]
        access_token: String,
    }

    // A legacy blob whose profile values are bare strings (the pre-struct layout)
    // no longer deserializes into the entry struct.
    const LEGACY_BLOB: &str = r#"{"default":"tok-legacy"}"#;

    #[test]
    fn parse_stored_map_tolerates_unparseable_blob() {
        // The shared tolerance both backends rely on: an unparseable blob reads as
        // "no credentials" (a re-login prompt) rather than a hard error blocking
        // every command. This is the keyring crash path, which has no hermetic
        // keyring to drive directly.
        let parsed: HashMap<String, FakeEntry> = parse_stored_map(LEGACY_BLOB);
        assert!(parsed.is_empty());
        assert_eq!(
            parse_stored_map::<String>(r#"not json at all"#).len(),
            0,
            "non-JSON also reads as empty"
        );
    }

    #[test]
    fn file_backend_tolerates_unparseable_blob() {
        let dir = std::env::temp_dir().join(format!("aspect-cred-legacy-{}", std::process::id()));
        let path = dir.join("credentials.json");
        fs::create_dir_all(&dir).unwrap();
        fs::write(&path, LEGACY_BLOB).unwrap();
        let loaded: HashMap<String, FakeEntry> = file_load_all(&path).unwrap();
        assert!(loaded.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn only_a_missing_store_rules_the_keyring_out() {
        let platform = || Box::new(std::io::Error::other("platform")) as _;
        assert!(keyring_usable(&Ok("{}")));
        assert!(keyring_usable::<()>(&Err(keyring::Error::NoEntry)));
        assert!(keyring_usable::<()>(&Err(keyring::Error::PlatformFailure(
            platform()
        ))));
        assert!(!keyring_usable::<()>(&Err(
            keyring::Error::NoStorageAccess(platform())
        )));
    }

    /// Goes through keyring's own `decode_error`, which also pins our
    /// `security-framework` to keyring's: a mismatch fails to compile rather than
    /// silently missing the downcast.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_missing_default_keychain_rules_the_keyring_out() {
        let status = |code| {
            Err::<(), _>(keyring::macos::decode_error(
                security_framework::base::Error::from_code(code),
            ))
        };
        assert!(!keyring_usable(&status(-25307)), "errSecNoDefaultKeychain");
        assert!(!keyring_usable(&status(-25294)), "errSecNoSuchKeychain");
        assert!(
            keyring_usable(&status(-25308)),
            "errSecInteractionNotAllowed: a locked keychain"
        );
        assert!(keyring_usable(&status(-25300)), "errSecItemNotFound");
    }

    /// `SecKeychainOpen` does not check the path, so this is a reference to a
    /// keychain file that is gone, as a stale default is.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_missing_keychain_file_fails_its_status() {
        use security_framework::os::macos::keychain::SecKeychain;
        let dir = std::env::temp_dir().join(format!("aspect-cred-kc-{}", std::process::id()));
        let keychain = SecKeychain::open(dir.join("gone.keychain-db")).unwrap();
        let status = keychain_status(&keychain);
        assert_eq!(status.unwrap_err().code(), -25294, "errSecNoSuchKeychain");
        assert!(!keyring_usable(
            &status.map_err(keyring::macos::decode_error)
        ));
    }

    #[test]
    fn env_override_forces_file_backend() {
        let store = CredentialStore::resolve_with(Some("/tmp/aspect-forced.json".into())).unwrap();
        assert!(
            matches!(store, CredentialStore::File(p) if p == PathBuf::from("/tmp/aspect-forced.json"))
        );
    }

    /// The environment `vars` describes, for [`unattended_from`].
    fn env<'a>(vars: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<OsString> + 'a {
        move |name| {
            vars.iter()
                .find(|(k, _)| *k == name)
                .map(|(_, v)| OsString::from(v))
        }
    }

    #[test]
    fn ci_ssh_and_coding_agents_leave_no_one_to_answer_a_dialog() {
        assert_eq!(unattended_from(env(&[])), None);
        for (value, why) in [
            ("", Some("a CI job")),
            ("0", None),
            ("false", None),
            ("FALSE", None),
            ("true", Some("a CI job")),
            ("1", Some("a CI job")),
        ] {
            assert_eq!(unattended_from(env(&[("CI", value)])), why, "CI={value:?}");
        }
        assert_eq!(
            unattended_from(env(&[("BUILDKITE", "true")])),
            Some("a CI job")
        );
        assert_eq!(
            unattended_from(env(&[("SSH_CONNECTION", "10.0.0.1 22 10.0.0.2 22")])),
            Some("an SSH session")
        );
        // A forwarded X display does not show a macOS dialog.
        assert_eq!(
            unattended_from(env(&[
                ("SSH_TTY", "/dev/ttys001"),
                ("DISPLAY", "localhost:10.0")
            ])),
            Some("an SSH session")
        );
        assert_eq!(unattended_from(env(&[("SSH_TTY", "")])), None);
        assert_eq!(
            unattended_from(env(&[("CLAUDECODE", "1")])),
            Some("a coding agent")
        );
        assert_eq!(unattended_from(env(&[("CLAUDECODE", "")])), None);
        assert_eq!(
            unattended_from(env(&[("CI", "true"), ("CLAUDECODE", "1")])),
            Some("a CI job")
        );
    }

    #[test]
    fn keychain_needs_dialog_is_found_under_added_context() {
        use anyhow::Context;
        let e: anyhow::Result<()> = Err(KeychainNeedsDialog { why: "a CI job" }.into());
        let e = e.context("resolving the Aspect access token").unwrap_err();
        assert!(e.downcast_ref::<KeychainNeedsDialog>().is_some());
    }

    #[test]
    fn a_notice_comes_while_the_work_still_runs() {
        use std::time::Duration;
        // The work waits for the notice, so the notice must come, whatever
        // the machine's load.
        let (noticed, heard) = std::sync::mpsc::channel();
        let out = with_notice(
            Duration::from_millis(10),
            || heard.recv_timeout(Duration::from_secs(30)).is_ok(),
            move || noticed.send(()).unwrap(),
        );
        assert!(out, "the notice came while the work ran");
    }

    #[test]
    fn no_notice_comes_once_the_work_has_returned() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        let noticed = Arc::new(AtomicBool::new(false));
        let flag = noticed.clone();
        let out = with_notice(
            std::time::Duration::from_secs(30),
            || 7,
            move || flag.store(true, Ordering::SeqCst),
        );
        assert_eq!(out, 7);
        // `with_notice` joins its timer, so a notice would have come by now.
        assert!(!noticed.load(Ordering::SeqCst));
    }

    #[test]
    fn the_error_says_who_cannot_answer_and_how_to_go_on() {
        let msg = KeychainNeedsDialog {
            why: "an SSH session",
        }
        .to_string();
        assert!(msg.contains("in an SSH session"), "{msg}");
        assert!(msg.contains("Always Allow"), "{msg}");
        assert!(msg.contains("security unlock-keychain"), "{msg}");
        assert!(msg.contains(CREDENTIALS_FILE_ENV), "{msg}");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn only_a_refused_dialog_reads_as_interaction_refused() {
        let failure = |code| {
            keyring::Error::PlatformFailure(Box::new(security_framework::base::Error::from_code(
                code,
            )))
        };
        assert!(interaction_refused(&failure(-25308)));
        assert!(interaction_refused(&failure(-25293)));
        assert!(!interaction_refused(&failure(-25307)));
        assert!(!interaction_refused(&keyring::Error::NoEntry));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_refused_access_needs_a_dialog_only_where_dialogs_are_off() {
        let failure = || {
            keyring::Error::PlatformFailure(Box::new(security_framework::base::Error::from_code(
                -25293,
            )))
        };
        let off = access_error_with(Some("a CI job"), "failed to read", failure());
        assert!(off.downcast_ref::<KeychainNeedsDialog>().is_some(), "{off}");
        let on = access_error_with(None, "failed to read", failure());
        assert!(on.downcast_ref::<KeychainNeedsDialog>().is_none());
        assert!(on.to_string().starts_with("failed to read: "), "{on}");
    }
}
