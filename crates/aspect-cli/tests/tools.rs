//! `@aspect//tools.axl` against a real CLI and a local HTTP server: a tool
//! pinned in the repository's `.aspect/tools.lock.json` is downloaded,
//! checked, unpacked and run; a second run is served from the cache without a
//! request; a wrong sha256 fails, naming the tool, and leaves nothing cached;
//! an archive's lockfile `type` stands in for a URL without an extension, and
//! the error without one asks for it; a cache entry missing its executable is
//! made again; runs racing on an empty cache all succeed and leave one
//! entry per tool; and under a umask of 0, nothing in an entry is writable by
//! another user.

mod common;

use common::{aspect_cli, base_env};
use sha2::{Digest, Sha256};
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::{Arc, Mutex};

const ARCHIVED: &[u8] = b"#!/bin/sh\necho \"archived ok $1\"\n";
const PLAIN: &[u8] = b"#!/bin/sh\necho \"plain ok $1\"\n";

/// A `.tar.gz` holding `mytool-1.0/bin/mytool` (mode 0755, `ARCHIVED`).
fn archive() -> Vec<u8> {
    let mut tar = tar::Builder::new(Vec::new());
    let mut header = tar::Header::new_gnu();
    header.set_size(ARCHIVED.len() as u64);
    header.set_mode(0o755);
    header.set_entry_type(tar::EntryType::Regular);
    tar.append_data(&mut header, "mytool-1.0/bin/mytool", ARCHIVED)
        .unwrap();
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    gz.write_all(&tar.into_inner().unwrap()).unwrap();
    gz.finish().unwrap()
}

fn sha256(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// An HTTP server on 127.0.0.1 serving `files` by path, one request per
/// connection: its base URL, and the path of every request it has had.
fn serve(files: Vec<(&'static str, Vec<u8>)>) -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let base = format!("http://{}", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut request = String::new();
            if reader.read_line(&mut request).is_err() {
                continue;
            }
            let mut line = String::new();
            while reader.read_line(&mut line).is_ok_and(|n| n > 2) {
                line.clear();
            }
            let path = request.split(' ').nth(1).unwrap_or("").to_string();
            log.lock().unwrap().push(path.clone());
            let (status, body) = match files.iter().find(|(p, _)| *p == path) {
                Some((_, body)) => ("200 OK", body.as_slice()),
                None => ("404 Not Found", &b""[..]),
            };
            let head = format!(
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(body);
        }
    });
    (base, seen)
}

/// This host in multitool's `os` and `cpu` names.
fn host() -> (&'static str, &'static str) {
    let cpu = match std::env::consts::ARCH {
        "aarch64" => "arm64",
        other => other,
    };
    (std::env::consts::OS, cpu)
}

/// A repository lockfile pinning `mytool` (the archive) and `plain` (the
/// file, with `plain_sha256`) for this host at `base`.
fn lockfile(base: &str, archive_sha256: &str, plain_sha256: &str) -> String {
    let (os, cpu) = host();
    serde_json::json!({
        "$schema": "https://raw.githubusercontent.com/bazel-contrib/rules_multitool/main/lockfile.schema.json",
        "mytool": {"binaries": [{
            "kind": "archive",
            "url": format!("{base}/mytool-1.0.tar.gz"),
            "file": "mytool-1.0/bin/mytool",
            "sha256": archive_sha256,
            "os": os,
            "cpu": cpu,
        }]},
        "plain": {"binaries": [{
            "kind": "file",
            "url": format!("{base}/plain"),
            "sha256": plain_sha256,
            "os": os,
            "cpu": cpu,
        }]},
    })
    .to_string()
}

const TASK: &str = r#"
load("@aspect//tools.axl", "tools")

def _impl(ctx):
    t = tools.new(ctx)
    for name in ["mytool", "plain"]:
        out = ctx.std.process.command(t.path(name)).args(["hi"]).stdout("piped").spawn().wait_with_output()
        if out.status.code != 0:
            return out.status.code
        ctx.std.io.stdout.write(out.stdout)
    return 0

tooltest = task(implementation = _impl, summary = "Run the pinned tools.")
"#;

/// A workspace whose `.aspect/tools.lock.json` is `lock`, with a task that
/// runs both tools, and an empty cache and home beside it.
struct Workspace {
    dir: tempfile::TempDir,
}

impl Workspace {
    fn new(lock: &str) -> Self {
        let dir = tempfile::tempdir().expect("temp dir");
        let root = dir.path().join("repo");
        std::fs::create_dir_all(root.join(".aspect")).unwrap();
        std::fs::create_dir_all(dir.path().join("home")).unwrap();
        std::fs::write(root.join("MODULE.aspect"), "").unwrap();
        std::fs::write(root.join(".aspect/tasks.axl"), TASK).unwrap();
        std::fs::write(root.join(".aspect/tools.lock.json"), lock).unwrap();
        Workspace { dir }
    }

    fn cache(&self) -> PathBuf {
        self.dir.path().join("cache")
    }

    fn run(&self) -> Output {
        self.command(Command::new(aspect_cli()).arg("tooltest"))
    }

    /// [`Workspace::run`] with the CLI's umask set to `umask`.
    fn run_with_umask(&self, umask: &str) -> Output {
        self.command(
            Command::new("/bin/sh")
                .arg("-c")
                .arg(format!("umask {umask} && exec \"$0\" tooltest"))
                .arg(aspect_cli()),
        )
    }

    /// `command`, which runs the task, in this workspace with its own cache,
    /// home and no credentials.
    fn command(&self, command: &mut Command) -> Output {
        command
            .current_dir(self.dir.path().join("repo"))
            .env_clear()
            .envs(base_env())
            .env("ASPECT_CLI_CACHE", self.cache())
            .env("HOME", self.dir.path().join("home"))
            .env(
                "ASPECT_CREDENTIALS_FILE",
                self.dir.path().join("credentials"),
            )
            // The server is local; a developer's or CI's proxy must not take it.
            .env("NO_PROXY", "127.0.0.1")
            .env("no_proxy", "127.0.0.1")
            .env_remove("HTTP_PROXY")
            .env_remove("http_proxy")
            .env_remove("ALL_PROXY")
            .env_remove("all_proxy")
            .output()
            .expect("running `aspect tooltest`")
    }
}

fn entries(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .map(|d| {
            d.flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

#[test]
fn a_pinned_tool_is_fetched_once_and_run() {
    let archive = archive();
    let (archive_sha, plain_sha) = (sha256(&archive), sha256(PLAIN));
    let (base, seen) = serve(vec![
        ("/mytool-1.0.tar.gz", archive),
        ("/plain", PLAIN.to_vec()),
    ]);
    let ws = Workspace::new(&lockfile(&base, &archive_sha, &plain_sha));

    let first = ws.run();
    let stdout = String::from_utf8_lossy(&first.stdout);
    let stderr = String::from_utf8_lossy(&first.stderr);
    assert_eq!(first.status.code(), Some(0), "{stdout}\n{stderr}");
    assert_eq!(stdout, "archived ok hi\nplain ok hi\n", "{stderr}");
    assert_eq!(
        *seen.lock().unwrap(),
        vec!["/mytool-1.0.tar.gz", "/plain"],
        "one request per tool"
    );
    let tools = ws.cache().join("tools");
    let mut want = vec![archive_sha.clone(), plain_sha.clone()];
    want.sort();
    assert_eq!(
        entries(&tools),
        want,
        "an entry per sha256, no staging left"
    );
    assert!(
        tools
            .join(&archive_sha)
            .join("mytool-1.0/bin/mytool")
            .is_file()
    );
    assert_eq!(entries(&tools.join(&plain_sha)), vec!["plain"]);

    let second = ws.run();
    assert_eq!(
        second.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&second.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&second.stdout),
        "archived ok hi\nplain ok hi\n"
    );
    assert_eq!(
        seen.lock().unwrap().len(),
        2,
        "the second run downloaded again"
    );
}

#[test]
fn a_wrong_sha256_fails_and_caches_nothing() {
    let archive = archive();
    let archive_sha = sha256(&archive);
    let (base, _seen) = serve(vec![
        ("/mytool-1.0.tar.gz", archive),
        ("/plain", PLAIN.to_vec()),
    ]);
    let wrong = "0".repeat(64);
    let ws = Workspace::new(&lockfile(&base, &archive_sha, &wrong));

    let out = ws.run();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_ne!(out.status.code(), Some(0), "{stderr}");
    assert!(
        stderr.contains(&format!("could not download plain from {base}/plain"))
            && stderr.contains("checksum mismatch"),
        "{stderr}"
    );
    assert!(!stderr.contains("Traceback"), "{stderr}");
    assert_eq!(
        entries(&ws.cache().join("tools")),
        vec![archive_sha],
        "only the good tool is cached, and no staging is left"
    );
}

/// An archive served under a name with no extension unpacks by the lockfile's
/// `type`, whatever that name is, even one the staging folder uses itself;
/// without one, the error asks for a `type`.
#[test]
fn an_archive_type_stands_in_for_the_url_extension() {
    let archive = archive();
    let (archive_sha, plain_sha) = (sha256(&archive), sha256(PLAIN));
    let (base, _seen) = serve(vec![
        ("/download", archive.clone()),
        ("/entry", archive),
        ("/plain", PLAIN.to_vec()),
    ]);
    let mut lock: serde_json::Value =
        serde_json::from_str(&lockfile(&base, &archive_sha, &plain_sha)).unwrap();
    lock["mytool"]["binaries"][0]["url"] = format!("{base}/download").into();
    let out = Workspace::new(&lock.to_string()).run();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_ne!(out.status.code(), Some(0), "{stderr}");
    assert!(
        stderr.contains(&format!("could not unpack mytool from {base}/download"))
            && stderr.contains("give the binary a `type`"),
        "{stderr}"
    );
    for name in ["download", "entry"] {
        let mut lock: serde_json::Value =
            serde_json::from_str(&lockfile(&base, &archive_sha, &plain_sha)).unwrap();
        let binary = &mut lock["mytool"]["binaries"][0];
        binary["url"] = format!("{base}/{name}").into();
        binary["type"] = "tar.gz".into();
        let ws = Workspace::new(&lock.to_string());

        let out = ws.run();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(0), "{name}: {stderr}");
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            "archived ok hi\nplain ok hi\n",
            "{name}"
        );
    }
}

/// An archive's entry that lost its executable (a removal cut short) is
/// downloaded and replaced whole, not left failing every run.
#[test]
fn a_damaged_cache_entry_is_made_again() {
    let archive = archive();
    let (archive_sha, plain_sha) = (sha256(&archive), sha256(PLAIN));
    let (base, seen) = serve(vec![
        ("/mytool-1.0.tar.gz", archive),
        ("/plain", PLAIN.to_vec()),
    ]);
    let ws = Workspace::new(&lockfile(&base, &archive_sha, &plain_sha));
    let first = ws.run();
    assert_eq!(
        first.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );

    let entry = ws.cache().join("tools").join(&archive_sha);
    std::fs::remove_dir_all(entry.join("mytool-1.0/bin")).unwrap();
    std::fs::write(entry.join("mytool-1.0/partial"), "").unwrap();
    let second = ws.run();
    let stderr = String::from_utf8_lossy(&second.stderr);
    assert_eq!(second.status.code(), Some(0), "{stderr}");
    assert_eq!(
        String::from_utf8_lossy(&second.stdout),
        "archived ok hi\nplain ok hi\n"
    );
    assert_eq!(
        seen.lock().unwrap().len(),
        3,
        "the archive alone is fetched again"
    );
    assert!(
        !entry.join("mytool-1.0/partial").exists(),
        "the damaged entry was kept"
    );
    assert_eq!(
        entries(&ws.cache().join("tools")).len(),
        2,
        "no staging is left"
    );
}

/// Under a umask of 0, every folder and file of an entry, the entry's own
/// folder included, is writable by its owner alone, for a plain file as for
/// an archive: another user who could write a folder could swap the tool in
/// it.
#[cfg(unix)]
#[test]
fn an_entry_is_writable_by_its_owner_alone() {
    use std::os::unix::fs::PermissionsExt;
    let archive = archive();
    let (archive_sha, plain_sha) = (sha256(&archive), sha256(PLAIN));
    let (base, _seen) = serve(vec![
        ("/mytool-1.0.tar.gz", archive),
        ("/plain", PLAIN.to_vec()),
    ]);
    let ws = Workspace::new(&lockfile(&base, &archive_sha, &plain_sha));
    let out = ws.run_with_umask("0");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    let mut paths = vec![
        ws.cache().join("tools").join(&archive_sha),
        ws.cache().join("tools").join(&plain_sha),
    ];
    let mut checked = 0;
    while let Some(path) = paths.pop() {
        let meta = std::fs::symlink_metadata(&path).unwrap();
        let mode = meta.permissions().mode();
        assert_eq!(mode & 0o022, 0, "{} is {mode:o}", path.display());
        if meta.is_dir() {
            paths.extend(std::fs::read_dir(&path).unwrap().map(|e| e.unwrap().path()));
        }
        checked += 1;
    }
    assert_eq!(checked, 6, "two entries, two folders and two files");
}

/// Runs racing to fill an empty cache all succeed, and leave one entry per
/// sha256 and no staging folder, whichever rename wins.
#[test]
fn racing_runs_share_one_entry() {
    let archive = archive();
    let (archive_sha, plain_sha) = (sha256(&archive), sha256(PLAIN));
    let (base, _seen) = serve(vec![
        ("/mytool-1.0.tar.gz", archive),
        ("/plain", PLAIN.to_vec()),
    ]);
    let ws = Workspace::new(&lockfile(&base, &archive_sha, &plain_sha));
    let outputs: Vec<Output> = std::thread::scope(|scope| {
        let runs: Vec<_> = (0..4).map(|_| scope.spawn(|| ws.run())).collect();
        runs.into_iter().map(|r| r.join().unwrap()).collect()
    });
    for out in &outputs {
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(0), "{stderr}");
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            "archived ok hi\nplain ok hi\n",
            "{stderr}"
        );
    }
    let mut want = vec![archive_sha, plain_sha];
    want.sort();
    assert_eq!(entries(&ws.cache().join("tools")), want);
}
