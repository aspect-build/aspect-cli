//! `__warming_restore`: restores a Workflows runner's warming archive during
//! bootstrap.
//!
//! It takes no arguments: everything comes from the runner environment the
//! bootstrap publishes ([`aspect_warming::runner_env`]). The bootstrap runs
//! the CLI its deployment bundles, as root, and marks warming complete only
//! after it returns. The restore clears the launcher's and CLI's caches, so
//! `main` dispatches here before the CLI's own startup.
//!
//! When the current archive holds the CLI that wrote it and that is a newer
//! version, the restore runs that CLI instead, with the same environment (see
//! [`stored`]). The environment is therefore a contract with other CLI
//! versions: a CLI ignores variables it does not know, and one that misses a
//! variable it needs exits [`DELEGATED_CONFIG_ERROR`] when it was handed the
//! restore. Unless the stored CLI restored an archive, this CLI restores; if
//! the stored CLI ended without an outcome and nothing is restored over what
//! it left, this CLI clears the warming paths and removes the version file.
//!
//! The exit code is the [`aspect_warming::fallback`] outcome (0, 10, 11, 20,
//! 21, 23, 24), or 1 for a partial restore that could not be cleared, which
//! leaves the runner unsafe to start. An environment that cannot be used
//! (a missing variable, or a warming path the layout rejects), a runtime that
//! cannot start or a bucket that cannot be opened touches nothing and exits
//! 20, as both pointers are unreadable, or [`DELEGATED_CONFIG_ERROR`] when
//! handed the restore. After a restore (0, 10, 11) the restored version is
//! written to the version file, which only reports it: a failed write removes
//! the file and keeps the exit code. Otherwise the file is left alone.
//!
//! The standard warming paths end up owned by the runner user's uid and
//! group 0; additional paths keep root's ownership.
//!
//! stderr carries `[WARMING]` progress lines and `[WARMING TIMING]` lines of
//! `key=value` fields. Cloud log queries parse the timing keys: keep them
//! stable.

mod stored;

use stored::Delegation;

use std::ffi::{CString, OsString};
use std::fmt::Display;
use std::fs::Permissions;
use std::io::{self, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;

use aspect_warming::fallback::{WarmingResult, restore_with_fallback};
use aspect_warming::restore::{Owner, RestoreOptions, RestoreReport, clear_warming_paths};
use aspect_warming::runner_env::{self as vars, RunnerEnv};
use aspect_warming::store::{CloudStore, Store};
use aspect_warming::stored_cli;
use aspect_warming::timing::Phase;
use aspect_warming::{WarmingLayout, reflink_supported};

pub const COMMAND: &str = "__warming_restore";

/// A runner that must not start.
const FATAL: u8 = 1;
/// A handed-over restore that cannot read its environment; not an outcome,
/// so the CLI that handed it over restores.
const DELEGATED_CONFIG_ERROR: u8 = 2;
const POINTERS_UNREADABLE: u8 = 20;

/// Set for the stored CLI, so that it restores instead of looking for a
/// stored CLI itself.
const DELEGATED_ENV: &str = "ASPECT_WORKFLOWS_WARMING_RESTORE_DELEGATED";

/// Whether the command line `args` (program name first) invokes this entry
/// point.
pub fn is_invocation(args: &[OsString]) -> bool {
    args.get(1).is_some_and(|arg| arg == COMMAND)
}

/// Runs the restore; `args` are those that follow [`COMMAND`].
pub fn run(args: &[OsString]) -> ExitCode {
    let err = &mut io::stderr();
    let request = match Request::prepare(&RunnerEnv::process(), args, err) {
        Ok(request) => request,
        Err(code) => return ExitCode::from(code),
    };
    let runtime = match tokio::runtime::Runtime::new() {
        Ok(runtime) => runtime,
        Err(e) => {
            line(
                err,
                format_args!("[WARMING] Failed to start the runtime: {e}"),
            );
            return ExitCode::from(request.untouched());
        }
    };
    let code = runtime.block_on(async {
        match CloudStore::from_url(&request.bucket_url, request.region.as_deref()).await {
            Ok(store) => {
                let store = Arc::new(store);
                match stored::restore_with_stored_cli(store.as_ref(), &request, err).await {
                    Delegation::Restored(code) => code,
                    Delegation::Declined => execute(&store, &request, false, err).await,
                    Delegation::Failed { dirty } => execute(&store, &request, dirty, err).await,
                }
            }
            Err(e) => {
                line(
                    err,
                    format_args!("[WARMING] Failed to open {}: {e}", request.bucket_url),
                );
                request.untouched()
            }
        }
    });
    ExitCode::from(code)
}

/// A resolved restore.
struct Request {
    bucket_url: String,
    region: Option<String>,
    storage_path: PathBuf,
    layout: WarmingLayout,
    options: RestoreOptions,
    version_file: PathBuf,
    /// Whether another CLI handed this one the restore.
    delegated: bool,
    /// The keys whose signature a stored CLI must carry to run.
    release_keys: Vec<[u8; 32]>,
}

impl Request {
    /// The exit code for a restore that ends before touching anything.
    fn untouched(&self) -> u8 {
        if self.delegated {
            DELEGATED_CONFIG_ERROR
        } else {
            POINTERS_UNREADABLE
        }
    }

    /// Reads the restore from `env`, reporting a failure on `err` and
    /// returning the exit code for it.
    fn prepare<F: Fn(&str) -> Option<String>>(
        env: &RunnerEnv<F>,
        args: &[OsString],
        err: &mut dyn Write,
    ) -> Result<Self, u8> {
        let delegated = env.value(DELEGATED_ENV).is_some();
        Self::read(env, args, delegated).map_err(|e| {
            if delegated {
                line(err, format_args!("[WARMING] Cannot restore: {e}"));
                DELEGATED_CONFIG_ERROR
            } else {
                line(
                    err,
                    format_args!("[WARMING] Skipping the restore: {e}; the runner starts cold"),
                );
                POINTERS_UNREADABLE
            }
        })
    }

    fn read<F: Fn(&str) -> Option<String>>(
        env: &RunnerEnv<F>,
        args: &[OsString],
        delegated: bool,
    ) -> Result<Self, String> {
        if let Some(arg) = args.first() {
            return Err(format!(
                "{COMMAND} takes no arguments, not {arg:?}; it reads the runner environment"
            ));
        }
        let bucket_url = env.required(vars::BUCKET_URL)?;
        let bucket = bucket_url
            .strip_prefix("s3://")
            .or_else(|| bucket_url.strip_prefix("gs://"));
        if bucket.is_none_or(str::is_empty) {
            return Err(format!(
                "{} {bucket_url:?} is not s3://NAME or gs://NAME",
                vars::BUCKET_URL
            ));
        }
        let storage_path = env.required(vars::STORAGE_PATH)?;
        let layout = WarmingLayout::new(
            &storage_path,
            &env.required(vars::STANDARD_PATHS)?,
            &env.value(vars::ADDITIONAL_PATHS).unwrap_or_default(),
        )
        .map_err(|e| e.to_string())?;
        layout.check_host().map_err(|e| e.to_string())?;
        let uid = uid_of(&env.required(vars::USERNAME)?)?;
        let options = RestoreOptions {
            runner_image_id: env.value(vars::IMAGE_ID),
            owner: Some(Owner::of_standard_paths(&layout, uid, 0)),
            ..RestoreOptions::default()
        };
        Ok(Self {
            version_file: PathBuf::from(env.required(vars::VERSION_FILE)?),
            region: env.value(vars::REGION),
            storage_path: PathBuf::from(storage_path),
            layout,
            options,
            delegated,
            release_keys: stored_cli::release_keys(),
            bucket_url,
        })
    }
}

/// Restores from `store` as `request` says, logs to `err` and returns the
/// exit code. `dirty` warming paths may hold part of an archive, so they are
/// cleared even when there is nothing to restore.
async fn execute<S: Store>(
    store: &Arc<S>,
    request: &Request,
    dirty: bool,
    err: &mut dyn Write,
) -> u8 {
    line(
        err,
        format_args!(
            "[WARMING TIMING] host=1 concurrency={} reflink={}{}",
            request.options.concurrency,
            u8::from(reflink_supported(&request.storage_path)),
            // A boot whose stored CLI restores nothing logs a second host line.
            if request.delegated {
                " delegated=1"
            } else {
                ""
            }
        ),
    );
    line(
        err,
        format_args!(
            "[WARMING] Restoring the warming archive from {} onto {}",
            request.bucket_url,
            request.storage_path.display()
        ),
    );
    let mut result = restore_with_fallback(store, &request.layout, &request.options).await;
    // A restore or a clear has replaced what was there, unless neither ran.
    if dirty && result.version.is_none() {
        // The stored CLI may have written it before it died.
        let _ = std::fs::remove_file(&request.version_file);
        if !result.outcome.clear
            && let Err(e) = clear_warming_paths(&request.layout)
        {
            result.clear_error = Some(e.to_string());
        }
    }
    for message in messages(&result) {
        line(err, format_args!("{message}"));
    }
    let Some(version) = &result.version else {
        return exit_code(&result);
    };
    if let Err(e) = write_version_file(&request.version_file, version) {
        // A stale file would report the wrong version.
        let _ = std::fs::remove_file(&request.version_file);
        line(
            err,
            format_args!(
                "[WARMING] Failed to write {}: {e}",
                request.version_file.display()
            ),
        );
    }
    exit_code(&result)
}

fn exit_code(result: &WarmingResult) -> u8 {
    if result.clear_error.is_some() {
        FATAL
    } else {
        result.outcome.exit_code
    }
}

/// The stderr lines describing `result`, in the order things happened.
fn messages(result: &WarmingResult) -> Vec<String> {
    let mut lines: Vec<String> = result
        .failures
        .iter()
        .map(|failure| match &failure.version {
            Some(version) => format!(
                "[WARMING] Failed to restore version {version} from {}: {}",
                failure.pointer.key(),
                one_line(&failure.error)
            ),
            None => format!(
                "[WARMING] Failed to read {}: {}",
                failure.pointer.key(),
                one_line(&failure.error)
            ),
        })
        .collect();
    if let Some(report) = &result.report {
        lines.extend(timing_lines(report));
    }
    match (
        &result.version,
        result.outcome.restored,
        &result.clear_error,
    ) {
        (Some(version), Some(pointer), _) => lines.push(format!(
            "[WARMING] Restored version {version} from {}",
            pointer.key()
        )),
        (_, _, Some(e)) => lines.push(format!(
            "[WARMING] Failed to clear the partial restore, so the runner must not start: {e}"
        )),
        _ => lines.push("[WARMING] Restored no archive; the runner starts cold".into()),
    }
    lines
}

/// `error` on one line: storage errors can embed a multi-line response body.
fn one_line(error: &dyn Display) -> String {
    error.to_string().replace(['\r', '\n'], " ")
}

/// One line per phase the restore ran, then the totals line. `bytes=` is
/// left out of phases that transfer nothing.
fn timing_lines(report: &RestoreReport) -> Vec<String> {
    let v2 = report.format == 2;
    let phases: [(&str, &Phase, bool, bool); 7] = [
        // (name, phase, ran, has bytes)
        ("prepare", &report.prepare, true, false),
        ("clear", &report.clear, true, false),
        ("directories", &report.directories, true, !v2),
        ("slices", &report.slices, true, true),
        ("duplicates", &report.duplicates, v2, true),
        ("finalize", &report.finalize, true, false),
        ("total", &report.total, true, true),
    ];
    let prefix = format!(
        "[WARMING TIMING] version={} format={}",
        report.version, report.format
    );
    let mut lines: Vec<String> = phases
        .into_iter()
        .filter(|(_, _, ran, _)| *ran)
        .map(|(name, phase, _, has_bytes)| {
            let bytes = if has_bytes {
                format!(" bytes={}", phase.bytes)
            } else {
                String::new()
            };
            format!("{prefix} phase={name} seconds={:.1}{bytes}", phase.seconds)
        })
        .collect();
    let counts = &report.counts;
    lines.push(format!(
        "{prefix} restored=1 seconds={:.1} slices={} downloaded_bytes={} download_mbps={} \
         files={} duplicates={} symlinks={} hard_links={} directories={} reflinked={} \
         copied={} skipped={}",
        report.total.seconds,
        counts.slices,
        report.slices.bytes,
        mbps(report.slices.bytes, report.slices.seconds),
        counts.files,
        counts.duplicates,
        counts.symlinks,
        counts.hard_links,
        counts.directories,
        counts.reflinked,
        counts.copied,
        counts.skipped,
    ));
    lines
}

/// Whole megabits per second, 0 for no elapsed time.
fn mbps(bytes: u64, seconds: f64) -> u64 {
    if seconds > 0.0 {
        (bytes as f64 * 8.0 / seconds / 1e6) as u64
    } else {
        0
    }
}

/// Replaces `path` with `version` and a newline, mode 0644, by renaming a
/// file written beside it, so a reader never sees a partial version.
fn write_version_file(path: &Path, version: &str) -> io::Result<()> {
    let dir = match path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir,
        _ => Path::new("."),
    };
    let mut file = tempfile::Builder::new()
        .prefix(".warming-version.")
        .tempfile_in(dir)?;
    file.write_all(format!("{version}\n").as_bytes())?;
    file.as_file()
        .set_permissions(Permissions::from_mode(0o644))?;
    file.persist(path).map_err(|e| e.error)?;
    Ok(())
}

/// The uid of `user` in the passwd database.
fn uid_of(user: &str) -> Result<u32, String> {
    let name = CString::new(user).map_err(|_| format!("user {user:?} contains a NUL byte"))?;
    let mut buf = vec![0u8; 1024];
    loop {
        // SAFETY: `pwd` and `buf` outlive the call, which writes the entry's
        // strings into `buf` and points `found` at `pwd` or null.
        let (rc, found, uid) = unsafe {
            let mut pwd: libc::passwd = std::mem::zeroed();
            let mut found: *mut libc::passwd = std::ptr::null_mut();
            let rc = libc::getpwnam_r(
                name.as_ptr(),
                &mut pwd,
                buf.as_mut_ptr().cast(),
                buf.len(),
                &mut found,
            );
            (rc, !found.is_null(), pwd.pw_uid)
        };
        match rc {
            0 if found => return Ok(uid),
            0 => return Err(format!("user {user:?} does not exist")),
            libc::ERANGE if buf.len() < 1 << 20 => buf.resize(buf.len() * 2, 0),
            rc => {
                return Err(format!(
                    "looking up user {user:?}: {}",
                    io::Error::from_raw_os_error(rc)
                ));
            }
        }
    }
}

/// Writes one line; a closed stderr must not fail the restore.
fn line(err: &mut dyn Write, args: std::fmt::Arguments<'_>) {
    let _ = writeln!(err, "{args}");
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::MetadataExt;

    use std::collections::HashMap;

    use aspect_warming::fallback::{Failure, Outcome, Pointer};
    use aspect_warming::manifest::{FORMAT, Manifest, Totals};
    use aspect_warming::restore::RestoreCounts;
    use aspect_warming::store::LocalStore;
    use regex::Regex;

    use super::*;

    fn os(args: &[&str]) -> Vec<OsString> {
        args.iter().map(OsString::from).collect()
    }

    pub(super) type Env = RunnerEnv<Box<dyn Fn(&str) -> Option<String>>>;

    /// A usable runner environment under `dir`; each `(name, value)` of
    /// `changes` replaces or adds a variable, and an empty value unsets it.
    pub(super) fn env_in(dir: &Path, changes: &[(&str, &str)]) -> Env {
        let storage = dir.join("storage");
        let mut vars: HashMap<String, String> = [
            (vars::BUCKET_URL, "s3://bucket".to_string()),
            (vars::STORAGE_PATH, storage.display().to_string()),
            (
                vars::STANDARD_PATHS,
                format!(
                    "{},{}",
                    storage.join("bazel").display(),
                    storage.join("output").display()
                ),
            ),
            (
                vars::ADDITIONAL_PATHS,
                dir.join("extra").display().to_string(),
            ),
            (vars::USERNAME, "root".to_string()),
            (
                vars::VERSION_FILE,
                dir.join("version").display().to_string(),
            ),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect();
        for (name, value) in changes {
            vars.insert(name.to_string(), value.to_string());
        }
        RunnerEnv::new(Box::new(move |name: &str| vars.get(name).cloned()))
    }

    pub(super) fn prepare(env: &Env) -> (Result<Request, u8>, String) {
        prepare_with(env, &[])
    }

    fn prepare_with(env: &Env, args: &[OsString]) -> (Result<Request, u8>, String) {
        let mut err = Vec::new();
        let request = Request::prepare(env, args, &mut err);
        (request, String::from_utf8(err).unwrap())
    }

    #[test]
    fn recognises_only_the_exact_first_argument() {
        assert!(is_invocation(&os(&["aspect", COMMAND])));
        assert!(is_invocation(&os(&["/usr/bin/aspect", COMMAND, "x"])));
        assert!(!is_invocation(&os(&["aspect"])));
        assert!(!is_invocation(&os(&["aspect", "build", COMMAND])));
        assert!(!is_invocation(&os(&["aspect", "__warming_restore2"])));
        assert!(!is_invocation(&os(&["aspect", "--__warming_restore"])));
    }

    #[test]
    fn reads_the_runner_environment() {
        let dir = tempfile::tempdir().unwrap();
        let env = env_in(
            dir.path(),
            &[
                (vars::BUCKET_URL, "gs://bucket"),
                (vars::REGION, "us-east-2"),
                (vars::IMAGE_ID, "ami-1"),
            ],
        );
        let (request, err) = prepare(&env);
        let request = request.unwrap_or_else(|_| panic!("{err}"));
        assert_eq!(request.bucket_url, "gs://bucket");
        assert_eq!(request.region.as_deref(), Some("us-east-2"));
        assert_eq!(request.options.runner_image_id.as_deref(), Some("ami-1"));
        assert_eq!(request.storage_path, dir.path().join("storage"));
        assert_eq!(request.version_file, dir.path().join("version"));
        assert!(!request.delegated);
        assert!(err.is_empty(), "{err}");
    }

    #[test]
    fn blank_optional_variables_are_unset() {
        let dir = tempfile::tempdir().unwrap();
        let env = env_in(
            dir.path(),
            &[
                (vars::ADDITIONAL_PATHS, ""),
                (vars::REGION, " "),
                (vars::IMAGE_ID, ""),
            ],
        );
        let request = prepare(&env).0.unwrap();
        assert!(request.layout.additional_paths().is_empty());
        assert_eq!(request.region, None);
        assert_eq!(request.options.runner_image_id, None);
    }

    /// Each environment the restore cannot use, and what its line names.
    fn unusable(dir: &Path) -> Vec<(Vec<(&'static str, String)>, String)> {
        let containing_storage = format!("/opt/cache,{}", dir.display());
        let mut cases: Vec<(Vec<(&'static str, String)>, String)> = [
            vars::BUCKET_URL,
            vars::STORAGE_PATH,
            vars::STANDARD_PATHS,
            vars::USERNAME,
            vars::VERSION_FILE,
        ]
        .into_iter()
        .map(|name| (vec![(name, String::new())], format!("{name} is not set")))
        .collect();
        for (name, value, expected) in [
            (
                vars::BUCKET_URL,
                "https://b",
                "is not s3://NAME or gs://NAME",
            ),
            (vars::BUCKET_URL, "s3://", "is not s3://NAME or gs://NAME"),
            (vars::STORAGE_PATH, "/", "names the root"),
            (vars::ADDITIONAL_PATHS, "/opt/cache,/", "names the root"),
            (
                vars::ADDITIONAL_PATHS,
                "/home/runner/../cache",
                "must not contain '..'",
            ),
            (
                vars::ADDITIONAL_PATHS,
                &containing_storage,
                "contains the storage path",
            ),
            (vars::STANDARD_PATHS, " , ", "no standard warming paths"),
            (
                vars::USERNAME,
                "no-such-user-aspect-warming",
                "does not exist",
            ),
        ] {
            cases.push((vec![(name, value.to_string())], expected.to_string()));
        }
        cases
    }

    #[test]
    fn an_unusable_environment_starts_the_runner_cold() {
        let dir = tempfile::tempdir().unwrap();
        for (changes, expected) in unusable(dir.path()) {
            let changes: Vec<(&str, &str)> =
                changes.iter().map(|(k, v)| (*k, v.as_str())).collect();
            let (request, err) = prepare(&env_in(dir.path(), &changes));
            assert_eq!(
                request.err(),
                Some(POINTERS_UNREADABLE),
                "{changes:?}: {err}"
            );
            assert_eq!(err.lines().count(), 1, "{err}");
            assert!(err.starts_with("[WARMING] Skipping the restore: "), "{err}");
            assert!(err.contains(&expected), "{changes:?}: {err}");
            assert!(
                err.trim_end().ends_with("; the runner starts cold"),
                "{err}"
            );
        }
        assert!(!dir.path().join("version").exists());
    }

    #[test]
    fn an_unusable_environment_hands_a_delegated_restore_back() {
        let dir = tempfile::tempdir().unwrap();
        for (mut changes, expected) in unusable(dir.path()) {
            changes.push((DELEGATED_ENV, "1".into()));
            let changes: Vec<(&str, &str)> =
                changes.iter().map(|(k, v)| (*k, v.as_str())).collect();
            let (request, err) = prepare(&env_in(dir.path(), &changes));
            assert_eq!(
                request.err(),
                Some(DELEGATED_CONFIG_ERROR),
                "{changes:?}: {err}"
            );
            assert!(err.starts_with("[WARMING] Cannot restore: "), "{err}");
            assert!(err.contains(&expected), "{changes:?}: {err}");
        }
        let delegated = env_in(dir.path(), &[(DELEGATED_ENV, "1")]);
        assert!(prepare(&delegated).0.unwrap().delegated);
    }

    #[test]
    fn arguments_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let (request, err) = prepare_with(&env_in(dir.path(), &[]), &os(&["--owner=x"]));
        assert_eq!(request.err(), Some(POINTERS_UNREADABLE));
        assert!(
            err.contains("takes no arguments, not \"--owner=x\""),
            "{err}"
        );
    }

    #[test]
    fn one_line_joins_a_multi_line_error() {
        assert_eq!(
            one_line(&"403\n<?xml?>\r\n<Error/>"),
            "403 <?xml?>  <Error/>"
        );
    }

    #[test]
    fn owns_the_standard_paths_by_the_owner_uid_and_group_0() {
        // The user running the tests, so only a passwd lookup gets its uid.
        let (name, uid) = unsafe {
            let uid = libc::getuid();
            let entry = libc::getpwuid(uid);
            assert!(!entry.is_null());
            let name = std::ffi::CStr::from_ptr((*entry).pw_name);
            (name.to_str().unwrap().to_string(), uid)
        };
        let dir = tempfile::tempdir().unwrap();
        let request = prepare(&env_in(dir.path(), &[(vars::USERNAME, &name)]))
            .0
            .unwrap();
        let owner = request.options.owner.as_ref().unwrap();
        assert_eq!((owner.uid, owner.gid), (uid, 0));
        assert_eq!(owner.roots, request.layout.standard_paths());
        assert_eq!(request.layout.standard_paths().len(), 2);
        assert_eq!(request.layout.additional_paths().len(), 1);
    }

    #[test]
    fn looks_up_users_in_the_passwd_database() {
        assert_eq!(uid_of("root"), Ok(0));
        let e = uid_of("no-such-user-aspect-warming").unwrap_err();
        assert!(e.contains("does not exist"), "{e}");
        assert!(uid_of("ro\0ot").is_err());
    }

    fn result(exit_code: u8, clear_error: Option<&str>) -> WarmingResult {
        let restored = match exit_code {
            0 => Some(Pointer::Current),
            10 | 11 => Some(Pointer::Previous),
            _ => None,
        };
        WarmingResult {
            outcome: Outcome {
                exit_code,
                restored,
                clear: matches!(exit_code, 21 | 23 | 24),
            },
            version: restored.map(|_| "100".into()),
            report: restored.map(|_| RestoreReport::default()),
            failures: Vec::new(),
            clear_error: clear_error.map(String::from),
        }
    }

    #[test]
    fn exit_codes_follow_the_outcome() {
        for code in [0, 10, 11, 20, 21, 23, 24] {
            assert_eq!(exit_code(&result(code, None)), code);
        }
        for code in [21, 23, 24] {
            assert_eq!(exit_code(&result(code, Some("busy"))), FATAL);
        }
    }

    #[test]
    fn formats_timing_lines() {
        let phase = |seconds, bytes| Phase {
            seconds,
            cpu_seconds: 99.0,
            bytes,
        };
        let mut report = RestoreReport {
            format: 2,
            version: "1796328420".into(),
            concurrency: 8,
            prepare: phase(0.04, 0),
            clear: phase(1.26, 0),
            directories: phase(0.2, 0),
            slices: phase(2.0, 125_000_000),
            duplicates: phase(0.5, 4096),
            finalize: phase(0.1, 0),
            total: phase(12.34, 300_000_000),
            counts: RestoreCounts {
                slices: 32,
                files: 7,
                symlinks: 2,
                hard_links: 1,
                directories: 3,
                duplicates: 4,
                reflinked: 3,
                copied: 1,
                skipped: 0,
            },
        };
        let v = "[WARMING TIMING] version=1796328420";
        assert_eq!(
            timing_lines(&report),
            [
                format!("{v} format=2 phase=prepare seconds=0.0"),
                format!("{v} format=2 phase=clear seconds=1.3"),
                format!("{v} format=2 phase=directories seconds=0.2"),
                format!("{v} format=2 phase=slices seconds=2.0 bytes=125000000"),
                format!("{v} format=2 phase=duplicates seconds=0.5 bytes=4096"),
                format!("{v} format=2 phase=finalize seconds=0.1"),
                format!("{v} format=2 phase=total seconds=12.3 bytes=300000000"),
                format!(
                    "{v} format=2 restored=1 seconds=12.3 slices=32 downloaded_bytes=125000000 \
                     download_mbps=500 files=7 duplicates=4 symlinks=2 hard_links=1 \
                     directories=3 reflinked=3 copied=1 skipped=0"
                ),
            ]
        );

        report.format = 1;
        report.directories.bytes = 512;
        report.slices.seconds = 0.0;
        let lines = timing_lines(&report);
        assert!(!lines.iter().any(|l| l.contains("phase=duplicates")));
        assert!(lines.contains(&format!(
            "{v} format=1 phase=directories seconds=0.2 bytes=512"
        )));
        assert!(lines.last().unwrap().contains(" download_mbps=0 "));
    }

    #[test]
    fn describes_failures_and_the_outcome() {
        let mut failed = result(24, None);
        failed.failures = vec![
            Failure {
                pointer: Pointer::Current,
                version: Some("200".into()),
                error: "archive rejected: no tar slices present".into(),
            },
            Failure {
                pointer: Pointer::Previous,
                version: None,
                error: "cache-pointer.prev does not exist".into(),
            },
        ];
        assert_eq!(
            messages(&failed),
            [
                "[WARMING] Failed to restore version 200 from cache-pointer: \
                 archive rejected: no tar slices present",
                "[WARMING] Failed to read cache-pointer.prev: cache-pointer.prev does not exist",
                "[WARMING] Restored no archive; the runner starts cold",
            ]
        );
        let lines = messages(&result(23, Some("clear /x: busy")));
        assert_eq!(
            lines.last().unwrap(),
            "[WARMING] Failed to clear the partial restore, so the runner must not start: \
             clear /x: busy"
        );
        let lines = messages(&result(10, None));
        assert_eq!(
            lines.last().unwrap(),
            "[WARMING] Restored version 100 from cache-pointer.prev"
        );
    }

    #[test]
    fn replaces_the_version_file_by_rename() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("version");
        let earlier = dir.path().join("earlier");
        fs::write(&path, "old\n").unwrap();
        fs::hard_link(&path, &earlier).unwrap();

        write_version_file(&path, "1796328420").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "1796328420\n");
        // An in-place rewrite would have changed the other link too.
        assert_eq!(fs::read_to_string(&earlier).unwrap(), "old\n");
        assert_eq!(fs::metadata(&path).unwrap().mode() & 0o7777, 0o644);
        let mut names: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        names.sort();
        assert_eq!(names, ["earlier", "version"]);

        assert!(write_version_file(&dir.path().join("missing/version"), "1").is_err());
    }

    /// A bucket in a temp dir and warming paths under it, restored from with
    /// the environment a bootstrap publishes.
    struct Runner {
        dir: tempfile::TempDir,
        request: Request,
    }

    impl Runner {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let (request, _) = prepare(&env_in(dir.path(), &[]));
            let mut request = request.unwrap();
            // The tests run unprivileged; ownership is covered above and in
            // aspect-warming.
            request.options.owner = None;
            Self { dir, request }
        }

        fn bucket(&self) -> PathBuf {
            self.dir.path().join("bucket")
        }

        fn version_file(&self) -> &Path {
            &self.request.version_file
        }

        fn pointer(&self, key: &str, version: &str) {
            fs::create_dir_all(self.bucket()).unwrap();
            fs::write(self.bucket().join(key), format!("{version}\n")).unwrap();
        }

        /// A complete format 2 archive with no slices.
        fn archive(&self, version: &str) {
            let manifest = Manifest {
                format: FORMAT,
                image_id: None,
                paths: Vec::new(),
                directories: Vec::new(),
                duplicates: Vec::new(),
                slices: Vec::new(),
                totals: Totals::default(),
            };
            let prefix = self.bucket().join(format!("archives/warming-{version}"));
            fs::create_dir_all(&prefix).unwrap();
            fs::write(prefix.join("manifest.json.zst"), manifest.encode().unwrap()).unwrap();
        }

        async fn restore(&self) -> (u8, Vec<String>) {
            self.restore_after(false).await
        }

        /// Restores after a stored CLI, `dirty` when it ended without an
        /// outcome.
        async fn restore_after(&self, dirty: bool) -> (u8, Vec<String>) {
            let store = Arc::new(LocalStore::new(self.bucket()));
            let mut err = Vec::new();
            let code = execute(&store, &self.request, dirty, &mut err).await;
            let err = String::from_utf8(err).unwrap();
            (code, err.lines().map(String::from).collect())
        }
    }

    /// Sets up the bucket for an exit code: version 100 restores, 200 and
    /// 300 have no archive.
    fn scenario(runner: &Runner, code: u8) {
        let (current, previous) = match code {
            0 => (Some("100"), None),
            10 => (Some("200"), Some("100")),
            11 => (None, Some("100")),
            20 => (None, None),
            21 => (Some("200"), None),
            23 => (None, Some("200")),
            24 => (Some("200"), Some("300")),
            _ => unreachable!(),
        };
        runner.archive("100");
        if let Some(version) = current {
            runner.pointer("cache-pointer", version);
        }
        if let Some(version) = previous {
            runner.pointer("cache-pointer.prev", version);
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn exits_with_the_fallback_code_and_writes_the_version_only_on_success() {
        for code in [0, 10, 11, 20, 21, 23, 24] {
            let runner = Runner::new();
            scenario(&runner, code);
            let (actual, lines) = runner.restore().await;
            assert_eq!(actual, code, "{lines:#?}");
            if matches!(code, 0 | 10 | 11) {
                assert_eq!(fs::read_to_string(runner.version_file()).unwrap(), "100\n");
            } else {
                assert!(!runner.version_file().exists(), "{code}");
            }
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn leaves_an_existing_version_file_alone_on_failure() {
        let runner = Runner::new();
        scenario(&runner, 24);
        fs::write(runner.version_file(), "42\n").unwrap();
        let before = fs::metadata(runner.version_file()).unwrap();
        let (code, _) = runner.restore().await;
        assert_eq!(code, 24);
        let after = fs::metadata(runner.version_file()).unwrap();
        assert_eq!(fs::read_to_string(runner.version_file()).unwrap(), "42\n");
        assert_eq!(
            (before.ino(), before.mtime(), before.mtime_nsec()),
            (after.ino(), after.mtime(), after.mtime_nsec())
        );
    }

    /// A stored CLI that crashed mid-restore leaves part of an archive; with
    /// no archive left to restore over it, it is cleared, not kept.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn clears_what_a_failed_stored_cli_left_when_nothing_restores() {
        for dirty in [true, false] {
            let runner = Runner::new();
            scenario(&runner, 20);
            let partial = runner.dir.path().join("storage/bazel/partial");
            fs::create_dir_all(partial.parent().unwrap()).unwrap();
            fs::write(&partial, "half").unwrap();
            fs::write(runner.version_file(), "999\n").unwrap();
            let (code, lines) = runner.restore_after(dirty).await;
            assert_eq!(code, 20, "{lines:#?}");
            assert_eq!(partial.exists(), !dirty, "dirty={dirty}");
            assert_eq!(runner.version_file().exists(), !dirty, "dirty={dirty}");
            assert!(runner.dir.path().join("storage/bazel").is_dir());
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn restores_over_what_a_failed_stored_cli_left() {
        let runner = Runner::new();
        scenario(&runner, 0);
        let partial = runner.dir.path().join("storage/bazel/partial");
        fs::create_dir_all(partial.parent().unwrap()).unwrap();
        fs::write(&partial, "half").unwrap();
        let (code, lines) = runner.restore_after(true).await;
        assert_eq!(code, 0, "{lines:#?}");
        assert!(!partial.exists());
        assert_eq!(fs::read_to_string(runner.version_file()).unwrap(), "100\n");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn exits_1_when_what_a_failed_stored_cli_left_cannot_be_cleared() {
        let runner = Runner::new();
        scenario(&runner, 20);
        let storage = runner.dir.path().join("storage");
        fs::create_dir_all(&storage).unwrap();
        fs::write(storage.join("bazel"), "").unwrap();
        let (code, lines) = runner.restore_after(true).await;
        assert_eq!(code, FATAL, "{lines:#?}");
        assert!(
            lines
                .last()
                .unwrap()
                .starts_with("[WARMING] Failed to clear the partial restore"),
            "{lines:#?}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn exits_1_when_a_partial_restore_cannot_be_cleared() {
        let runner = Runner::new();
        scenario(&runner, 21);
        // A file where a standard path's directory belongs cannot be emptied.
        let storage = runner.dir.path().join("storage");
        fs::create_dir_all(storage.join("caches")).unwrap();
        fs::write(storage.join("bazel"), "").unwrap();
        let (code, lines) = runner.restore().await;
        assert_eq!(code, FATAL, "{lines:#?}");
        assert!(
            lines
                .last()
                .unwrap()
                .starts_with("[WARMING] Failed to clear the partial restore"),
            "{lines:#?}"
        );
        assert!(!runner.version_file().exists());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn keeps_the_exit_code_when_the_version_file_cannot_be_written() {
        let mut runner = Runner::new();
        scenario(&runner, 0);
        runner.request.version_file = runner.dir.path().join("missing/version");
        let (code, lines) = runner.restore().await;
        assert_eq!(code, 0, "{lines:#?}");
        assert!(
            lines
                .last()
                .unwrap()
                .starts_with("[WARMING] Failed to write ")
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn marks_the_host_line_of_a_delegated_restore() {
        let mut runner = Runner::new();
        scenario(&runner, 10);
        runner.request.delegated = true;
        let (code, lines) = runner.restore().await;
        assert_eq!(code, 10, "{lines:#?}");
        let host = Regex::new(
            r"^\[WARMING TIMING\] host=1 concurrency=[1-9][0-9]* reflink=[01] delegated=1$",
        )
        .unwrap();
        assert!(host.is_match(&lines[0]), "{lines:#?}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn writes_stderr_lines_in_the_contract_format() {
        let runner = Runner::new();
        scenario(&runner, 10);
        let (code, lines) = runner.restore().await;
        assert_eq!(code, 10);

        let host = Regex::new(r"^\[WARMING TIMING\] host=1 concurrency=[1-9][0-9]* reflink=[01]$")
            .unwrap();
        let phase = Regex::new(
            r"^\[WARMING TIMING\] version=100 format=2 phase=([a-z]+) seconds=[0-9]+\.[0-9]( bytes=[0-9]+)?$",
        )
        .unwrap();
        let restored = Regex::new(
            r"^\[WARMING TIMING\] version=100 format=2 restored=1 seconds=[0-9]+\.[0-9] slices=0 downloaded_bytes=0 download_mbps=[0-9]+ files=0 duplicates=0 symlinks=0 hard_links=0 directories=0 reflinked=0 copied=0 skipped=0$",
        )
        .unwrap();
        let progress = Regex::new(r"^\[WARMING\] \S").unwrap();

        assert!(host.is_match(&lines[0]), "{lines:#?}");
        let phases: Vec<(&str, bool)> = lines
            .iter()
            .filter_map(|l| phase.captures(l))
            .map(|c| (c.get(1).unwrap().as_str(), c.get(2).is_some()))
            .collect();
        assert_eq!(
            phases,
            [
                ("prepare", false),
                ("clear", false),
                ("directories", false),
                ("slices", true),
                ("duplicates", true),
                ("finalize", false),
                ("total", true),
            ]
        );
        assert_eq!(lines.iter().filter(|l| restored.is_match(l)).count(), 1);
        assert!(lines.iter().any(|l| {
            l.starts_with("[WARMING] Failed to restore version 200 from cache-pointer: ")
        }));
        assert_eq!(
            lines.last().unwrap(),
            "[WARMING] Restored version 100 from cache-pointer.prev"
        );
        for line in &lines {
            assert!(
                host.is_match(line)
                    || phase.is_match(line)
                    || restored.is_match(line)
                    || progress.is_match(line),
                "{line}"
            );
        }
    }
}
