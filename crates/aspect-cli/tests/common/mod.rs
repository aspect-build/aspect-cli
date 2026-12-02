//! Shared by the integration tests under `tests/`, each of which spawns the
//! built CLI. Compiled into every test crate that declares `mod common;`.

mod hang_diag;

#[allow(unused_imports)]
pub use hang_diag::describe;

/// Locate the CLI under test.
///
/// Bazel sets `ASPECT_CLI_BIN` from the `rust_test` rule's `env` via
/// `$(rootpath :aspect-cli)`, relative to the runfiles root that is a Bazel-run
/// test's cwd. Under cargo, `CARGO_BIN_EXE_*` points at the binary cargo already
/// built for this test; `option_env!` because that variable does not exist in a
/// Bazel build, where `env!` would fail to compile.
///
/// The first call also points the task history and the CLI's cache at the
/// test binary's own folders ([`isolate_writes`]): every CLI a test spawns
/// inherits them, and one whose command clears its environment
/// (`env_clear()`) gets them back through [`base_env`].
pub fn aspect_cli() -> String {
    isolate_writes();
    match std::env::var("ASPECT_CLI_BIN") {
        Ok(p) => std::fs::canonicalize(&p)
            .unwrap_or_else(|e| panic!("ASPECT_CLI_BIN={p:?} not found: {e}"))
            .to_string_lossy()
            .into_owned(),
        Err(_) => option_env!("CARGO_BIN_EXE_aspect-cli")
            .expect("set ASPECT_CLI_BIN or run under cargo")
            .to_string(),
    }
}

/// Where a test run's scratch folders live: Bazel's `$TEST_TMPDIR` for the
/// test, which is not under the temp dir in Bazel's sandbox, else the temp
/// dir.
pub fn scratch_root() -> std::path::PathBuf {
    std::env::var_os("TEST_TMPDIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
}

/// This test run's own folder under [`scratch_root`], which every CLI a test
/// spawns writes under: `aspect-tests` in Bazel's `$TEST_TMPDIR`, else one
/// per test process (`aspect-tests-<binary>-<pid>`), the folders of runs no
/// longer running removed when it is made, so they never pile up.
pub fn run_dir() -> &'static std::path::Path {
    static DIR: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();
    DIR.get_or_init(|| {
        let dir = match std::env::var_os("TEST_TMPDIR") {
            Some(_) => scratch_root().join("aspect-tests"),
            None => {
                let prefix = format!("aspect-tests-{}-", test_binary());
                prune_runs(&prefix);
                scratch_root().join(format!("{prefix}{}", std::process::id()))
            }
        };
        std::fs::create_dir_all(&dir)
            .unwrap_or_else(|e| panic!("cannot make {}: {e}", dir.display()));
        dir
    })
}

/// Remove the temp dir's `<prefix><pid>` folders of processes no longer
/// running: earlier runs of this test binary. Best effort.
fn prune_runs(prefix: &str) {
    let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(pid) = name
            .strip_prefix(prefix)
            .filter(|p| p.parse::<u32>().is_ok())
        else {
            continue;
        };
        // `ps -p` fails for a pid no process has, whoever's it would be.
        let gone = std::process::Command::new("ps")
            .args(["-p", pid])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| !s.success());
        if gone {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

/// The test run's task history folder ([`run_dir`]), which every CLI a test
/// spawns writes to unless the test names its own.
#[allow(dead_code)]
pub fn test_history_dir() -> std::path::PathBuf {
    run_dir().join("history")
}

/// The entries of the task history at `root`, one per run kept, in every
/// workspace's folder (named by its root's MD5, in hex), in no order.
#[allow(dead_code)]
pub fn history_entries(root: &std::path::Path) -> Vec<std::path::PathBuf> {
    let dirs = |dir: &std::path::Path| -> Vec<std::path::PathBuf> {
        std::fs::read_dir(dir)
            .map(|d| {
                d.flatten()
                    .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
                    .map(|e| e.path())
                    .collect()
            })
            .unwrap_or_default()
    };
    dirs(root)
        .into_iter()
        .filter(|f| {
            f.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.len() == 32 && n.bytes().all(|b| b.is_ascii_hexdigit()))
        })
        .flat_map(|f| dirs(&f))
        .collect()
}

/// `HOME` as the test process had it before [`isolate_writes`] gave the
/// tests a scratch one: for the tools a test runs itself (cargo), not for a
/// CLI under test.
#[allow(dead_code)]
pub fn real_home() -> Option<std::ffi::OsString> {
    isolate_writes();
    REAL_HOME.get().cloned().flatten()
}

static REAL_HOME: std::sync::OnceLock<Option<std::ffi::OsString>> = std::sync::OnceLock::new();

/// The test binary's name, without the `-<hash>` cargo adds.
fn test_binary() -> String {
    let exe = std::env::current_exe().ok();
    let stem = exe
        .as_deref()
        .and_then(|p| p.file_stem())
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "tests".into());
    match stem.rsplit_once('-') {
        Some((name, hash)) if hash.len() == 16 && hash.chars().all(|c| c.is_ascii_hexdigit()) => {
            name.to_string()
        }
        _ => stem,
    }
}

/// Once per test process: `ASPECT_HISTORY_DIR`, `ASPECT_CLI_CACHE` and
/// `HOME` set in its own environment, which every CLI it spawns inherits,
/// to folders of the test run's own ([`run_dir`]): `history`, `cache` and
/// an empty `home`, so no test writes the developer's task history or
/// cache, nor reads their user-level config. A command that clears its
/// environment gets them back through [`base_env`]; a test that names its
/// own still wins. Before then the process may not have started a thread
/// that reads the environment outside std's lock.
pub fn isolate_writes() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let home = run_dir().join("home");
        std::fs::create_dir_all(&home)
            .unwrap_or_else(|e| panic!("cannot make {}: {e}", home.display()));
        let _ = REAL_HOME.set(std::env::var_os("HOME"));
        // SAFETY: std's `set_var` and every std read of the environment
        // (a `Command`'s spawn among them) take its lock; the test harness's
        // threads read it only through std.
        unsafe {
            std::env::set_var("ASPECT_HISTORY_DIR", test_history_dir());
            std::env::set_var("ASPECT_CLI_CACHE", run_dir().join("cache"));
            std::env::set_var("HOME", home);
        }
    });
}

/// The environment a spawned CLI runs under: the developer's own, minus everything
/// that would make the result depend on where the test ran.
///
/// `ASPECT_*` would override a fixture's config, the CI identity variables
/// steer the built-in tasks into their CI code paths (status checks, runner
/// detection) - the same filtering `tools/cache-diff-integration.py` does for
/// the same reason - a coding agent's variables switch the console to its
/// `agent` layout, `CLICOLOR_FORCE` would color piped output, and `OTEL_*`
/// would register exporters that print to stderr or ship to a collector.
/// The colour theme gets a known dark background (`COLORFGBG`), 256 colours
/// (`TERM`), and none of the developer's `COLORTERM`, `NO_COLOR`, or the
/// variables that say which terminal or session it is (hyperlinks, SSH).
/// `PATH` stays. `HOME`, the task history and the CLI's cache are the test
/// run's own folders ([`isolate_writes`]).
#[allow(dead_code)]
pub fn base_env() -> std::collections::HashMap<String, String> {
    hang_diag::watch_for_hangs();
    const DROP_NAMES: &[&str] = &[
        "BUILDKITE",
        "CI",
        "CLICOLOR_FORCE",
        "COLORFGBG",
        "COLORTERM",
        "NO_COLOR",
        "TERM_PROGRAM",
        "TMUX",
        "KITTY_WINDOW_ID",
        "WT_SESSION",
        "VTE_VERSION",
        "SSH_CONNECTION",
        "SSH_TTY",
    ];
    const DROP_PREFIXES: &[&str] = &[
        "ASPECT_",
        "BASIL_",
        "BUILDKITE_",
        "CIRCLE",
        "GITHUB_",
        "GITLAB_",
        "OTEL_",
    ];
    isolate_writes();
    let mut env: std::collections::HashMap<String, String> = std::env::vars()
        .filter(|(k, _)| {
            !DROP_NAMES.contains(&k.as_str())
                && !axl_runtime::agent::ENV_VARS.contains(&k.as_str())
                && !DROP_PREFIXES.iter().any(|p| k.starts_with(p))
        })
        .collect();
    // A known dark background: the theme's fixed colours, at 256 without
    // `COLORTERM`, and no system appearance asked. A test of another
    // background sets its own.
    env.insert("COLORFGBG".into(), "15;0".into());
    env.insert("TERM".into(), "xterm-256color".into());
    // A task that keeps a history (any but `keep_history = False`) writes
    // its record to the test's own, not the user's. A test that reads the history names
    // its own after this.
    env.insert(
        "ASPECT_HISTORY_DIR".into(),
        test_history_dir().to_string_lossy().into_owned(),
    );
    if let Some(cache) = std::env::var_os("ASPECT_CLI_CACHE") {
        env.insert(
            "ASPECT_CLI_CACHE".into(),
            cache.to_string_lossy().into_owned(),
        );
    }
    env
}

/// `cmd` without a coding agent's variables, which would switch the console
/// to its `agent` layout, for a test that otherwise keeps the developer's
/// environment.
#[allow(dead_code)]
pub fn without_coding_agent(cmd: &mut std::process::Command) -> &mut std::process::Command {
    for var in axl_runtime::agent::ENV_VARS {
        cmd.env_remove(var);
    }
    cmd
}

/// Locate basil, the fake `bazel` the CLI is pointed at.
///
/// Bazel sets `BASIL_BIN` from the `rust_test` rule's `env` via
/// `$(rootpath //crates/basil)`, relative to the runfiles root that is a
/// Bazel-run test's cwd. Under cargo, `CARGO_BIN_EXE_*` covers only this
/// crate's own binaries, so basil is built on demand and found next to this
/// test executable — the same recursive-cargo pattern `axl_runtime::test` uses.
#[allow(dead_code)]
pub fn basil_bin() -> &'static str {
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::OnceLock;

    static BIN: OnceLock<String> = OnceLock::new();
    BIN.get_or_init(|| {
        if let Ok(p) = std::env::var("BASIL_BIN") {
            return std::fs::canonicalize(&p)
                .unwrap_or_else(|e| panic!("BASIL_BIN={p:?} not found: {e}"))
                .to_string_lossy()
                .into_owned();
        }
        let test_exe = std::env::current_exe().expect("current_exe");
        let mut path: PathBuf = test_exe.parent().expect("test exe parent").to_path_buf();
        if path.ends_with("deps") {
            path.pop();
        }
        path.push("basil");
        if !path.exists() {
            let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_string());
            // Only reached under cargo, which sets CARGO_MANIFEST_DIR for test
            // binaries. Read at run time: env! would embed the build path.
            let manifest_dir = std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR");
            let workspace_root = PathBuf::from(manifest_dir)
                .parent()
                .and_then(Path::parent)
                .expect("workspace root above crates/aspect-cli")
                .to_path_buf();
            let mut build = Command::new(&cargo);
            // Cargo's own registry and toolchain are under the real HOME.
            if let Some(home) = real_home() {
                build.env("HOME", home);
            }
            let status = build
                .args(["build", "--quiet", "-p", "basil"])
                .current_dir(&workspace_root)
                .status()
                .expect("invoking cargo to build basil");
            assert!(status.success(), "cargo build -p basil failed: {status}");
        }
        assert!(path.exists(), "basil not found at {}", path.display());
        path.to_string_lossy().into_owned()
    })
}

/// The pids of every process under `pid`, its children's children too,
/// from `ps` (Linux and macOS alike); none when `ps` can't be run.
#[allow(dead_code)]
pub fn descendants(pid: u32) -> Vec<u32> {
    // `ps` names every process's parent on Linux and macOS alike.
    let table = std::process::Command::new("ps")
        .args(["-A", "-o", "pid=,ppid="])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();
    let pairs: Vec<(u32, u32)> = table
        .lines()
        .filter_map(|l| {
            let mut f = l.split_whitespace();
            Some((f.next()?.parse().ok()?, f.next()?.parse().ok()?))
        })
        .collect();
    let mut out = vec![];
    let mut todo = vec![pid];
    while let Some(p) = todo.pop() {
        for &(c, pp) in &pairs {
            if pp == p && !out.contains(&c) {
                out.push(c);
                todo.push(c);
            }
        }
    }
    out
}

/// What the closing line says the task took (`→ Passed held task in 3.0s`,
/// `… (exit 3) in 503ms`), in milliseconds.
#[allow(dead_code)]
pub fn closing_line_ms(stderr: &str) -> u64 {
    let line = stderr
        .lines()
        .rev()
        .find(|l| l.contains(" task") && l.contains(" in "))
        .unwrap_or_else(|| panic!("no closing line in {stderr:?}"));
    let took = line
        .rsplit(" in ")
        .next()
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap();
    if let Some(ms) = took.strip_suffix("ms") {
        ms.parse().unwrap()
    } else {
        (took.strip_suffix('s').unwrap().parse::<f64>().unwrap() * 1000.0) as u64
    }
}

/// An HTTP server on 127.0.0.1 serving `files` by path, one request per
/// connection: its base URL, and the path of every request it has had.
#[allow(dead_code)]
pub fn serve(
    files: Vec<(&'static str, Vec<u8>)>,
) -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
    use std::io::{BufRead, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let base = format!("http://{}", listener.local_addr().unwrap());
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let log = seen.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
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
#[allow(dead_code)]
pub fn multitool_host() -> (&'static str, &'static str) {
    let cpu = match std::env::consts::ARCH {
        "aarch64" => "arm64",
        other => other,
    };
    (std::env::consts::OS, cpu)
}
