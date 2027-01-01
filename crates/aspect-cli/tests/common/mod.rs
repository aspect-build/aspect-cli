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
        Err(_) => match option_env!("CARGO_BIN_EXE_aspect-cli") {
            Some(p) => p.to_string(),
            None => panic!("set ASPECT_CLI_BIN or run under cargo"),
        },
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
        // `ps -p` exits 1 and says nothing for a pid no process has,
        // whoever's it would be. A `ps` that failed otherwise (it says why:
        // under heavy load, a fork or sysctl it could not make) proves
        // nothing, and the folder of a run still going (its history, basil's
        // install base) must not go from under it.
        let gone = std::process::Command::new("ps")
            .args(["-p", pid, "-o", "pid="])
            .output()
            .is_ok_and(|o| {
                o.status.code() == Some(1) && o.stdout.is_empty() && o.stderr.is_empty()
            });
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
/// run's own folders ([`isolate_writes`]), as is basil's `install_base`
/// (`BASIL_INSTALL_BASE`, `run_dir()/basil-install`).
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
        "INSIDE_EMACS",
        "CODESPACES",
        "SSH_CONNECTION",
        "SSH_TTY",
    ];
    const DROP_PREFIXES: &[&str] = &[
        "ASPECT_",
        "BASIL_",
        "BUILDKITE_",
        "CI_",
        "CIRCLE",
        "GIT_",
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
    // Not December 25th, so the default theme is `aspect` whatever the
    // clock says. A test of Christmas Day sets its own.
    env.insert("ASPECT_TEST_TODAY".into(), "06-15".into());
    // A task that keeps a history (any but `keep_history = False`) writes
    // its record to the test's own, not the user's. A test that reads the history names
    // its own after this.
    env.insert(
        "ASPECT_HISTORY_DIR".into(),
        test_history_dir().to_string_lossy().into_owned(),
    );
    // basil's `info install_base`, which a task that materializes aspects
    // writes under (`run`, `gazelle`, delivery): the test run's own, shared,
    // since those files are content-hashed and written atomically.
    env.insert(
        "BASIL_INSTALL_BASE".into(),
        run_dir()
            .join("basil-install")
            .to_string_lossy()
            .into_owned(),
    );
    if let Some(cache) = std::env::var_os("ASPECT_CLI_CACHE") {
        env.insert(
            "ASPECT_CLI_CACHE".into(),
            cache.to_string_lossy().into_owned(),
        );
    }
    env
}

/// This CLI as a command to spawn, SIGINT and SIGQUIT at their default
/// dispositions whatever the test inherited (a background job's are
/// ignored), as an interactive shell starts a command: a test of a stop or
/// a Ctrl+C reads the same however it was started.
#[allow(dead_code)]
pub fn aspect_command() -> std::process::Command {
    use std::os::unix::process::CommandExt;
    let mut cmd = std::process::Command::new(aspect_cli());
    // SAFETY: only disposition changes between fork and exec.
    unsafe {
        cmd.pre_exec(|| {
            libc::signal(libc::SIGINT, libc::SIG_DFL);
            libc::signal(libc::SIGQUIT, libc::SIG_DFL);
            Ok(())
        });
    }
    cmd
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
/// crate's own binaries, so basil is built on demand and found in the
/// profile directory that holds this test executable ([`cargo_built_basil`]),
/// the same recursive-cargo pattern `axl_runtime::test` uses.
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
        if cargo_built_basil().is_none() {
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
        let test_exe = std::env::current_exe().expect("current_exe");
        cargo_built_basil()
            .unwrap_or_else(|| {
                panic!(
                    "basil not found in the cargo profile folder above {}",
                    test_exe.display()
                )
            })
            .to_string_lossy()
            .into_owned()
    })
}

/// `basil` in the cargo profile folder that holds this test executable, if
/// built: cargo writes basil to `target/<profile>/basil`, and the test
/// executable to `<profile>/deps/` or, in cargo's newer layout,
/// `<profile>/build/<package>/<hash>/out/`. So the profile folder is the
/// parent of the nearest `deps` or `build` folder above the test executable.
#[allow(dead_code)]
fn cargo_built_basil() -> Option<std::path::PathBuf> {
    let test_exe = std::env::current_exe().ok()?;
    let basil = test_exe
        .ancestors()
        .find(|dir| dir.ends_with("deps") || dir.ends_with("build"))?
        .parent()?
        .join("basil");
    basil.is_file().then_some(basil)
}

/// The pids of every process under `pid`, its children's children too,
/// from `ps` (Linux and macOS alike); none when `ps` can't be run. A `ps`
/// that fails (a loaded machine refusing it a fork for a moment) is asked
/// again, for up to 5s.
#[allow(dead_code)]
pub fn descendants(pid: u32) -> Vec<u32> {
    // `ps` names every process's parent on Linux and macOS alike.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let table = loop {
        let got = std::process::Command::new("ps")
            .args(["-A", "-o", "pid=,ppid="])
            .output()
            .ok()
            .filter(|o| o.status.success() && !o.stdout.is_empty());
        match got {
            Some(o) => break String::from_utf8_lossy(&o.stdout).into_owned(),
            None if std::time::Instant::now() >= deadline => break String::new(),
            None => std::thread::sleep(std::time::Duration::from_millis(100)),
        }
    };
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

/// What `ps` says of `pid`'s `field` (`stat`, `command`), empty for no
/// such process.
#[allow(dead_code)]
pub fn ps(pid: i32, field: &str) -> String {
    let out = std::process::Command::new("ps")
        .args(["-o", &format!("{field}="), "-p", &pid.to_string()])
        .output()
        .expect("ps");
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

/// Whether `pid` runs `command`, not a process that took its pid since.
#[allow(dead_code)]
pub fn runs_command(pid: i32, command: &str) -> bool {
    ps(pid, "command") == command
}

/// Wait up to 10s for `pid` to read as stopped (`ps`'s state `T`).
#[allow(dead_code)]
pub fn wait_stopped(pid: i32) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !ps(pid, "stat").starts_with('T') {
        assert!(std::time::Instant::now() < deadline, "{pid} never stopped");
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

/// Kills, as the test ends however it ends, process `pid` if it still
/// runs `command` ([`runs_command`]), stopped or not.
#[allow(dead_code)]
pub struct KillIfRunning {
    pub pid: i32,
    pub command: &'static str,
}

impl Drop for KillIfRunning {
    fn drop(&mut self) {
        if runs_command(self.pid, self.command) {
            // SAFETY: a signal to a process the test's run started.
            unsafe { libc::kill(self.pid, libc::SIGKILL) };
        }
    }
}

/// Lines for a `config.axl`'s `config` body, its `BazelTrait` as `t`: a
/// feature drawing its own screen from the feed with nothing shown, as the
/// TUI's bridge does, with `output_frame`, `output_end` and `build_event`
/// hooks that print markers for [`assert_console_hooks_ran`].
#[allow(dead_code)]
pub const CONSOLE_HOOKS: &str = r#"    t.output_display = "none"
    t.output_frame.append(lambda ctx, build: print("FRAME-HOOK-RAN", build.output_feed() != None))
    t.output_end.append(lambda ctx, build: print("END-HOOK-RAN"))
    t.build_event.append(lambda ctx, event: print("BUILD-EVENT"))
"#;

/// With [`CONSOLE_HOOKS`], the console's hooks ran for a build as for
/// `aspect build`'s: an `output_frame` while the build's events were
/// drained (before the last of them), not only once it ended, and
/// `output_end` after them.
#[allow(dead_code)]
pub fn assert_console_hooks_ran(stderr: &str) {
    let first_frame = stderr.find("FRAME-HOOK-RAN True").expect(stderr);
    let last_event = stderr.rfind("BUILD-EVENT").expect(stderr);
    assert!(
        first_frame < last_event,
        "no frame while draining:\n{stderr}"
    );
    let end = stderr.find("END-HOOK-RAN").expect(stderr);
    assert!(last_event < end, "{stderr}");
}
