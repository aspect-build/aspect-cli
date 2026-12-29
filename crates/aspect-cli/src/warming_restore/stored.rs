//! Restores with the CLI stored in the current archive, the one that wrote
//! it, in place of this one.
//!
//! CI jobs can write the bucket and the restore runs as root, so a stored CLI
//! runs only when it is a newer release or pre-release built for this runner,
//! signed by a release key, and its bytes match the signed digest. Unless it
//! restores an archive, the restore is left to this CLI.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;

use aspect_warming::layout::{CACHE_POINTER, parse_version};
use aspect_warming::store::{MAX_SMALL_OBJECT, Store};
use aspect_warming::stored_cli::{self, StoredCli, runner_target};

use super::{COMMAND, DELEGATED_ENV, Request, line, one_line};

/// The exit codes of a restore that restored an archive.
const RESTORED: [i32; 3] = [0, 10, 11];
/// The exit codes of a restore that restored nothing and left nothing
/// partly restored: no archive (20), cleared (21, 23, 24), or an environment
/// it could not use (2).
const RESTORED_NOTHING: [i32; 5] = [2, 20, 21, 23, 24];

/// What became of the restore when the archive holds another CLI.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Delegation {
    /// The stored CLI restored an archive and exited with this code.
    Restored(u8),
    /// No stored CLI ran; nothing was touched.
    Declined,
    /// The stored CLI ran and restored nothing. `dirty` when it ended without
    /// an outcome (a crash, a signal, or an unclearable partial restore), so
    /// the warming paths may hold part of an archive.
    Failed { dirty: bool },
}

/// Runs the stored CLI when there is one to run.
pub(super) async fn restore_with_stored_cli<S: Store>(
    store: &S,
    request: &Request,
    err: &mut dyn Write,
) -> Delegation {
    let Some(target) = runner_target() else {
        return Delegation::Declined;
    };
    let this = This {
        version: aspect_telemetry::cargo_pkg_short_version(),
        target,
        work_dir: work_dir(),
    };
    delegate(store, request, err, &this).await
}

/// This CLI, and where it keeps a stored one.
struct This {
    version: String,
    target: String,
    /// Outside the warming paths, which the restore clears.
    work_dir: PathBuf,
}

async fn delegate<S: Store>(
    store: &S,
    request: &Request,
    err: &mut dyn Write,
    this: &This,
) -> Delegation {
    if request.delegated {
        return Delegation::Declined;
    }
    let Some(generation) = store
        .get_at_most(CACHE_POINTER, MAX_SMALL_OBJECT)
        .await
        .ok()
        .flatten()
        .and_then(|pointer| parse_version(&pointer))
    else {
        return Delegation::Declined;
    };
    let cli = match stored_cli::stored(store, &generation).await {
        Ok(Some(cli)) => cli,
        Ok(None) => return Delegation::Declined,
        Err(e) => {
            line(
                err,
                format_args!(
                    "[WARMING] Ignoring the CLI stored in version {generation}: {}; restoring with aspect-cli {}",
                    one_line(&e),
                    this.version
                ),
            );
            return Delegation::Declined;
        }
    };
    if same_release(&cli.version, &this.version) && cli.target == this.target {
        return Delegation::Declined;
    }
    let code = match run_stored(store, request, err, this, &generation, &cli).await {
        Ok(code) => code,
        Err(reason) => {
            line(
                err,
                format_args!(
                    "[WARMING] Not running aspect-cli {} stored in version {generation}: {reason}; restoring with aspect-cli {}",
                    cli.version, this.version
                ),
            );
            return Delegation::Declined;
        }
    };
    if RESTORED.contains(&code) {
        return Delegation::Restored(code as u8);
    }
    let dirty = !RESTORED_NOTHING.contains(&code);
    let what = if dirty {
        "failed and may have left part of an archive"
    } else {
        "restored nothing"
    };
    line(
        err,
        format_args!(
            "[WARMING] aspect-cli {} stored in version {generation} {what} (exit {code}); restoring with aspect-cli {}",
            cli.version, this.version
        ),
    );
    Delegation::Failed { dirty }
}

/// Checks, fetches and runs `cli`, returning its exit code, or why it did
/// not run.
async fn run_stored<S: Store>(
    store: &S,
    request: &Request,
    err: &mut dyn Write,
    this: &This,
    generation: &str,
    cli: &StoredCli,
) -> Result<i32, String> {
    if cli.target != this.target {
        return Err(format!("it is built for {}", cli.target));
    }
    // An older release has nothing this one cannot restore, and refusing it
    // keeps a planted old release from running as root.
    if !is_newer(&cli.version, &this.version) {
        return Err(format!("it is not newer than aspect-cli {}", this.version));
    }
    cli.verify(&request.release_keys)
        .map_err(|e| one_line(&e))?;
    // Owner-only whatever the umask: the binary is checked here, then run as root.
    let dir = tempfile::Builder::new()
        .prefix(".warming-cli.")
        .permissions(std::os::unix::fs::PermissionsExt::from_mode(0o700))
        .tempdir_in(&this.work_dir)
        .map_err(|e| format!("creating a directory in {}: {e}", this.work_dir.display()))?;
    let path = dir.path().join(stored_cli::BINARY);
    stored_cli::fetch(store, generation, &cli.sha256, &path)
        .await
        .map_err(|e| one_line(&e))?;
    line(
        err,
        format_args!(
            "[WARMING] Restoring with aspect-cli {} stored in version {generation}",
            cli.version
        ),
    );
    let _ = err.flush();
    run(&path).map_err(|e| format!("running it: {e}"))
}

/// `version` without a pre-release's trailing `-pre`: a release and a
/// pre-release of the same version are tagged on the same commit.
fn without_pre(version: &str) -> &str {
    version.strip_suffix("-pre").unwrap_or(version)
}

/// Whether `a` and `b` are one version, ignoring a trailing `-pre`
/// ([`without_pre`]). Such a stored CLI is declined without a message, as the
/// running CLI's own version is.
fn same_release(a: &str, b: &str) -> bool {
    without_pre(a) == without_pre(b)
}

/// Whether dotted version `a` is newer than `b`, ignoring a trailing `-pre`
/// ([`without_pre`]); false when either is not all numbers, as an unstamped
/// build's `0.0.0-dev` is not.
fn is_newer(a: &str, b: &str) -> bool {
    let parse = |v: &str| {
        without_pre(v)
            .split('.')
            .map(str::parse::<u64>)
            .collect::<Result<Vec<_>, _>>()
            .ok()
    };
    match (parse(a), parse(b)) {
        (Some(a), Some(b)) => a > b,
        _ => false,
    }
}

/// Runs the stored CLI at `path` in this process's environment and returns
/// its exit code, -1 for a signal.
fn run(path: &Path) -> std::io::Result<i32> {
    let mut command = Command::new(path);
    // Every release must keep this command: an older bundled CLI passes a
    // newer stored one nothing else.
    command.arg(COMMAND).env(DELEGATED_ENV, "1");
    // The bootstrap clears the warming paths when this CLI dies, so the stored
    // CLI must not go on writing into them.
    #[cfg(target_os = "linux")]
    unsafe {
        use std::os::unix::process::CommandExt;
        let parent = libc::getpid();
        command.pre_exec(move || {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            // The parent died before the signal was armed.
            if libc::getppid() != parent {
                return Err(std::io::Error::from_raw_os_error(libc::ESRCH));
            }
            Ok(())
        });
    }
    // A process forked by another thread while `path` was open for writing
    // holds it until that process execs, and the exec fails with ETXTBSY.
    let mut attempts = 0;
    loop {
        match command.status() {
            Ok(status) => return Ok(status.code().unwrap_or(-1)),
            Err(e) if e.raw_os_error() == Some(libc::ETXTBSY) && attempts < 20 => {
                attempts += 1;
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            Err(e) => return Err(e),
        }
    }
}

/// The directory of this executable, the bootstrap's own, else the temp dir.
fn work_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf))
        .unwrap_or_else(std::env::temp_dir)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use std::os::unix::fs::PermissionsExt;

    use aspect_warming::store::LocalStore;
    use bytes::Bytes;
    use ring::rand::SystemRandom;
    use ring::signature::{Ed25519KeyPair, KeyPair};

    use super::super::tests::{env_in, prepare};
    use super::*;

    const TARGET: &str = "x86_64-unknown-linux-musl";
    /// The running CLI's version; the stored one is 2026.1.2 unless a test
    /// says otherwise.
    const THIS: &str = "2026.1.1";

    /// A bucket whose current archive stores `script` as the CLI, signed by
    /// a test release key, and a request that trusts that key.
    struct Setup {
        dir: tempfile::TempDir,
        store: LocalStore,
        request: Request,
        key: Ed25519KeyPair,
    }

    impl Setup {
        async fn new(script: &str, version: &str, target: &str) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let exe = dir.path().join("exe");
            fs::write(&exe, script).unwrap();
            let store = LocalStore::new(dir.path().join("bucket"));
            store
                .put(CACHE_POINTER, Bytes::from_static(b"100\n"))
                .await
                .unwrap();
            let pkcs8 = Ed25519KeyPair::generate_pkcs8(&SystemRandom::new()).unwrap();
            let key = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).unwrap();
            let data = fs::read(&exe).unwrap();
            let cli = StoredCli::of(&data, version, target);
            let signature = key.sign(cli.signed_message().as_bytes());
            let cli = cli.with_signature(signature.as_ref());
            stored_cli::store(&store, "100", &cli, data).await.unwrap();
            let (request, err) = prepare(&env_in(dir.path(), &[]));
            let mut request = request.unwrap_or_else(|_| panic!("{err}"));
            request.release_keys = vec![key.public_key().as_ref().try_into().unwrap()];
            Self {
                dir,
                store,
                request,
                key,
            }
        }

        /// Rewrites the stored CLI's description.
        async fn describe(&self, change: impl FnOnce(&mut StoredCli, &Ed25519KeyPair)) {
            let mut cli = stored_cli::stored(&self.store, "100")
                .await
                .unwrap()
                .unwrap();
            change(&mut cli, &self.key);
            let key = format!("archives/warming-100/{}", stored_cli::METADATA);
            self.store
                .put(&key, Bytes::from(serde_json::to_vec(&cli).unwrap()))
                .await
                .unwrap();
        }

        async fn delegate(&self) -> (Delegation, String) {
            self.delegate_as(THIS).await
        }

        /// [`Self::delegate`] with the running CLI at `version`.
        async fn delegate_as(&self, version: &str) -> (Delegation, String) {
            let this = This {
                version: version.into(),
                target: TARGET.into(),
                work_dir: self.dir.path().to_path_buf(),
            };
            let mut err = Vec::new();
            let code = delegate(&self.store, &self.request, &mut err, &this).await;
            (code, String::from_utf8(err).unwrap())
        }

        fn leftovers(&self) -> Vec<String> {
            fs::read_dir(self.dir.path())
                .unwrap()
                .map(|e| e.unwrap().file_name().into_string().unwrap())
                .filter(|name| name.starts_with(".warming-cli."))
                .collect()
        }
    }

    /// A stored CLI that records its arguments and environment, then exits
    /// with `code`.
    fn recorder(dir: &Path, code: i32) -> String {
        let out = dir.join("ran");
        format!(
            "#!/bin/sh\necho \"$*\" > '{}'\necho \"${DELEGATED_ENV}\" >> '{}'\nexit {code}\n",
            out.display(),
            out.display()
        )
    }

    #[tokio::test]
    async fn runs_the_stored_cli_without_arguments() {
        let scratch = tempfile::tempdir().unwrap();
        let setup = Setup::new(&recorder(scratch.path(), 10), "2026.1.2", TARGET).await;
        let (code, err) = setup.delegate().await;
        assert_eq!(code, Delegation::Restored(10), "{err}");
        assert_eq!(
            err,
            "[WARMING] Restoring with aspect-cli 2026.1.2 stored in version 100\n"
        );
        let ran = fs::read_to_string(scratch.path().join("ran")).unwrap();
        assert_eq!(ran, format!("{COMMAND}\n1\n"));
        assert!(setup.leftovers().is_empty(), "{:?}", setup.leftovers());
    }

    #[tokio::test]
    async fn runs_a_stored_pre_release() {
        let scratch = tempfile::tempdir().unwrap();
        let setup = Setup::new(&recorder(scratch.path(), 10), "2026.1.2-pre", TARGET).await;
        let (code, err) = setup.delegate().await;
        assert_eq!(code, Delegation::Restored(10), "{err}");
        assert_eq!(
            err,
            "[WARMING] Restoring with aspect-cli 2026.1.2-pre stored in version 100\n"
        );

        // A running pre-release hands off to a newer stored release.
        let setup = Setup::new(&recorder(scratch.path(), 10), "2026.1.2", TARGET).await;
        let (code, err) = setup.delegate_as("2026.1.1-pre").await;
        assert_eq!(code, Delegation::Restored(10), "{err}");
    }

    #[tokio::test]
    async fn runs_the_stored_cli_from_an_owner_only_directory() {
        let scratch = tempfile::tempdir().unwrap();
        let out = scratch.path().join("mode");
        let script = format!(
            "#!/bin/sh\nls -ld \"$(dirname \"$0\")\" > '{}'\nexit 10\n",
            out.display()
        );
        let setup = Setup::new(&script, "2026.1.2", TARGET).await;
        let (code, err) = setup.delegate().await;
        assert_eq!(code, Delegation::Restored(10), "{err}");
        let mode = fs::read_to_string(&out).unwrap();
        assert!(mode.starts_with("drwx------"), "{mode}");
    }

    #[tokio::test]
    async fn restores_itself_unless_the_stored_cli_restored_an_archive() {
        let scratch = tempfile::tempdir().unwrap();
        for code in [0, 10, 11] {
            let setup = Setup::new(&recorder(scratch.path(), code), "2026.1.2", TARGET).await;
            assert_eq!(setup.delegate().await.0, Delegation::Restored(code as u8));
        }
        // Nothing restored and nothing left behind: no archive, cleared, or an
        // environment it could not use; otherwise it may have left part of one.
        for (code, dirty) in [
            (20, false),
            (21, false),
            (23, false),
            (24, false),
            (2, false),
            (1, true),
            (3, true),
            (101, true),
        ] {
            let setup = Setup::new(&recorder(scratch.path(), code), "2026.1.2", TARGET).await;
            let (result, err) = setup.delegate().await;
            assert_eq!(result, Delegation::Failed { dirty }, "{code}: {err}");
            let what = if dirty {
                "failed and may have left part of an archive"
            } else {
                "restored nothing"
            };
            assert!(
                err.ends_with(&format!(
                    "[WARMING] aspect-cli 2026.1.2 stored in version 100 {what} (exit {code}); restoring with aspect-cli {THIS}\n"
                )),
                "{err}"
            );
        }
        // A release build aborts on a panic, so a crash ends in a signal.
        let setup = Setup::new("#!/bin/sh\nkill -ABRT $$\n", "2026.1.2", TARGET).await;
        let (result, err) = setup.delegate().await;
        assert_eq!(result, Delegation::Failed { dirty: true }, "{err}");
        assert!(
            err.contains("may have left part of an archive (exit -1)"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn refuses_an_older_or_unreleased_stored_cli() {
        for version in ["2026.0.9", "0.0.0-dev"] {
            let setup = Setup::new("#!/bin/sh\nexit 0\n", version, TARGET).await;
            let (code, err) = setup.delegate().await;
            assert_eq!(code, Delegation::Declined);
            assert!(
                err.contains(&format!("it is not newer than aspect-cli {THIS}")),
                "{err}"
            );
        }
    }

    #[test]
    fn compares_dotted_versions() {
        assert!(is_newer("2026.10.0", "2026.9.9"));
        assert!(is_newer("2026.1.1", "2026.1"));
        assert!(!is_newer("2026.1.1", "2026.1.1"));
        assert!(!is_newer("2026.1.9", "2026.2.0"));
        assert!(!is_newer("2026.2.x", "2026.1.0"));
        assert!(!is_newer("2026.2.0", "0.0.0-dev"));
        assert!(!is_newer("0.0.0-dev", "2026.1.0"));
        assert!(is_newer("2026.2.0-pre", "2026.1.9"));
        assert!(is_newer("2026.2.0", "2026.1.9-pre"));
        assert!(!is_newer("2026.2.0-pre", "2026.2.0"));
        assert!(!is_newer("2026.2.0", "2026.2.0-pre"));
        assert!(!is_newer("2026.2.0-pre-pre", "2026.1.0"));
        assert!(!is_newer("-pre", "2026.1.0"));
    }

    #[tokio::test]
    async fn restores_itself_for_its_own_version_or_another_target() {
        let script = "#!/bin/sh\nexit 0\n";
        let own = Setup::new(script, THIS, TARGET).await;
        assert_eq!(own.delegate().await, (Delegation::Declined, String::new()));
        // A release and a pre-release of one version are the same CLI.
        let pre = Setup::new(script, &format!("{THIS}-pre"), TARGET).await;
        assert_eq!(pre.delegate().await, (Delegation::Declined, String::new()));
        let release = Setup::new(script, "2026.1.2", TARGET).await;
        assert_eq!(
            release.delegate_as("2026.1.2-pre").await,
            (Delegation::Declined, String::new())
        );

        let other = Setup::new(script, "2026.1.2", "aarch64-unknown-linux-musl").await;
        let (code, err) = other.delegate().await;
        assert_eq!(code, Delegation::Declined);
        assert!(
            err.contains("it is built for aarch64-unknown-linux-musl"),
            "{err}"
        );

        let mut delegated = Setup::new(script, "2026.1.2", TARGET).await;
        delegated.request.delegated = true;
        assert_eq!(
            delegated.delegate().await,
            (Delegation::Declined, String::new())
        );
    }

    #[tokio::test]
    async fn restores_itself_unless_a_release_key_signed_the_stored_cli() {
        let script = "#!/bin/sh\nexit 0\n";
        let unsigned = Setup::new(script, "2026.1.2", TARGET).await;
        unsigned.describe(|cli, _| cli.signature = None).await;
        let (code, err) = unsigned.delegate().await;
        assert_eq!(code, Delegation::Declined);
        assert!(err.contains("it has no release signature"), "{err}");

        // A release's signature does not carry over to another version.
        let relabeled = Setup::new(script, "2026.1.2", TARGET).await;
        relabeled
            .describe(|cli, _| cli.version = "2026.9.9".into())
            .await;
        let (code, err) = relabeled.delegate().await;
        assert_eq!(code, Delegation::Declined);
        assert!(err.contains("is not a release key's"), "{err}");

        let mut other_key = Setup::new(script, "2026.1.2", TARGET).await;
        let pkcs8 = Ed25519KeyPair::generate_pkcs8(&SystemRandom::new()).unwrap();
        let other = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).unwrap();
        other_key.request.release_keys = vec![other.public_key().as_ref().try_into().unwrap()];
        let (code, err) = other_key.delegate().await;
        assert_eq!(code, Delegation::Declined);
        assert!(err.contains("is not a release key's"), "{err}");
        assert!(other_key.leftovers().is_empty());
    }

    #[tokio::test]
    async fn restores_itself_when_the_stored_binary_does_not_match() {
        let setup = Setup::new("#!/bin/sh\nexit 0\n", "2026.1.2", TARGET).await;
        let key = format!("archives/warming-100/{}", stored_cli::BINARY);
        setup
            .store
            .put(&key, Bytes::from_static(b"#!/bin/sh\nexit 10\n"))
            .await
            .unwrap();
        let (code, err) = setup.delegate().await;
        assert_eq!(code, Delegation::Declined);
        assert!(err.contains("expected sha256"), "{err}");
        assert!(setup.leftovers().is_empty());
    }

    #[tokio::test]
    async fn restores_itself_without_a_pointer_or_a_stored_cli() {
        let setup = Setup::new("#!/bin/sh\nexit 0\n", "2026.1.2", TARGET).await;
        setup
            .store
            .put(CACHE_POINTER, Bytes::from_static(b"200\n"))
            .await
            .unwrap();
        assert_eq!(
            setup.delegate().await,
            (Delegation::Declined, String::new())
        );
        fs::remove_file(setup.dir.path().join("bucket").join(CACHE_POINTER)).unwrap();
        assert_eq!(
            setup.delegate().await,
            (Delegation::Declined, String::new())
        );
    }

    #[test]
    fn run_returns_the_exit_code() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x");
        fs::write(&path, "#!/bin/sh\nexit 23\n").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(run(&path).unwrap(), 23);
    }
}
