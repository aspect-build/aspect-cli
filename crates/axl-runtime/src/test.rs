//! Test helpers for evaluating AXL Starlark snippets.
//!
//! Single fluent entry point: `eval(code)` returns an `EvalBuilder` with four
//! terminals depending on what the test wants back:
//!
//! - `.check()` — parse + run, return `Ok(())` or the eval error.
//! - `.repr()` — run, return `to_repr()` of the module's last expression value.
//! - `.with_value(sym, f)` — run, look up `sym`, call `f` with its `Value`.
//! - `.run_task(idx)` — discover tasks via `MultiPhaseEval`, execute task `idx`.
//!
//! `.with_loader()` opts into a real `AxlLoader` so `load("@std//...")` works.
//! `.with_module(name, files)` gives `run_task`, and `repr` together with
//! `.with_loader()`, a dependency module to `load("@<name>//...")` from. A
//! loaded file is frozen, as in the CLI, while the snippet's own module never is.
//!
//! gRPC handlers are bare `FrozenValue`s on the loader's heaps (see
//! `crate::engine::frozen_handler`), and one can still be running on a blocking
//! thread after the snippet returns. So `repr` and `run_task` declare their
//! loader before their tokio runtime: the runtime drops first, which waits for
//! that thread, and only then does the loader.
//!
//! Macros at the crate root cover the two most common one-liners:
//! `axl_eval!(c)` (= `eval(c).with_loader().repr()`) and
//! `axl_check!(c)` (= `eval(c).check()`). A third,
//! `assert_passes_in_own_process!()`, is the first line of a test that
//! changes what is process-wide ([`in_own_process`]).
//!
//! For tests that spawn and signal children: [`default_sigint`] before the
//! spawn, [`wait_for_file`] for a child to say it is ready, and
//! [`KillOnDrop`] for a child the test may stop (SIGSTOP) and must not leave
//! behind. Tests that hand a run over to a program take [`hand_over_lock`].

use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use anyhow::anyhow;
use starlark::environment::Module;
use starlark::eval::Evaluator;
use starlark::syntax::AstModule;
use starlark::values::Value;
use tokio::runtime::Runtime;

use crate::color::StreamColor;
use crate::engine::arguments::Arguments;
use crate::engine::cancellation::Signals;
use crate::engine::history::{History, Retention};
use crate::engine::store::Env;
use crate::eval::api::{dialect, get_globals};
use crate::eval::{Loader, ModuleEnv, MultiPhaseEval, PhaseFailures};
use crate::module::{Mod, UseKind};

/// Turn whatever a tolerant phase came back with into the test's error.
///
/// The phases are deliberately tolerant for the CLI's sake; a test snippet
/// that does not load has nothing left to assert, so here it is fatal. A
/// snippet that failed would fail its test either way — `run_task` would hit
/// "task index out of range" on the empty task map — but with the load error
/// in hand rather than that one, the test says what actually went wrong.
///
/// `ended` is raised ahead of the recorded files: it is the error the phase
/// stopped on, and it reaches the caller with its `TaskExit` still at the
/// root of the chain, which is what the exit tests assert against.
fn raise_first(failures: PhaseFailures) -> anyhow::Result<()> {
    if let Some(error) = failures.ended {
        return Err(anyhow::Error::from(error));
    }
    match failures.files.into_iter().next() {
        Some(failure) => Err(anyhow::Error::from(failure.error)),
        None => Ok(()),
    }
}

/// Put SIGINT back to its default disposition for this test process, once.
///
/// The binary installs a SIGINT handler, so every child it spawns starts with
/// SIGINT at its default. A test process installs none and passes on what it
/// inherited: under `cargo test &` that is "ignored", which a `sleep` keeps
/// and a shell cannot undo (it silently skips `trap ... INT` for a signal
/// ignored on entry), so every test that interrupts a child fails or hangs.
///
/// [`eval`] and the `engine::children` tests' runtime helper call it. A test
/// that spawns a child some other way and then signals it must call it
/// before the spawn.
#[cfg(unix)]
pub(crate) fn default_sigint() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        use nix::sys::signal::{SigHandler, Signal, signal};
        // SAFETY: installs the default disposition, no handler code runs.
        unsafe { signal(Signal::SIGINT, SigHandler::SigDfl) }.expect("reset SIGINT");
    });
}

#[cfg(not(unix))]
pub(crate) fn default_sigint() {}

/// A child of this process, taken right after its spawn, which a test may
/// stop with SIGSTOP as job control would ([`KillOnDrop::stop`]). It is
/// SIGKILLed on drop unless the test reaped it ([`KillOnDrop::mark_reaped`]),
/// so a failing test leaves nothing behind, stopped or not.
#[cfg(unix)]
pub(crate) struct KillOnDrop(Option<u32>);

#[cfg(unix)]
impl KillOnDrop {
    /// Take `pid`, a child of this process not yet reaped.
    pub(crate) fn new(pid: u32) -> KillOnDrop {
        KillOnDrop(Some(pid))
    }

    /// SIGSTOP the child and wait until it has stopped, taking the stop's
    /// report.
    pub(crate) fn stop(&self) {
        let pid = self.0.expect("a child not yet reaped") as libc::pid_t;
        // SAFETY: a signal to, and a wait on, this process's own child.
        unsafe {
            assert_eq!(libc::kill(pid, libc::SIGSTOP), 0, "SIGSTOP the child");
            let mut status = 0;
            assert_eq!(libc::waitpid(pid, &mut status, libc::WUNTRACED), pid);
            assert!(libc::WIFSTOPPED(status), "the child stopped: {status:#x}");
        }
    }

    /// The test reaped the child: its pid may be another process's now.
    pub(crate) fn mark_reaped(mut self) {
        self.0 = None;
    }
}

#[cfg(unix)]
impl Drop for KillOnDrop {
    fn drop(&mut self) {
        if let Some(pid) = self.0 {
            // SAFETY: a signal to this process's own child, not yet reaped.
            unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
        }
    }
}

/// Held by a test for as long as it changes the one hand-over state
/// (`engine::std::bridge`'s `HAND_OVER`), which every test in this binary
/// shares, as tests run in parallel.
pub(crate) fn hand_over_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock().unwrap_or_else(|p| p.into_inner())
}

/// Wait up to ten seconds for `path` to exist, which a child writes once
/// it is ready (its traps set).
pub(crate) fn wait_for_file(path: &std::path::Path) {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while !path.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "{} was never written",
            path.display()
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// The environment variable set in the process [`in_own_process`] runs a
/// test in.
const OWN_PROCESS_VAR: &str = "AXL_RUNTIME_TEST_OWN_PROCESS";

/// Whether this is the process of its own that a test runs in, for a test
/// that changes what is process-wide (the working directory, a signal's
/// disposition or mask, the screen `term` holds, fds 1 and 2, a forced
/// exit), so the tests running beside it see none of it. Tests call it
/// through `assert_passes_in_own_process!()`, which derives `path`.
///
/// In that process, true, and the test goes on. In the test run's process,
/// the test at `path` (`<crate>::<module>::<test>`; libtest names it
/// without the crate) is run again alone in a new one, this test binary
/// with `--exact`, and false once it passed there; if it did not, this
/// panics with the new process's output. It ran with `--nocapture`, so
/// what the test wrote before a crash is in that output too, which is also
/// why the check is for `. 1 passed;`: libtest writes the rest of its
/// summary line in separate writes, which the test's own output may split.
pub(crate) fn in_own_process(path: &str) -> bool {
    if std::env::var_os(OWN_PROCESS_VAR).is_some() {
        return true;
    }
    let test = path
        .split_once("::")
        .expect("a path that starts with its crate")
        .1;
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test, "--nocapture", "--test-threads=1"])
        .env(OWN_PROCESS_VAR, "1")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success() && stdout.contains(". 1 passed;"),
        "{test} in a process of its own: {}\n{stdout}\n--- stderr ---\n{}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
    false
}

/// Panics unless this is a test's own process ([`in_own_process`]), for
/// code no test may run beside others: `exec()` past its refusals, which
/// releases the screen `term` holds, which may be another test's, and
/// while it tries the program resets signal dispositions and changes this
/// process's working directory to the command's.
#[cfg(unix)]
pub(crate) fn assert_in_own_process() {
    assert!(
        std::env::var_os(OWN_PROCESS_VAR).is_some(),
        "a test that execs runs in a process of its own (`assert_passes_in_own_process!`)"
    );
}

pub fn eval(code: &str) -> EvalBuilder {
    crate::trace::telemetry_tests::install_interest_floor();
    default_sigint();
    EvalBuilder {
        code: code.to_string(),
        with_loader: false,
        with_fake_bazel: false,
        features: vec![],
        config: None,
        string_list_args: vec![],
        signals: None,
        exporting: false,
        history: None,
        host_env: None,
        modules: vec![],
    }
}

pub struct EvalBuilder {
    code: String,
    with_loader: bool,
    with_fake_bazel: bool,
    features: Vec<String>,
    config: Option<String>,
    string_list_args: Vec<(String, Vec<String>)>,
    signals: Option<Arc<Signals>>,
    exporting: bool,
    history: Option<PathBuf>,
    /// Dependency modules for [`EvalBuilder::run_task`]: name and
    /// `(subpath, contents)` files.
    modules: Vec<(String, Vec<(String, String)>)>,
    host_env: Option<(
        StreamColor,
        bool,
        bool,
        bool,
        Result<Option<crate::diag::Verbose>, String>,
        Arc<crate::theme::Inputs>,
    )>,
}

impl EvalBuilder {
    /// Wire up `AxlLoader` so `load("@std//...")` resolves. CARGO_MANIFEST_DIR
    /// is used as the synthetic repo root.
    pub fn with_loader(mut self) -> Self {
        self.with_loader = true;
        self
    }

    /// Register the snippet's `feature(...)` exports named in `symbols`, as a
    /// `use_feature` in MODULE.aspect would, and run Phase 2 and Phase 3 in
    /// [`EvalBuilder::run_task`] with empty feature `Arguments`, so those
    /// implementations execute before the task does.
    pub fn with_features(mut self, symbols: &[&str]) -> Self {
        self.features = symbols.iter().map(|s| s.to_string()).collect();
        self
    }

    /// Evaluate `code` as the project's `config.axl` (it must define
    /// `config(ctx)`) in Phase 2 of [`EvalBuilder::run_task`], which then also
    /// runs Phase 3.
    pub fn with_config(mut self, code: &str) -> Self {
        self.config = Some(code.to_string());
        self
    }

    /// Install the basil fake-bazel binary as `BAZEL_REAL` before running.
    /// Use on any builder whose snippet calls `ctx.bazel.build` so the
    /// runtime spawns basil instead of shelling out to a real `bazel`.
    /// Idempotent across tests; see `install_basil` for details.
    pub fn with_fake_bazel(mut self) -> Self {
        self.with_fake_bazel = true;
        self
    }

    /// Run as if OTLP exporters took every signal, so builds attach their
    /// telemetry sinks.
    pub fn with_exporting(mut self) -> Self {
        self.exporting = true;
        self
    }

    /// Keep the task invocation's history under `root`, for a test that
    /// inspects it, rather than in a directory of the run's own.
    pub fn with_history(mut self, root: PathBuf) -> Self {
        self.history = Some(root);
        self
    }

    /// Resolve the run's host in [`EvalBuilder::run_task`] from this snapshot
    /// rather than the process's own: whether stdout and stderr are terminals,
    /// and the only environment variables set. It decides color (the
    /// console's, and `std.io.stdout.color` / `std.io.stderr.color`), the
    /// theme (`ctx.std.theme`, resolved with no `HOME` and no system
    /// appearance), whether the console runs as on Buildkite or GitHub
    /// Actions, whether it runs under a coding agent, and the verbose level `ASPECT_VERBOSE` / `ASPECT_DEBUG` set.
    pub fn with_host_env(
        mut self,
        stdout_tty: bool,
        stderr_tty: bool,
        vars: &[(&str, &str)],
    ) -> Self {
        let var = |name: &str| vars.iter().find(|(k, _)| *k == name).map(|(_, v)| v.into());
        let color = StreamColor::from_snapshot(stdout_tty, stderr_tty, var);
        self.host_env = Some((
            color,
            crate::ci::buildkite_from(var),
            crate::ci::github_actions_from(var),
            crate::agent::detected(var),
            crate::diag::Verbose::from_env(var),
            Arc::new(crate::theme::Inputs::snapshot(color, var, None, || None)),
        ));
        self
    }

    /// Run the task under `signals` instead of the process-wide instance, so
    /// a test can `record` a signal (from another thread, while the task
    /// blocks) without touching the other tests.
    pub fn with_signals(mut self, signals: Arc<Signals>) -> Self {
        self.signals = Some(signals);
        self
    }

    /// Declare a dependency module `name` for [`EvalBuilder::run_task`] and
    /// [`EvalBuilder::repr`] (with [`EvalBuilder::with_loader`]), made of
    /// `files` (`(subpath, contents)`), so the snippet can
    /// `load("@<name>//<subpath>", ...)` from it.
    pub fn with_module(mut self, name: &str, files: &[(&str, &str)]) -> Self {
        let files = files
            .iter()
            .map(|(path, code)| (path.to_string(), code.to_string()))
            .collect();
        self.modules.push((name.to_string(), files));
        self
    }

    /// Parse + evaluate, discarding the resulting value.
    pub fn check(self) -> starlark::Result<()> {
        let ast = AstModule::parse("<snippet>", self.code, &dialect())?;
        let globals = get_globals().build();
        let rt = Runtime::new().map_err(|e| anyhow!("failed to create runtime: {}", e))?;
        let _g = rt.enter();
        let env_store = Env::new(
            "test".to_string(),
            PathBuf::from("/"),
            PathBuf::from("/"),
            None,
        );
        ModuleEnv::with(|env| {
            let mut eval = Evaluator::new(&env.0);
            eval.extra = Some(&env_store);
            eval.eval_module(ast, &globals).map(|_| ())
        })
    }

    /// Write the [`EvalBuilder::with_module`] files under `dir/modules`.
    fn write_modules(&self, dir: &std::path::Path) -> std::io::Result<Vec<Mod>> {
        let mut modules = vec![];
        for (name, files) in &self.modules {
            let root = dir.join("modules").join(name);
            for (subpath, code) in files {
                let path = root.join(subpath);
                std::fs::create_dir_all(path.parent().expect("a file has a parent"))?;
                std::fs::write(path, code)?;
            }
            modules.push(Mod::new(root.clone(), name.clone(), root));
        }
        Ok(modules)
    }

    /// Parse + evaluate, return `to_repr()` of the module's last value.
    pub fn repr(self) -> anyhow::Result<String> {
        let manifest_dir = manifest_dir();
        let tmp = tempfile::tempdir()?;
        let modules = self.write_modules(tmp.path())?;
        // Declared before the runtime, so it is dropped after it.
        let mut loader_slot = None;
        let rt = Runtime::new()?;
        let _g = rt.enter();
        let loader = &*loader_slot.insert(Loader::new(
            "test".to_string(),
            manifest_dir.clone(),
            manifest_dir,
            None,
            &modules,
        ));
        let ast = AstModule::parse("test", self.code, &dialect()).map_err(|e| anyhow!("{}", e))?;
        Module::with_temp_heap(|module| {
            let mut eval = Evaluator::new(&module);
            eval.extra = Some(&loader.env);
            if self.with_loader {
                eval.set_loader(loader);
            }
            let val = eval
                .eval_module(ast, &loader.globals)
                .map_err(|e| anyhow!("{}", e))?;
            Ok(val.to_repr())
        })
    }

    /// Parse + evaluate, then look up `symbol` in the module and pass its
    /// `Value` to `f`. Panics on parse/eval failure or missing symbol — this
    /// is a test helper, not a library API.
    pub fn with_value<R>(self, symbol: &str, f: impl for<'v> FnOnce(Value<'v>) -> R) -> R {
        let ast = AstModule::parse("<test>", self.code, &dialect())
            .unwrap_or_else(|e| panic!("parse error: {e}"));
        let globals = get_globals().build();
        let rt = Runtime::new().expect("failed to create runtime");
        let _g = rt.enter();
        let env_store = Env::new(
            "test".to_string(),
            PathBuf::from("/"),
            PathBuf::from("/"),
            None,
        );
        Module::with_temp_heap(|module| {
            let mut eval = Evaluator::new(&module);
            eval.extra = Some(&env_store);
            eval.eval_module(ast, &globals)
                .unwrap_or_else(|e| panic!("eval error: {e}"));
            let value = module
                .get(symbol)
                .unwrap_or_else(|| panic!("{symbol} not found in module"));
            f(value)
        })
    }

    /// Seed `ctx.args` for [`EvalBuilder::run_task`] with list-of-string values,
    /// standing in for the CLI merge this harness skips. Enough to model an
    /// `args.passthrough()` bucket the parser routed flags into.
    pub fn with_string_list_args<'a>(
        mut self,
        args: impl IntoIterator<Item = (&'a str, Vec<&'a str>)>,
    ) -> Self {
        self.string_list_args = args
            .into_iter()
            .map(|(name, values)| {
                (
                    name.to_owned(),
                    values.into_iter().map(str::to_owned).collect(),
                )
            })
            .collect();
        self
    }

    /// Drive `MultiPhaseEval` Phase 1 (discover tasks) + Phase 4 (execute).
    /// Phase 2 (configs) and Phase 3 (features) are skipped unless
    /// [`EvalBuilder::with_features`] or [`EvalBuilder::with_config`] opted in
    /// — the snippet must be self-contained. Task `idx` runs with empty
    /// `Arguments` unless [`EvalBuilder::with_string_list_args`] seeded some.
    ///
    /// Snippets that call `ctx.bazel.build` should opt in via
    /// `.with_fake_bazel()` so the runtime spawns the basil fake-bazel
    /// instead of a real `bazel`.
    pub fn run_task(self, task_index: usize) -> anyhow::Result<Option<u8>> {
        if self.with_fake_bazel {
            install_basil();
        }
        let tmp = tempfile::tempdir()?;
        let script_path = tmp.path().join("test.axl");
        std::fs::write(&script_path, &self.code)?;

        let modules = self.write_modules(tmp.path())?;
        let mut root_mod = Mod::new(
            tmp.path().to_path_buf(),
            "_root".to_string(),
            tmp.path().to_path_buf(),
        );
        for symbol in &self.features {
            root_mod.declare(
                UseKind::Feature,
                "test.axl".to_owned(),
                vec![symbol.clone()],
            )?;
        }
        // Declared before the runtime, so it is dropped after it.
        let mut loader_slot = None;

        let rt = Runtime::new()?;
        let _g = rt.enter();

        let signals = self.signals.clone().unwrap_or_else(Signals::new);
        let result = ModuleEnv::with(|env| -> anyhow::Result<Option<u8>> {
            let loader = loader_slot.insert(Loader::new(
                "test".to_string(),
                tmp.path().to_path_buf(),
                tmp.path().to_path_buf(),
                None,
                &modules,
            ));
            loader.env.signals = signals.clone();
            loader.env.config_editor = || None;
            if let Some((color, buildkite, github_actions, coding_agent, verbose, inputs)) =
                self.host_env.clone()
            {
                loader.env.stream_color = color;
                let (theme, _) =
                    crate::theme::resolve_with(&inputs, &crate::theme::AxlLayers::default());
                loader.env.theme = crate::theme::ThemeSlot::new(Arc::new(theme));
                loader.env.theme_inputs = inputs;
                loader.env.buildkite = buildkite;
                loader.env.github_actions = github_actions;
                loader.env.coding_agent = coding_agent;
                loader.env.verbose = verbose;
            }
            if self.exporting {
                loader.env.telemetry.export_everything();
            }
            let workspace = loader.env.aspect_root_dir.clone();
            loader.env.history = Arc::new(
                History::at(
                    self.history
                        .clone()
                        .unwrap_or_else(|| tmp.path().join("history")),
                    Retention::default(),
                )
                .in_workspace(&workspace, crate::project_root::is_aspect_root(&workspace)),
            );
            let mut mpe = MultiPhaseEval::new(env, loader);
            let scripts = vec![script_path];
            raise_first(mpe.eval(&scripts, &root_mod, &modules))?;
            if !self.features.is_empty() || self.config.is_some() {
                let config_path = tmp.path().join("config.axl");
                let mut configs: Vec<(&std::path::Path, &Mod)> = vec![];
                if let Some(code) = &self.config {
                    std::fs::write(&config_path, code)?;
                    configs.push((&config_path, &root_mod));
                }
                raise_first(mpe.execute_configs(&configs))?;
                mpe.execute_features_with_args(|_f, _h| Arguments::new())
                    .map_err(anyhow::Error::from)?;
            }
            let console = mpe
                .resolve_console(task_index, "_test", |_f, _h| Arguments::new())
                .map_err(anyhow::Error::from)?;
            let exit = mpe
                .execute_tasks_with_args(
                    task_index,
                    "_test".to_string(),
                    false,
                    None,
                    None,
                    crate::eval::TimingMode::default(),
                    console,
                    |_t, heap| {
                        let args = Arguments::new();
                        for (name, values) in &self.string_list_args {
                            args.insert(
                                name.clone(),
                                heap.alloc(starlark::values::list::AllocList(
                                    values.iter().map(String::as_str),
                                )),
                            );
                        }
                        args
                    },
                )
                .map_err(anyhow::Error::from)?;
            Ok(exit)
        });
        // As `main` does: cleanup left running is stopped, and children
        // still stopping on the runtime finish before it is dropped. Unlike
        // `main`, no `finish_forwarders`: the forwarders are the process's,
        // shared by the tests running beside this one.
        rt.block_on(crate::engine::wind_down(&signals, Duration::from_secs(5)));
        result
    }
}

/// This crate's directory, read from the environment when the test runs: cargo
/// sets `CARGO_MANIFEST_DIR` for test binaries, and a Bazel-run test falls back
/// to its working directory. Never `env!`, which would embed the build path in
/// the binary.
fn manifest_dir() -> PathBuf {
    std::env::var_os("CARGO_MANIFEST_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::current_dir().expect("current_dir"))
}

/// How long `basil_bin`'s one-time `cargo build -p basil` may take: long
/// enough for a cold build on a loaded machine.
const BASIL_BUILD_TIMEOUT: Duration = Duration::from_secs(20 * 60);

/// Locate the `basil` binary (the fake `bazel` used by tests that exercise
/// `ctx.bazel.build`).
///
/// Two paths covered:
///   - **Bazel**: `BASIL_BIN` is set by the `rust_test` rule's `env`
///     attribute via `$(rootpath //crates/basil)`. The path is relative to
///     the runfiles root, which is the cwd of a Bazel-run test, so
///     `canonicalize()` resolves it to an absolute path that `Command::new`
///     can spawn.
///   - **Cargo**: `cargo test -p axl-runtime` doesn't build sibling
///     workspace binaries, so we shell out once to `cargo build -p basil`
///     and take `<profile>/basil` from the cargo profile folder that holds
///     our own test exe, in `<profile>/deps/` or, in cargo's newer layout,
///     `<profile>/build/<package>/<hash>/out/`. Same recursive-cargo pattern
///     that `assert_cmd`/`escargot` use: by the time test binaries are
///     running, the parent cargo's build lock is released, so the inner
///     `cargo build` succeeds.
///
/// The outcome is cached, a failure too: every test that needs basil panics
/// with the same message, and a build that failed or wedged is never run
/// again by the next thread waiting on it.
pub fn basil_bin() -> &'static str {
    static BIN: OnceLock<Result<String, String>> = OnceLock::new();
    match BIN.get_or_init(find_basil) {
        Ok(path) => path,
        Err(why) => panic!("{why}"),
    }
}

/// [`basil_bin`]'s lookup, and under Cargo its one `cargo build -p basil`.
fn find_basil() -> Result<String, String> {
    if let Ok(p) = std::env::var("BASIL_BIN") {
        return std::fs::canonicalize(&p)
            .map(|path| path.to_string_lossy().into_owned())
            .map_err(|e| format!("BASIL_BIN={p:?} not found: {e}"));
    }

    // CARGO and CARGO_MANIFEST_DIR are set by cargo for test binaries.
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_string());
    let manifest_dir = manifest_dir();
    let workspace_root = manifest_dir
        .parent()
        .and_then(|p| p.parent())
        .ok_or("no workspace root above crates/axl-runtime")?
        .to_path_buf();
    // Cargo sets these for this test binary. Cargo reruns a build script
    // that watches them (`ring`'s) when they change, so inheriting them
    // would rebuild basil here, then again on the next `cargo build`.
    let package_vars = std::env::vars().map(|(k, _)| k).filter(|k| {
        k.starts_with("CARGO_PKG_")
            || matches!(
                k.as_str(),
                "CARGO_MANIFEST_DIR"
                    | "CARGO_MANIFEST_PATH"
                    | "CARGO_CRATE_NAME"
                    | "CARGO_BIN_NAME"
                    | "CARGO_PRIMARY_PACKAGE"
                    | "CARGO_TARGET_TMPDIR"
                    | "CARGO_RUSTC_CURRENT_DIR"
                    | "OUT_DIR"
            )
    });
    let mut build = std::process::Command::new(&cargo);
    for k in package_vars {
        build.env_remove(k);
    }
    // Its own bound, so a build that wedges fails here, named, rather than
    // in whichever hang bound is waiting on it.
    let mut child = build
        .args(["build", "--quiet", "-p", "basil"])
        .current_dir(&workspace_root)
        .spawn()
        .map_err(|e| format!("failed to invoke cargo to build basil: {e}"))?;
    let deadline = std::time::Instant::now() + BASIL_BUILD_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {}
            Err(e) => return Err(format!("waiting on `cargo build -p basil`: {e}")),
        }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!(
                "`cargo build -p basil` for the fake-Bazel tests took over {BASIL_BUILD_TIMEOUT:?}"
            ));
        }
        std::thread::sleep(Duration::from_millis(200));
    };
    if !status.success() {
        return Err(format!("cargo build -p basil failed (status: {status})"));
    }

    let test_exe = std::env::current_exe().map_err(|e| format!("current_exe: {e}"))?;
    let path = test_exe
        .ancestors()
        .find(|dir| dir.ends_with("deps") || dir.ends_with("build"))
        .and_then(|dir| dir.parent())
        .map(|profile| profile.join("basil"))
        .filter(|basil| basil.is_file())
        .ok_or_else(|| {
            format!(
                "basil not found in the cargo profile folder above {} after `cargo build -p basil`",
                test_exe.display()
            )
        })?;
    Ok(path.to_string_lossy().into_owned())
}

/// Point axl-runtime at basil. Idempotent and safe under parallel test
/// execution: every test sets the same value, so there is nothing to race
/// over (no PATH_LOCK needed).
///
/// Per-scenario timing (e.g. the post-open pause that lets a late AXL
/// subscriber land its `.subscribe()` call before basil writes) lives in
/// basil's `scenario()` table, not here.
pub fn install_basil() {
    // SAFETY: process-wide env mutation. All callers in this test binary
    // converge on the same value, so concurrent writes are no-ops.
    unsafe {
        std::env::set_var("BAZEL_REAL", basil_bin());
    }
}

/// Run `f` on a worker thread; return `Some(result)` if it finished within
/// `timeout`, `None` if it didn't. Used to fail-fast on regression tests that
/// exercise potential hangs.
///
/// On timeout the worker thread keeps running (Rust cannot cancel one), so a
/// `None` leaves whatever `f` was doing in flight. A caller whose `f` depends on
/// process-wide state (an env var, a helper process) must leave that state in
/// place on timeout rather than tear it down: the still-running worker is now
/// the only thing observing it, and pulling it out from under that worker turns
/// one timeout into a run of unrelated failures. See
/// `build::tests::DaemonStandIn::leak`.
///
/// Before the clock starts, the fake Bazel most callers run is found (under
/// Cargo, built, once per test binary): a first `cargo build -p basil` can
/// take minutes on a loaded machine, and is no part of what a hang bound
/// measures.
pub fn with_timeout<F, R>(timeout: Duration, f: F) -> Option<R>
where
    F: FnOnce() -> R + Send + 'static,
    R: Send + 'static,
{
    basil_bin();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(f());
    });
    rx.recv_timeout(timeout).ok()
}
