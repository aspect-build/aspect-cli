//! `aspect __warming_restore`: restores a Workflows runner's warming archive
//! during bootstrap.
//!
//! ```text
//! aspect __warming_restore --bucket-url=<s3://NAME | gs://NAME> \
//!   --storage-path=<path> --additional-paths=<comma-separated, may be empty> \
//!   --owner=<user> --version-file=<path> [--region=<aws region>] [--image-id=<id>]
//! ```
//!
//! The bootstrap runs it as root and marks warming complete only after it
//! returns, and the restore clears the launcher's and CLI's caches, so `main`
//! dispatches here before waiting for warming, telemetry or any cache access.
//!
//! The exit code is the [`aspect_warming::fallback`] outcome (0, 10, 11, 20,
//! 21, 23, 24), or 1 for a usage error or a partial restore that could not be
//! cleared, which leaves the runner unsafe to start. A bucket that cannot be
//! opened, or `--additional-paths` naming an unusable path (customer
//! configuration), touches nothing and exits 20, as both pointers are
//! unreadable. After a restore (0, 10, 11) the restored version is written to
//! `--version-file`, which only reports it: a failed write removes the file
//! and keeps the exit code. Otherwise the file is left alone.
//!
//! The standard warming paths end up owned by `--owner`'s uid and group 0;
//! additional paths keep root's ownership.
//!
//! stderr carries `[WARMING]` progress lines and `[WARMING TIMING]` lines of
//! `key=value` fields. Cloud log queries parse the timing keys: keep them
//! stable.

use std::ffi::{CString, OsString};
use std::fmt::Display;
use std::fs::Permissions;
use std::io::{self, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;

use aspect_warming::fallback::{WarmingResult, restore_with_fallback};
use aspect_warming::restore::{Owner, RestoreOptions, RestoreReport};
use aspect_warming::store::{CloudStore, Store};
use aspect_warming::timing::Phase;
use aspect_warming::{WarmingLayout, reflink_supported};

pub const COMMAND: &str = "__warming_restore";

const USAGE: &str = "usage: aspect __warming_restore --bucket-url=<s3://NAME|gs://NAME> \
    --storage-path=<path> --additional-paths=<paths> --owner=<user> --version-file=<path> \
    [--region=<region>] [--image-id=<id>]";

/// A usage error, or a runner that must not start.
const FATAL: u8 = 1;
const POINTERS_UNREADABLE: u8 = 20;

/// Whether the command line `args` (program name first) invokes this entry
/// point.
pub fn is_invocation(args: &[OsString]) -> bool {
    args.get(1).is_some_and(|arg| arg == COMMAND)
}

/// Runs the restore with the arguments that follow [`COMMAND`].
pub fn run(args: &[OsString]) -> ExitCode {
    let err = &mut io::stderr();
    let request = match Request::prepare(args, err) {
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
            return ExitCode::from(FATAL);
        }
    };
    let code = runtime.block_on(async {
        match CloudStore::from_url(&request.bucket_url, request.region.as_deref()).await {
            Ok(store) => execute(&Arc::new(store), &request, err).await,
            Err(e) => {
                line(
                    err,
                    format_args!("[WARMING] Failed to open {}: {e}", request.bucket_url),
                );
                POINTERS_UNREADABLE
            }
        }
    });
    ExitCode::from(code)
}

#[derive(Debug, Default, PartialEq)]
struct Args {
    bucket_url: String,
    storage_path: String,
    additional_paths: String,
    owner: String,
    version_file: String,
    region: Option<String>,
    image_id: Option<String>,
}

impl Args {
    /// Parses `--name=value` options. `--additional-paths` is required but may
    /// be empty; an empty `--region` or `--image-id` counts as absent.
    fn parse(args: &[OsString]) -> Result<Self, String> {
        const NAMES: [&str; 7] = [
            "bucket-url",
            "storage-path",
            "additional-paths",
            "owner",
            "version-file",
            "region",
            "image-id",
        ];
        let mut values: [Option<String>; 7] = Default::default();
        for arg in args {
            let arg = arg
                .to_str()
                .ok_or_else(|| format!("argument {arg:?} is not UTF-8"))?;
            let (name, value) = arg
                .strip_prefix("--")
                .and_then(|option| option.split_once('='))
                .ok_or_else(|| format!("unexpected argument {arg:?}, expected --name=value"))?;
            let index = NAMES
                .iter()
                .position(|known| *known == name)
                .ok_or_else(|| format!("unknown option --{name}"))?;
            if values[index].replace(value.to_string()).is_some() {
                return Err(format!("--{name} is given twice"));
            }
        }
        let [
            bucket_url,
            storage_path,
            additional_paths,
            owner,
            version_file,
            region,
            image_id,
        ] = values;
        let required = |value: Option<String>, name: &str, allow_empty: bool| match value {
            Some(value) if allow_empty || !value.is_empty() => Ok(value),
            _ => Err(format!("--{name} is required")),
        };
        let optional = |value: Option<String>| value.filter(|v| !v.is_empty());
        let args = Self {
            bucket_url: required(bucket_url, "bucket-url", false)?,
            storage_path: required(storage_path, "storage-path", false)?,
            additional_paths: required(additional_paths, "additional-paths", true)?,
            owner: required(owner, "owner", false)?,
            version_file: required(version_file, "version-file", false)?,
            region: optional(region),
            image_id: optional(image_id),
        };
        let bucket = args
            .bucket_url
            .strip_prefix("s3://")
            .or_else(|| args.bucket_url.strip_prefix("gs://"));
        if bucket.is_none_or(str::is_empty) {
            return Err(format!(
                "--bucket-url {:?} is not s3://NAME or gs://NAME",
                args.bucket_url
            ));
        }
        Ok(args)
    }
}

/// A parsed and resolved invocation.
struct Request {
    bucket_url: String,
    region: Option<String>,
    storage_path: PathBuf,
    layout: WarmingLayout,
    options: RestoreOptions,
    version_file: PathBuf,
}

impl Request {
    /// Parses `args` and resolves the owner, reporting a failure on `err` and
    /// returning the exit code for it.
    fn prepare(args: &[OsString], err: &mut dyn Write) -> Result<Self, u8> {
        let usage = |err: &mut dyn Write, message: &dyn Display| {
            line(err, format_args!("[WARMING] {COMMAND}: {message}"));
            line(err, format_args!("[WARMING] {USAGE}"));
            FATAL
        };
        let args = Args::parse(args).map_err(|e| usage(err, &e))?;
        WarmingLayout::new(&args.storage_path, "").map_err(|e| usage(err, &e))?;
        let layout =
            WarmingLayout::new(&args.storage_path, &args.additional_paths).map_err(|e| {
                line(
                    err,
                    format_args!(
                        "[WARMING] Skipping the restore: --additional-paths: {e}; the runner starts cold"
                    ),
                );
                POINTERS_UNREADABLE
            })?;
        let uid = uid_of(&args.owner).map_err(|e| usage(err, &e))?;
        let options = RestoreOptions {
            runner_image_id: args.image_id,
            owner: Some(Owner::of_standard_paths(&layout, uid, 0)),
            ..RestoreOptions::default()
        };
        Ok(Self {
            bucket_url: args.bucket_url,
            region: args.region,
            storage_path: PathBuf::from(args.storage_path),
            layout,
            options,
            version_file: PathBuf::from(args.version_file),
        })
    }
}

/// Restores from `store` as `request` says, logs to `err` and returns the
/// exit code.
async fn execute<S: Store>(store: &Arc<S>, request: &Request, err: &mut dyn Write) -> u8 {
    line(
        err,
        format_args!(
            "[WARMING TIMING] host=1 concurrency={} reflink={}",
            request.options.concurrency,
            u8::from(reflink_supported(&request.storage_path))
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
    let result = restore_with_fallback(store, &request.layout, &request.options).await;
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

    use aspect_warming::fallback::{Failure, Outcome, Pointer};
    use aspect_warming::manifest::{FORMAT, Manifest, Totals};
    use aspect_warming::restore::RestoreCounts;
    use aspect_warming::store::LocalStore;
    use regex::Regex;

    use super::*;

    fn os(args: &[&str]) -> Vec<OsString> {
        args.iter().map(OsString::from).collect()
    }

    /// Valid arguments for `dir`, with `extra` appended.
    fn args_in(dir: &Path, extra: &[&str]) -> Vec<OsString> {
        let mut args = vec![
            "--bucket-url=s3://bucket".to_string(),
            format!("--storage-path={}", dir.join("storage").display()),
            format!("--additional-paths={}", dir.join("extra").display()),
            "--owner=root".to_string(),
            format!("--version-file={}", dir.join("version").display()),
        ];
        args.extend(extra.iter().map(|s| s.to_string()));
        args.into_iter().map(OsString::from).collect()
    }

    fn prepare(args: &[OsString]) -> (Result<Request, u8>, String) {
        let mut err = Vec::new();
        let request = Request::prepare(args, &mut err);
        (request, String::from_utf8(err).unwrap())
    }

    #[test]
    fn recognises_only_the_exact_first_argument() {
        assert!(is_invocation(&os(&["aspect", COMMAND])));
        assert!(is_invocation(&os(&[
            "/usr/bin/aspect",
            COMMAND,
            "--owner=x"
        ])));
        assert!(!is_invocation(&os(&["aspect"])));
        assert!(!is_invocation(&os(&["aspect", "build", COMMAND])));
        assert!(!is_invocation(&os(&["aspect", "__warming_restore2"])));
        assert!(!is_invocation(&os(&["aspect", "--__warming_restore"])));
    }

    #[test]
    fn parses_every_option() {
        let args = Args::parse(&os(&[
            "--bucket-url=gs://bucket",
            "--storage-path=/mnt/ephemeral",
            "--additional-paths=/opt/a,/opt/b",
            "--owner=runner",
            "--version-file=/tmp/version",
            "--region=us-east-2",
            "--image-id=ami-1",
        ]))
        .unwrap();
        assert_eq!(
            args,
            Args {
                bucket_url: "gs://bucket".into(),
                storage_path: "/mnt/ephemeral".into(),
                additional_paths: "/opt/a,/opt/b".into(),
                owner: "runner".into(),
                version_file: "/tmp/version".into(),
                region: Some("us-east-2".into()),
                image_id: Some("ami-1".into()),
            }
        );
    }

    #[test]
    fn empty_optional_values_are_absent() {
        let args = Args::parse(&os(&[
            "--bucket-url=s3://bucket",
            "--storage-path=/mnt/ephemeral",
            "--additional-paths=",
            "--owner=runner",
            "--version-file=/tmp/version",
            "--region=",
            "--image-id=",
        ]))
        .unwrap();
        assert_eq!(args.additional_paths, "");
        assert_eq!(args.region, None);
        assert_eq!(args.image_id, None);
    }

    #[test]
    fn rejects_bad_arguments() {
        let valid = [
            "--bucket-url=s3://bucket",
            "--storage-path=/mnt/ephemeral",
            "--additional-paths=",
            "--owner=runner",
            "--version-file=/tmp/version",
        ];
        assert!(Args::parse(&os(&valid)).is_ok());
        for missing in 0..valid.len() {
            let mut args = valid.to_vec();
            args.remove(missing);
            let e = Args::parse(&os(&args)).unwrap_err();
            assert!(e.contains("is required"), "{e}");
        }
        // Replaces the option `arg` names, or appends `arg`.
        let with = |arg: &'static str| {
            let mut args = valid.to_vec();
            match arg.split_once('=') {
                Some((name, _)) => match args.iter().position(|a| a.starts_with(name)) {
                    Some(i) => args[i] = arg,
                    None => args.push(arg),
                },
                None => args.push(arg),
            }
            args
        };
        let mut twice = valid.to_vec();
        twice.push("--owner=other");
        let cases = [
            (with("--owner="), "--owner is required"),
            (with("--storage-path="), "--storage-path is required"),
            (with("--version-file="), "--version-file is required"),
            (with("--bucket-url="), "--bucket-url is required"),
            (
                with("--bucket-url=https://b"),
                "is not s3://NAME or gs://NAME",
            ),
            (with("--bucket-url=s3://"), "is not s3://NAME or gs://NAME"),
            (with("--bucket-url=bucket"), "is not s3://NAME or gs://NAME"),
            (with("--colour=blue"), "unknown option --colour"),
            (with("--owner"), "expected --name=value"),
            (with("positional"), "expected --name=value"),
            (twice, "--owner is given twice"),
        ];
        for (args, expected) in cases {
            let e = Args::parse(&os(&args)).unwrap_err();
            assert!(e.contains(expected), "{args:?}: {e}");
        }
    }

    #[test]
    fn usage_errors_exit_1_with_warming_lines() {
        let dir = tempfile::tempdir().unwrap();
        let cases = [
            os(&[]),
            args_in(dir.path(), &["--colour=blue"]),
            os(&[
                "--bucket-url=s3://bucket",
                "--storage-path=/",
                "--additional-paths=",
                "--owner=root",
                "--version-file=/tmp/version",
            ]),
            os(&[
                "--bucket-url=s3://bucket",
                "--storage-path=/mnt/ephemeral",
                "--additional-paths=",
                "--owner=no-such-user-aspect-warming",
                "--version-file=/tmp/version",
            ]),
        ];
        for args in cases {
            let (request, err) = prepare(&args);
            assert_eq!(request.err(), Some(FATAL), "{args:?}");
            let lines: Vec<&str> = err.lines().collect();
            assert_eq!(lines.len(), 2, "{err}");
            assert!(
                lines[0].starts_with("[WARMING] __warming_restore: "),
                "{err}"
            );
            assert!(lines[1].starts_with("[WARMING] usage: "), "{err}");
        }
        assert!(!dir.path().join("version").exists());
    }

    #[test]
    fn unusable_additional_paths_start_the_runner_cold() {
        let dir = tempfile::tempdir().unwrap();
        let containing_storage = format!("/opt/cache,{}", dir.path().display());
        for paths in [
            "/opt/cache,/",
            "/home/runner/../cache",
            containing_storage.as_str(),
        ] {
            let mut args = args_in(dir.path(), &[]);
            args.retain(|a| !a.to_string_lossy().starts_with("--additional-paths="));
            args.push(format!("--additional-paths={paths}").into());
            let (request, err) = prepare(&args);
            assert_eq!(request.err(), Some(POINTERS_UNREADABLE), "{paths}: {err}");
            assert_eq!(err.lines().count(), 1, "{err}");
            assert!(err.starts_with("[WARMING] Skipping the restore: "), "{err}");
        }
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
        let dir = tempfile::tempdir().unwrap();
        let (request, _) = prepare(&args_in(dir.path(), &["--image-id=ami-1"]));
        let request = request.unwrap();
        let owner = request.options.owner.as_ref().unwrap();
        assert_eq!((owner.uid, owner.gid), (0, 0));
        assert_eq!(owner.roots, request.layout.standard_paths());
        assert_eq!(request.layout.additional_paths().len(), 1);
        assert_eq!(request.options.runner_image_id.as_deref(), Some("ami-1"));
        assert_eq!(request.region, None);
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
    /// the arguments a bootstrap passes.
    struct Runner {
        dir: tempfile::TempDir,
        request: Request,
    }

    impl Runner {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let (request, _) = prepare(&args_in(dir.path(), &[]));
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
            let store = Arc::new(LocalStore::new(self.bucket()));
            let mut err = Vec::new();
            let code = execute(&store, &self.request, &mut err).await;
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
