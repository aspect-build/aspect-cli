mod builtins;
mod cli_metrics;
mod cmd;
mod console_exporter;
mod crash_handler;
mod credential_helper;
mod helpers;
mod otlp_http;
mod trace;
mod trace_buffer;

/// Use mimalloc rather than the platform allocator.
///
/// The Linux release binaries are static-musl, whose mallocng is markedly
/// slower than mimalloc under the allocation patterns this CLI produces —
/// parsing tens of thousands of build events, and building large Starlark
/// heaps — and takes a single global lock across every thread. mimalloc keeps
/// per-thread free lists, so the BES/sink/probe threads stop contending with
/// the Starlark thread on every allocation.
///
/// Built in mimalloc's secure mode (`MI_SECURE=4`): guard pages around
/// metadata, encoded free lists, randomized placement, and double-free
/// detection. That restores a property the platform allocator gave us for free
/// — musl's mallocng validates a check byte on every allocation, so heap
/// corruption aborted the process by itself, whereas a default mimalloc build
/// performs no equivalent check and would let the same corruption pass
/// silently. Costs roughly 7% on an allocation-heavy workload, with no change
/// in binary size. See [`install_allocator_error_handler`], which makes any
/// detection fatal rather than merely reported.
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

/// Abort the process when mimalloc detects heap corruption.
///
/// mimalloc's built-in handling is not sufficient on its own. It aborts only
/// on `EFAULT` (corrupted metadata, corrupted thread-free list, and — in
/// secure mode — a detected buffer overflow), while a double free
/// (`EAGAIN`) or a free of an invalid pointer (`EINVAL`) is reported and then
/// execution *continues*. Continuing on a corrupted heap is what makes this
/// class of bug so hard to trace: the eventual crash lands somewhere
/// unrelated, long after the write that caused it.
///
/// Registering our own handler makes every corruption code fatal at the point
/// of detection. The resulting SIGABRT is caught by the crash handler, which
/// prints the signal and a resolvable address.
///
/// Note that detection is separately silent unless `show_errors` is on, so the
/// message explaining *what* was detected only appears when the process was
/// launched with `MIMALLOC_SHOW_ERRORS=1`. The abort happens either way.
fn install_allocator_error_handler() {
    /// Codes that indicate heap corruption rather than a benign condition
    /// (`ENOMEM`/`EOVERFLOW` are allocation failures, not corruption).
    extern "C" fn on_error(code: std::ffi::c_int, _arg: *mut std::ffi::c_void) {
        if matches!(code, libc::EFAULT | libc::EAGAIN | libc::EINVAL) {
            std::process::abort();
        }
    }
    // SAFETY: registering a global error callback; the callback only aborts.
    unsafe { libmimalloc_sys::mi_register_error(Some(on_error), std::ptr::null_mut()) };
}

use axl_runtime::{TaskExit, errln, outln};
use std::path::Path;
use std::process::ExitCode;
use std::time::Duration;

use aspect_telemetry::{
    cargo_pkg_display_version, cargo_pkg_short_version, do_not_track, send_telemetry,
};
use axl_runtime::eval::{AxlFileFailure, AxlFileRole, Loader, ModuleEnv, MultiPhaseEval};
use axl_runtime::module::{AXL_ROOT_MODULE_NAME, Mod};
use axl_runtime::module::{DiskStore, ModEvaluator};
use axl_runtime::{SignalKind, SignalOrigin, Signals};
use tokio::task::spawn_blocking;
use tracing::info_span;

use axl_runtime::startup::{StepTimer, step, step_async, time};

use crate::cmd::Cmd;
use crate::helpers::{find_user_config, get_default_axl_search_paths, search_sources};
use axl_runtime::project_root::{find_aspect_root, find_bazel_root, find_git_root};

// Must use a multi thread runtime with at least 3 threads for following reasons;
//
// Main thread (1) which drives the async runtime and all the other machinery shall
// not be starved of cpu time to perform async tasks, its sole purpose is to
// execute Rust code that drives the async runtime.
//
// Starlark thread (2) for command execution that is spawned via spawn_blocking will allow Starlark
// code run on a blocking thread pool separate from the threads that drive the async work.
//
// On the other hand, all the other async tasks, including those spawned by Starlark
// async machinery get to run on any of these worker threads (3+) until they are ready.
//
// As a special exception the build event machinery and build event sinks get
// their own threads (3+) to react to IO streams in a timely manner.
//
// TODO: create a diagram of how all this ties together.
#[tokio::main(flavor = "multi_thread", worker_threads = 3)]
async fn run() -> Result<ExitCode, anyhow::Error> {
    // Watch for Ctrl+C / SIGTERM before anything else can spawn a child.
    // A signal cancels the run's root cancellation token: every child the
    // runtime spawned starts its stop sequence, and the AXL task ends at its
    // next blocking call with its post-task hooks, defers and bookend intact
    // (`axl_runtime::engine::cancellation`). The task only ever sees a token;
    // this task owns the escalation that keeps aspect-cli killable.
    install_signal_watcher();

    if !do_not_track() {
        spawn_telemetry();
    }

    let mut _tracing = time("tracing", trace::init);
    // Debug lines from config.axl and other start-up AXL print before the
    // console resolves the level; an invalid value fails there.
    if let Ok(Some(level)) = axl_runtime::diag::Verbose::from_env(|name| std::env::var_os(name)) {
        axl_runtime::diag::set_verbose(level);
    }
    let _root = info_span!(
        "root",
        version = cargo_pkg_short_version(),
        pid = std::process::id(),
        startup_ms = tracing::field::Empty,
    )
    .entered();

    // A directory removed under the shell — a released `aspect worktree` slot,
    // most often — is otherwise reported as a bare "No such file or directory".
    let current_work_dir = std::env::current_dir().map_err(|err| {
        if err.kind() == std::io::ErrorKind::NotFound {
            anyhow::Error::from(err).context(
                "the current directory no longer exists — if it was a worktree that was released, \
                 `cd` back into the clone",
            )
        } else {
            anyhow::Error::from(err)
        }
    })?;
    // `Env` requires both roots; cwd is the last-resort fallback when no
    // marker file exists anywhere up the tree.
    let (aspect_root, bazel_root, git_root) = step("roots", || {
        (
            find_aspect_root(&current_work_dir).unwrap_or_else(|| current_work_dir.clone()),
            find_bazel_root(&current_work_dir).unwrap_or_else(|| current_work_dir.clone()),
            find_git_root(&current_work_dir),
        )
    });

    let disk_store = DiskStore::new(aspect_root.clone());
    let mode = ModEvaluator::new(aspect_root.clone());

    let root_mod = step("root_module", || {
        mode.evaluate(AXL_ROOT_MODULE_NAME.to_string(), aspect_root.clone())
    })?;
    let builtins = step("builtins", || {
        builtins::expand_builtins(aspect_root.clone(), disk_store.builtins_path())
    })?;
    let module_roots = step_async("store", disk_store.expand_store(&root_mod, builtins)).await?;

    let modules = step("modules", || -> Result<Vec<Mod>, anyhow::Error> {
        let mut modules: Vec<Mod> = vec![];
        for (name, root) in module_roots {
            let r#mod = mode.evaluate(name, root)?;
            axl_runtime::trace!("module @{} at {:?}", r#mod.name, r#mod.root);
            modules.push(r#mod)
        }
        Ok(modules)
    })?;

    let search_paths = get_default_axl_search_paths(&current_work_dir, &aspect_root);
    let (scripts, configs) = step_async("sources", search_sources(&search_paths)).await?;

    // User-global overrides run last among configs, scoped to their own
    // module so loads resolve within ~/.aspect. Skipped when the aspect
    // root is the home dir itself — the file is already in `configs`.
    let user_config = step_async("user_config", find_user_config(dirs::home_dir().as_deref()))
        .await
        .filter(|path| !configs.contains(path))
        .map(|path| {
            let dir = path
                .parent()
                .expect("config path has a parent")
                .to_path_buf();
            (path, Mod::user_config_scope(dir))
        });

    // `_root` is entered on this thread; spawn_blocking moves work to a
    // different thread where the span stack is empty. Capture the span and
    // re-enter it on the worker so the phase spans nest under `root`.
    let parent_span = tracing::Span::current();
    let out = spawn_blocking(move || -> Result<ExitCode, anyhow::Error> {
        let _enter = parent_span.enter();
        let root_span = &parent_span;
        let cli_version = cargo_pkg_short_version();

        ModuleEnv::with(|env| -> Result<ExitCode, anyhow::Error> {
            // Never dropped: freeing every loaded file's frozen heap costs ~9ms
            // per command. They hold only what module-level code built, which
            // has no `ctx` and so owns no file or child; process exit releases
            // them. The task heap, which can, is still dropped.
            let loader = std::mem::ManuallyDrop::new(Loader::new(
                cli_version.clone(),
                aspect_root.clone(),
                bazel_root.clone(),
                git_root.clone(),
                &modules,
            ));
            let mut mpe = MultiPhaseEval::new(env, &loader);

            // What the two phases could not load, and what that costs the
            // command the user typed — see `Unloadable` for the policy it
            // implements. Past the degraded-run decision below there is
            // nothing left unreported, so the raises after it are ordinary.
            let mut unloadable = Unloadable::default();

            // Phase 1: discover tasks and features.
            let phase1 = time("discover", || mpe.eval(&scripts, &root_mod, &modules));
            unloadable.scripts = phase1.files;
            if let Some(error) = phase1.ended {
                return Err(unloadable.reporting(error.into()));
            }

            // Phase 2: run config files.
            let config_entries: Vec<(&Path, &Mod)> = configs
                .iter()
                .map(|path| (path.as_path(), &root_mod))
                .chain(
                    user_config
                        .iter()
                        .map(|(path, r#mod)| (path.as_path(), r#mod)),
                )
                .collect();
            let phase2 = time("configs", || mpe.execute_configs(&config_entries));
            unloadable.configs = phase2.files;
            if let Some(error) = phase2.ended {
                return Err(unloadable
                    .reporting(anyhow::Error::from(error))
                    .context(ConfigError));
            }

            // Build the CLI surface from current eval state.
            let cmd = Cmd {
                tasks: mpe.tasks(),
                features: mpe.features(),
                aspect_root: &aspect_root,
                modules: &modules,
            };
            // A name conflict or a reserved name is judged here, on the
            // finished surface, so it is one of the raise paths that has to
            // report what did not load on its way out.
            let cli_step = StepTimer::start("cli");
            let argv: Vec<std::ffi::OsString> = std::env::args_os().collect();
            let typed_internal = typed_internal_command(&argv);
            let opening = unloadable.is_empty() && opens_shell(&argv);
            let mut root_cmd = cmd
                .build_with(&cli_version, opening)
                .map_err(|err| unloadable.reporting(err.into()))?;
            // Finalize the surface (this is what injects `--help`) so routing
            // sees every flag Clap knows, then let the selected task collect the
            // flags Clap would reject — see `Cmd::route_unrecognized_flags`.
            // Nothing to route means argv comes back verbatim, so a task that
            // forwards nothing still gets Clap's parse error.
            root_cmd.build();
            let mut cmd_for_help = root_cmd.clone();
            let mut argv = argv;
            if opening {
                argv.push(SHELL_COMMAND.into());
            }
            if let Some(name) = typed_internal {
                // The internal tasks are the CLI's to run, not a user's to
                // name.
                errln!(
                    "error: unrecognized subcommand '{name}'\n\nFor more information, try '--help'."
                );
                return Ok(ExitCode::from(2));
            }
            let argv = cmd.route_unrecognized_flags(&root_cmd, argv);

            let parsed = root_cmd.try_get_matches_from_mut(argv);
            cli_step.finish();
            let matches = match parsed {
                Ok(m) => m,
                Err(err) => {
                    // `--help`, `--version` and a bare `aspect` all land here:
                    // Clap renders them itself rather than failing, and none
                    // needs a task definition, so they still run degraded.
                    if is_display_only(&err) {
                        unloadable.warn();
                        err.print().ok();
                        return Ok(ExitCode::from(err.exit_code() as u8));
                    }
                    // Any other parse error was judged against a surface built
                    // from a workspace that did not fully load, so the command
                    // the user typed may be one of the tasks that went missing.
                    // The load failure explains that; Clap's does not.
                    if let Some(err) = unloadable.into_error() {
                        return Err(err);
                    }
                    err.print().ok();
                    return Ok(ExitCode::from(err.exit_code() as u8));
                }
            };

            // Everything past here either reports the CLI's own surface or
            // dispatches a task; see `Unloadable` for which may run degraded.
            if !unloadable.is_empty() {
                if runs_without_tasks(matches.subcommand_name()) {
                    unloadable.warn();
                } else if let Some(err) = unloadable.into_error() {
                    return Err(err);
                }
            }

            match matches.subcommand_name() {
                Some(cmd::VERSION_COMMAND) => {
                    outln!("{}", cargo_pkg_display_version());
                    return Ok(ExitCode::SUCCESS);
                }
                Some(cmd::HELP_COMMAND) => {
                    cmd_for_help.print_help()?;
                    return Ok(ExitCode::SUCCESS);
                }
                Some(cmd::DESCRIBE_COMMAND) => {
                    let task = matches
                        .subcommand_matches(cmd::DESCRIBE_COMMAND)
                        .and_then(|m| m.get_one::<String>("task"))
                        .map(String::as_str);
                    return Ok(cmd.print_describe(&cli_version, task));
                }
                Some(cmd::FEATURE_COMMAND) => {
                    let name = matches
                        .subcommand_matches(cmd::FEATURE_COMMAND)
                        .and_then(|m| m.get_one::<String>("name"))
                        .map(String::as_str);
                    return Ok(cmd.print_feature_help(&cli_version, name));
                }
                _ => {}
            }

            if let Err(err) = cmd.feature_flag_conflict(&mut cmd_for_help, &matches) {
                err.print().ok();
                return Ok(ExitCode::from(err.exit_code() as u8));
            }
            let dispatch = step("dispatch", || cmd.dispatch(matches))?;

            // The task's command line for its record, as typed, the flags a
            // run started again added kept out of it.
            let argv: Vec<String> = std::env::args_os()
                .map(|a| a.to_string_lossy().into_owned())
                .collect();
            let argv = match RERUN.get().cloned().flatten() {
                Some((of, added)) => {
                    let own = dispatch
                        .task_uuid
                        .as_deref()
                        .map(|id| format!("--task:id={id}"));
                    let added: Vec<String> = added
                        .into_iter()
                        .filter(|f| RERUN_FLAGS.contains(&f.as_str()) || Some(f) == own.as_ref())
                        .collect();
                    let (argv, added) =
                        axl_runtime::engine::task_record::without_added(&argv, &added);
                    mpe.set_task_rerun(of, added);
                    argv
                }
                None => argv,
            };
            mpe.set_task_command_line(
                argv,
                cmd.secret_flags(dispatch.task_id),
                cmd.value_short_flags(dispatch.task_id),
            );

            // A run started again whose browser was gone before it began:
            // nothing would watch it, so nothing of it runs (no feature, no
            // Bazel), its record ended as a stop would end it.
            #[cfg(unix)]
            if BROWSER_GONE_AT_START.load(std::sync::atomic::Ordering::SeqCst) {
                mpe.record_unstarted(
                    dispatch.task_id,
                    dispatch.task_name.clone(),
                    dispatch.task_uuid.clone(),
                )
                .map_err(anyhow::Error::from)?;
                errln!(
                    "aspect-cli: the History screen that started this run is gone; not running it"
                );
                return Ok(ExitCode::from(130));
            }

            // Resolve the `Console` feature's templates before anything is
            // printed, so they frame the whole run. Templates it cannot use
            // are a config error.
            let console = mpe
                .resolve_console(dispatch.task_id, &dispatch.task_name, |f, h| {
                    dispatch.feature_args(f, h)
                })
                .map_err(|e| anyhow::Error::from(e).context(ConfigError))?;

            // Print the "Running <task>" header before feature
            // implementations run so any diagnostic output from feature
            // initialization (auth WARNINGs, tip blocks, etc.) is
            // framed by the header.
            mpe.print_running_task_header(
                &console,
                dispatch.task_id,
                &dispatch.task_name,
                dispatch.task_name_meaningful,
            )
            .map_err(anyhow::Error::from)?;

            let internal_task = cmd.tasks[dispatch.task_id].internal();
            // Phase 3: run enabled feature impls; none around an internal
            // task (the shell), whose screen is all it shows.
            if !internal_task {
                time("features", || {
                    mpe.execute_features_with_args(|f, h| dispatch.feature_args(f, h))
                })
                .map_err(anyhow::Error::from)?;
            }

            // Phase 3.5: install exporters from any registered via
            // `ctx.telemetry.exporters.add(...)`. Replays buffered spans
            // and logs to them before phase 4 starts emitting task traces.
            // No-op (and disables further OTel work for the rest of the run)
            // if no exporter was registered.
            // None for an internal task: the shell's runs are its children's
            // to report.
            let mut exporters = mpe.drain_exporters();
            if internal_task {
                exporters.clear();
            }
            // These tasks' stdout carries a protocol payload another program
            // parses, so a configured stdout telemetry sink would interleave
            // with it and corrupt it. Redirect such sinks to stderr for them;
            // every other configuration is untouched.
            if let Some(owner) = stdout_protocol_owner(&dispatch.task_kind) {
                use axl_runtime::engine::telemetry::{ExporterSpec, FileDestination};
                for spec in &mut exporters {
                    if let ExporterSpec::File(file) = spec {
                        if file.destination == FileDestination::Stdout {
                            errln!(
                                "warning: a stdout telemetry exporter is configured, but \
                                 {owner} — redirecting it to stderr."
                            );
                            file.destination = FileDestination::Stderr;
                        }
                    }
                }
            }
            step("exporters", || trace::install_late_exporters(exporters))?;

            report_startup(root_span, &dispatch.task_kind);

            // Phase 4: execute the selected task.
            let task_start = std::time::Instant::now();
            let exit = mpe.execute_tasks_with_args(
                dispatch.task_id,
                dispatch.task_name.clone(),
                dispatch.task_name_meaningful,
                dispatch.task_friendly_name.clone(),
                dispatch.task_uuid.clone(),
                dispatch.timing,
                console,
                |t, h| dispatch.task_args(t, h),
            );
            cli_metrics::record_task(
                &dispatch.task_kind,
                cli_metrics::task_exit_code(&exit),
                task_start.elapsed(),
            );
            let exit = exit.map_err(anyhow::Error::from)?;

            mpe.finish();
            Ok(ExitCode::from(exit.unwrap_or(0)))
        })
    });

    let result = match out.await {
        Ok(result) => result,
        Err(err) => {
            axl_runtime::engine::release_terminal();
            panic!("{:?}", err)
        }
    };
    // A full-screen feature that did not give the terminal back.
    axl_runtime::engine::release_terminal();
    // What children's pipes still carry (a grandchild holding one), passed on.
    axl_runtime::engine::finish_forwarders();
    // Children bound to the root may still be stopping (a terminated process
    // in its grace, a bazel client finishing its cancel). Give them the exit
    // window before the process goes away; past it, say so and leave.
    if !Signals::global().drain(exit_drain()).await {
        errln!(
            "aspect-cli: some child processes were still stopping after {}s",
            exit_drain().as_secs()
        );
    }
    drop(_root);
    drop(_tracing);
    result
}

/// Send the usage report from a detached thread with its own runtime, so
/// the process never waits for it.
///
/// Building the HTTP client loads the platform's root certificates, tens of
/// milliseconds of synchronous work that would hold a worker of the main
/// runtime, and that runtime's shutdown waits for its workers. A report
/// still in flight when the command ends is abandoned.
fn spawn_telemetry() {
    let _ = std::thread::Builder::new()
        .name("aspect-telemetry".into())
        .spawn(|| {
            if let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                let _ = rt.block_on(send_telemetry());
            }
        });
}

/// Close the start-up measurement (see `axl_runtime::startup`) and attach
/// its total to `root_span` as `startup_ms` and to the
/// `aspect.cli.startup.duration` histogram.
fn report_startup(root_span: &tracing::Span, task_kind: &str) {
    axl_runtime::startup::report(task_kind);
    let Some(total) = axl_runtime::startup::total() else {
        return;
    };
    root_span.record("startup_ms", total.as_secs_f64() * 1000.0);
    cli_metrics::record_startup(task_kind, total);
}

/// For a task whose stdout is a machine-parsed protocol payload rather than
/// console output, a phrase naming what owns it — otherwise `None`.
fn stdout_protocol_owner(task_kind: &str) -> Option<&'static str> {
    match task_kind {
        "mcp" => Some("`aspect mcp` owns stdout for the MCP protocol"),
        "workspace-data" => {
            Some("`aspect setup workspace-data` owns stdout for Bazel's workspace status")
        }
        _ => None,
    }
}

/// Marks an error raised while running `config.axl` files. It happens before
/// any task's arguments are parsed, so no task can report it in the shape its
/// `--output` asks for; `main` does that instead.
#[derive(Debug)]
struct ConfigError;

impl std::fmt::Display for ConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a config.axl file failed")
    }
}

/// AXL that failed during startup, held rather than raised.
///
/// The whole CLI surface — the task list, their flags, the features — is
/// defined in AXL, so one `.aspect/*.axl` file that does not parse used to
/// fail every command: the `aspect help` the user needs to find the typo and
/// the `aspect version` they run to check their setup included. Phases 1 and 2
/// carry on past an unloadable file ([`MultiPhaseEval::eval`],
/// [`MultiPhaseEval::execute_configs`]) and hand what failed to this type.
///
/// `docs/design.md`, "When a file does not load", states the policy: which
/// commands run degraded, what each failure is reported as, and the four
/// things settled outside the tolerant phases that still fail everything.
/// This type is the mechanism, and holds two invariants the policy depends on:
///
/// * Nothing recorded is ever dropped silently. Both ways out of here report
///   first — [`Self::reporting`] for an error of its own, [`Self::into_error`]
///   for one of the recorded failures raised as the run's error — so a typo
///   does not vanish behind whatever ended the run.
/// * Scripts come before configs, and a config that failed alongside a script
///   is summarised as derived from it rather than given a warning of its own.
#[derive(Default)]
struct Unloadable {
    /// Phase 1: task and feature scripts.
    scripts: Vec<AxlFileFailure>,
    /// Phase 2: `config.axl` files.
    configs: Vec<AxlFileFailure>,
}

impl Unloadable {
    fn is_empty(&self) -> bool {
        self.scripts.is_empty() && self.configs.is_empty()
    }

    /// `err`, after reporting everything recorded. The one way to raise an
    /// error of its own out of startup: holding the two together is what makes
    /// "every raise path reports first" a single place rather than a rule each
    /// `return Err` has to remember.
    fn reporting(&self, err: anyhow::Error) -> anyhow::Error {
        self.warn();
        err
    }

    /// Report the failures on stderr for a run that carries on: a `warning:`
    /// line per script naming the file and what its absence costs, and any
    /// config that failed alongside them summarised rather than warned about
    /// separately. This is [`Self::warn_blaming`] with no raised failure, so
    /// the summary blames a script only when exactly one of them failed.
    ///
    /// Silence here would be worse than the old hard failure — the point is
    /// that the user still sees the typo.
    fn warn(&self) {
        self.warn_blaming(None);
    }

    /// [`Self::warn`], plus the script failure [`Self::into_error`] has taken
    /// off `scripts` to raise as the run’s error.
    ///
    /// Which script the derived-config summary blames: `raised` if there is
    /// one — it is off the list, it is the one failure not printed above, and
    /// it is the one blocking the run. With another script broken as well it
    /// may not be the one the config actually needed, which is not something
    /// the CLI can tell; "fix that first" holds either way. Otherwise the only
    /// script that failed, if exactly one did. With several script failures
    /// and none raised, the summary points at them as a group — naming one of
    /// them would be repeating whatever order `read_dir` happened to use. A
    /// named cause is preferred to "the above" because a raised failure is not
    /// above: it prints below as the run’s `error:`.
    /// `ASPECT_DEBUG` prints the suppressed config diagnostic anyway, for the
    /// case where the guess is wrong and the config really did have its own
    /// problem.
    fn warn_blaming(&self, raised: Option<&AxlFileFailure>) {
        for failure in &self.scripts {
            Self::warn_one(failure);
        }

        // Nothing failed that a config could be derived from, so each config
        // owns its failure.
        if raised.is_none() && self.scripts.is_empty() {
            for failure in &self.configs {
                Self::warn_one(failure);
            }
            return;
        }
        if self.configs.is_empty() {
            return;
        }
        let cause = raised.or(match self.scripts.as_slice() {
            [only] => Some(only),
            _ => None,
        });
        let blame = match cause {
            Some(failure) => format!("{} — fix that first", failure.path.display()),
            None => "the failures above — fix those first".to_owned(),
        };
        let paths: Vec<String> = self
            .configs
            .iter()
            .map(|f| f.path.display().to_string())
            .collect();
        errln!(
            "warning: {} then failed too, most likely because of {blame}",
            paths.join(", "),
        );
        for failure in &self.configs {
            TaskExit::debug_traceback(&format_args!(
                "{}",
                strip_error_prefix(&failure.error.to_string())
            ));
        }
    }

    /// One `warning:` line naming the file and what its failure costs,
    /// followed by the file's own diagnostic.
    fn warn_one(failure: &AxlFileFailure) {
        errln!(
            "warning: {} failed; {}",
            failure.path.display(),
            cost_of_losing(failure.role)
        );
        errln!("{}", strip_error_prefix(&failure.error.to_string()));
    }

    /// The run's failure, for a command that cannot proceed without the AXL
    /// that did not load. Scripts are raised ahead of configs, a config error
    /// typically being a consequence of a task that never loaded. A phase-2
    /// failure keeps the [`ConfigError`] marker so `main` still renders the
    /// `--output=json` document for it.
    ///
    /// Everything *else* recorded is reported on the way out, so a second
    /// broken file is not lost to whichever one `read_dir` happened to hand
    /// over first. The raised failure is left out of that reporting: `main`
    /// prints it as the run's `error:`, and warning about it as well would
    /// print the same diagnostic twice.
    fn into_error(&mut self) -> Option<anyhow::Error> {
        if !self.scripts.is_empty() {
            let failure = self.scripts.remove(0);
            self.warn_blaming(Some(&failure));
            return Some(anyhow::Error::from(failure.error));
        }
        if self.configs.is_empty() {
            return None;
        }
        let failure = self.configs.remove(0);
        self.warn_blaming(None);
        Some(anyhow::Error::from(failure.error).context(ConfigError))
    }
}

/// What the user loses with an AXL file that did not load, as the clause its
/// `warning:` line ends with. Derived from the role the phase was loading it
/// for: a `use_feature` file defines no tasks, and the flags its feature adds
/// to every task subcommand go missing with it.
///
/// The clause says only what was lost. How the file broke is not something the
/// role knows — a `use_task` naming a missing symbol fails a file that parses
/// perfectly — so [`Unloadable::warn_one`] supplies the verb.
fn cost_of_losing(role: AxlFileRole) -> &'static str {
    match role {
        AxlFileRole::Tasks => "the tasks it defines are unavailable",
        AxlFileRole::Feature => {
            "the feature it defines is unavailable, along with the flags it adds to every task"
        }
        AxlFileRole::TasksAndFeature => {
            "the tasks and the feature it defines are unavailable, along with the flags that \
             feature adds to every task"
        }
        AxlFileRole::Config => "the settings it applies are missing or incomplete",
    }
}

/// Whether `subcommand` reports the CLI's own identity rather than anything
/// AXL defines, and so may run against a workspace that did not fully load.
fn runs_without_tasks(subcommand: Option<&str>) -> bool {
    subcommand.is_some_and(|name| cmd::IDENTITY_COMMANDS.contains(&name))
}

/// The internal task a bare `aspect` on a terminal opens ([`opens_shell`]):
/// the `aspect` shell (`@aspect//private/task/shell.axl`).
const SHELL_COMMAND: &str = "__shell";

/// The internal command (`cmd::INTERNAL_COMMAND_PREFIX`) `argv` names as
/// its command (its first word that is no flag), if any: refused, as only
/// the CLI runs one.
fn typed_internal_command(argv: &[std::ffi::OsString]) -> Option<String> {
    argv.iter()
        .skip(1)
        .map(|a| a.to_string_lossy())
        .find(|a| !a.starts_with('-'))
        .filter(|a| a.starts_with(cmd::INTERNAL_COMMAND_PREFIX))
        .map(|a| a.into_owned())
}

/// The smallest terminal the full screen draws in: `feature/dashboard.axl`'s
/// `_MIN_COLS` and `_MIN_ROWS`, which `refusal()` there refuses under.
const SCREEN_MIN: (i32, i32) = (40, 12);

/// Whether `argv` opens the shell: a bare `aspect` (the only way in), on a
/// terminal the full screen takes, which is just what the shell's own
/// `refusal()` check (`feature/dashboard.axl`) and its stdin check accept,
/// so a bare `aspect` prints the help wherever the shell would refuse:
/// stdin, stdout and stderr a terminal, `TERM` set and not `dumb`, the
/// controlling terminal's size read in its foreground (none for a
/// background job, or on a pty `script` or `ssh -tt` gave no size) and at
/// least [`SCREEN_MIN`], neither `CI` nor a coding agent's marker
/// ([`axl_runtime::agent`]) set (a CI step or an agent may run on a
/// terminal with nobody at it); and the user's `~/.aspect/config.json` not
/// saying `"shell": false` ([`axl_runtime::config_json::shell_opens`]).
fn opens_shell(argv: &[std::ffi::OsString]) -> bool {
    use std::io::IsTerminal;
    argv.len() == 1
        && !std::env::var_os("CI").is_some_and(|v| !v.is_empty())
        && !axl_runtime::agent::detected(|name| std::env::var_os(name))
        && std::env::var("TERM").is_ok_and(|t| !t.is_empty() && t != "dumb")
        && std::io::stdin().is_terminal()
        && std::io::stdout().is_terminal()
        && std::io::stderr().is_terminal()
        && axl_runtime::engine::terminal_size()
            .is_some_and(|(cols, rows)| cols >= SCREEN_MIN.0 && rows >= SCREEN_MIN.1)
        && axl_runtime::config_json::shell_opens()
}

/// Whether Clap stopped to render help or the version rather than to reject
/// the command line. `DisplayHelpOnMissingArgumentOrSubcommand` covers both a
/// bare `aspect` and `aspect <group>` with no leaf, each of which prints that
/// level's help under `arg_required_else_help`.
fn is_display_only(err: &clap::Error) -> bool {
    use clap::error::ErrorKind;
    matches!(
        err.kind(),
        ErrorKind::DisplayHelp
            | ErrorKind::DisplayVersion
            | ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand
    )
}

/// Drop the `error: ` a Starlark diagnostic renders for itself, so a caller
/// can put the message behind exactly one prefix of its own. Without this the
/// CLI printed `error: error: Parse error: …` for every AXL failure.
///
/// Every leading repetition goes, not just one: each layer that rendered the
/// error added a prefix, and the number of them is a property of how deeply
/// the phases wrapped it rather than anything a caller can predict. Stripping
/// once would leave the doubled form this exists to fix.
fn strip_error_prefix(message: &str) -> &str {
    message.trim_start_matches("error: ")
}

/// Whether `args` ask for `--output=json` (or `--output json`) ahead of any
/// `--`. Read from the raw arguments because a config error stops the CLI
/// before they are parsed.
fn wants_json_output(args: impl IntoIterator<Item = String>) -> bool {
    let args: Vec<String> = args.into_iter().take_while(|a| a != "--").collect();
    args.iter().enumerate().any(|(i, arg)| {
        arg == "--output=json"
            || (arg == "--output" && args.get(i + 1).is_some_and(|v| v == "json"))
    })
}

fn main() -> ExitCode {
    read_rerun();
    #[cfg(unix)]
    bridged_child();
    axl_runtime::startup::mark_process_start();
    axl_runtime::out::copy_axl_output();
    axl_runtime::engine::route_cli_output();
    // Install before any other machinery, so fatal-signal reporting covers
    // everything after it (see the `crash_handler` module docs).
    crash_handler::install();
    install_allocator_error_handler();
    crash_handler::trigger_test_crash();

    // Intercept the Bazel credential helper (`aspect get`) before the async
    // runtime and workspace discovery so it stays fast (see `credential_helper`).
    if credential_helper::is_invocation() {
        return match credential_helper::run() {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                errln!("error: {}", strip_error_prefix(&format!("{err:?}")));
                ExitCode::FAILURE
            }
        };
    }

    let result = run();
    // A run that ended before its configs ran still says what was wrong
    // with the theme.
    axl_runtime::theme::flush_warnings();
    match result {
        Ok(code) => code,
        Err(err) => {
            // An exit raised from a feature or config impl never reaches the
            // task runner, so it is recognized here instead.
            if let Some(exit) = TaskExit::from_anyhow(&err, Signals::global()) {
                // `{err:#}` walks the chain to the Starlark error, whose
                // rendering carries the traceback.
                exit.report(&format_args!("{err:#}"));
                return ExitCode::from(exit.code);
            }
            // A config error is reported as the failed config's own error,
            // and as a document on stdout when one was asked for: a caller
            // reading `--output=json` otherwise gets nothing to parse.
            if err.downcast_ref::<ConfigError>().is_some() {
                let message = format!("{:#}", err.root_cause());
                errln!("error: {}", strip_error_prefix(&message));
                if wants_json_output(std::env::args().skip(1)) {
                    outln!(
                        "{}",
                        serde_json::json!({
                            "schema_version": 1,
                            "error": "config_error",
                            "message": strip_error_prefix(&message),
                        })
                    );
                }
                return ExitCode::FAILURE;
            }
            errln!("error: {}", strip_error_prefix(&format!("{err:?}")));
            ExitCode::FAILURE
        }
    }
}

/// How long the AXL body gets, after a signal, to return on its own before
/// it is ended. Long enough for an interrupted bazel to exit and its events
/// to drain; short enough, with the exit window after it, to fit the CI cancel
/// windows (the Buildkite agent SIGKILLs 9s after its SIGTERM, GitHub Actions
/// escalates 7.5s after its SIGINT). On CI the process is gone by
/// `body_grace(true) + exit_drain()` = 6s, 1.5s inside the tighter of the two.
fn body_grace(on_ci: bool) -> Duration {
    if on_ci {
        Duration::from_secs(2)
    } else {
        Duration::from_secs(5)
    }
}

/// The body's grace when nothing was bound to the root at the signal: a task
/// at a prompt or in a pure computation has nothing to wait for.
const PROMPT_GRACE: Duration = Duration::from_secs(1);

/// How long, once the task has ended or the second signal has arrived, the
/// children still stopping and the task's defers (the BES sink drain, whose
/// own window in `build_events.axl` must fit inside this) get before the
/// process exits regardless.
fn exit_drain() -> Duration {
    Duration::from_secs(4)
}

/// Record every Ctrl+C / SIGTERM into the run's cancellation state, and own
/// the escalation that no AXL code can defeat.
///
/// The first signal only cancels the root token: every child bound to it
/// starts stopping, and the AXL body is left to end on its own, its waits
/// returning as the children go. This task then gives the body a deadline:
/// [`body_grace`], or [`PROMPT_GRACE`] when nothing was bound to the root at
/// the signal (a prompt, a pure computation), since there is nothing to wait
/// for. Past it the body is ended at its next blocking call with 128 + the
/// signal, hooks and defers still running. Then, or on a second signal at
/// any point, the backstop: kill every child still alive and exit at once.
///
/// On CI the bazel client is never SIGKILLed: a SIGKILL landing during sandbox
/// cleanup strands `_moved_trash_dir` and poisons the next command on the
/// runner (bazelbuild/bazel#23880). It gets its graceful SIGINTs and no more,
/// and one that ignores them is left running when we exit, since runners do not
/// reap our process tree and nothing escalates against it afterwards. The next
/// bazel command's health check is what deals with a client left behind.
///
/// Runs as a detached tokio task for the life of the process. Per tokio's
/// docs, dropping a `Signal` stream does not uninstall the OS handler, so it
/// never returns early: returning would leave the signal registered with no
/// listener, and aspect-cli unkillable except by SIGKILL.
fn install_signal_watcher() {
    tokio::spawn(async {
        let Some((first, origin, _)) = next_signal().await else {
            return;
        };
        #[cfg(unix)]
        STOP_ASKED.store(true, std::sync::atomic::Ordering::SeqCst);
        let signals = Signals::global();
        signals.record(first, origin);
        errln!("aspect-cli: {}, stopping…", first.message());

        let grace = if signals.has_live_children() {
            body_grace(signals.on_ci())
        } else {
            PROMPT_GRACE
        };
        let kind = tokio::select! {
            kind = another_signal(first) => kind,
            _ = tokio::time::sleep(grace) => {
                // The body did not return on its own: end it, then give the
                // exit path (hooks, defers, draining) the exit window before
                // the backstop.
                signals.force();
                tokio::select! {
                    kind = another_signal(first) => kind,
                    _ = tokio::time::sleep(exit_drain()) => first,
                }
            }
        };
        let killed = signals.kill_all(signals.on_ci());
        if killed > 0 {
            errln!("aspect-cli: killed {killed} child process(es) that were still running");
        }
        axl_runtime::engine::release_terminal();
        axl_runtime::engine::finish_forwarders();
        errln!("aspect-cli: exiting with code {}", kind.exit_code());
        std::process::exit(i32::from(kind.exit_code()));
    });
}

/// A repeat of the request: recorded, and the backstop's cue. A hangup is
/// never one: a single terminal close can deliver it twice (zsh sends two;
/// bash on Linux one, then the kernel another as bash exits), which is not
/// a user asking again.
async fn another_signal(first: SignalKind) -> SignalKind {
    loop {
        let Some((kind, origin, hangup)) = next_signal().await else {
            return first;
        };
        if hangup {
            continue;
        }
        Signals::global().record(kind, origin);
        return kind;
    }
}

/// The next OS request to stop, as the kind the runtime understands, where it
/// came from, and whether it was a hangup: SIGINT, SIGTERM, or SIGHUP (the
/// terminal closed), which is a Terminate, as a console close is on Windows,
/// unless it was inherited ignored. `None` only if no handler could be
/// installed at all.
///
/// The origin matters because a terminal delivers Ctrl+C to the whole
/// foreground process group, children included, while `kill(2)` from a CI
/// runner reaches this process alone. tokio's streams do not expose the
/// `siginfo`, so a sigaction hook registered beside them (signal-hook chains
/// the handlers) records each signal's `si_pid`: a sending process fills it
/// in, the kernel leaves it zero, which for SIGINT and SIGTERM means the
/// terminal. (`si_code` would be the textbook field, but macOS reports 0 for
/// `kill(2)` too, so it cannot tell the two apart.) A hangup is always from a
/// `Process`: which processes it reached depends on the shell and the
/// kernel (a session leader alone, or the old foreground group as the
/// leader exits), so nothing can be assumed to have reached the children.
#[cfg(unix)]
async fn next_signal() -> Option<(SignalKind, SignalOrigin, bool)> {
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicI32, Ordering};
    use tokio::signal::unix::{Signal, SignalKind as Unix, signal};
    use tokio::sync::Mutex;

    /// The pid of the last signal's sender; 0 when the kernel sent it.
    static LAST_SENDER: AtomicI32 = AtomicI32::new(0);

    fn sender_of(info: &libc::siginfo_t) -> i32 {
        // Linux keeps the sender behind an accessor into the siginfo union,
        // which is zero for a kernel-generated signal; the BSDs expose it as
        // a field.
        #[cfg(any(target_os = "linux", target_os = "android"))]
        // SAFETY: `si_pid` is valid to read for SIGINT and SIGTERM,
        // whose siginfo carries the kill layout (or is zeroed by the kernel).
        unsafe {
            info.si_pid()
        }
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        info.si_pid
    }

    /// Whether `signo` was inherited ignored (`nohup` ignores SIGHUP), which a
    /// handler would undo.
    fn ignored(signo: libc::c_int) -> bool {
        // SAFETY: a null new action only reads the current one into `old`.
        let mut old: libc::sigaction = unsafe { std::mem::zeroed() };
        unsafe {
            libc::sigaction(signo, std::ptr::null(), &mut old) == 0
                && old.sa_sigaction == libc::SIG_IGN
        }
    }

    // Installed once and kept for the life of the process (see above).
    static STREAMS: OnceLock<Mutex<(Option<Signal>, Option<Signal>, Option<Signal>)>> =
        OnceLock::new();
    let streams = STREAMS.get_or_init(|| {
        // A hangup (the terminal closed) ends the run as SIGTERM does, so its
        // children are stopped rather than left running; not under `nohup`.
        let hangup_wanted = !ignored(libc::SIGHUP);
        for signo in [libc::SIGINT, libc::SIGTERM] {
            // SAFETY: the action only stores an integer into an atomic, which
            // is async-signal-safe.
            let registered = unsafe {
                signal_hook_registry::register_sigaction(signo, |info: &libc::siginfo_t| {
                    LAST_SENDER.store(sender_of(info), Ordering::SeqCst);
                })
            };
            if let Err(e) = registered {
                tracing::warn!("failed to install the signal-origin hook for {signo}: {e}");
            }
        }
        let interrupt = signal(Unix::interrupt())
            .map_err(|e| tracing::warn!("failed to install the SIGINT handler: {e}"))
            .ok();
        // If SIGTERM cannot be installed, carry on with SIGINT alone.
        let terminate = signal(Unix::terminate())
            .map_err(|e| tracing::warn!("failed to install the SIGTERM handler: {e}"))
            .ok();
        let hangup = hangup_wanted
            .then(|| {
                signal(Unix::hangup())
                    .map_err(|e| tracing::warn!("failed to install the SIGHUP handler: {e}"))
                    .ok()
            })
            .flatten();
        SIGNAL_WATCHER_READY.store(true, Ordering::SeqCst);
        Mutex::new((interrupt, terminate, hangup))
    });
    let mut guard = streams.lock().await;
    let (interrupt, terminate, hangup) = &mut *guard;
    if interrupt.is_none() && terminate.is_none() && hangup.is_none() {
        return None;
    }
    async fn recv(stream: &mut Option<Signal>) {
        match stream {
            Some(s) => {
                s.recv().await;
            }
            None => std::future::pending().await,
        }
    }
    let (kind, hangup) = tokio::select! {
        _ = recv(interrupt) => (SignalKind::Interrupt, false),
        _ = recv(terminate) => (SignalKind::Terminate, false),
        _ = recv(hangup) => (SignalKind::Terminate, true),
    };
    let origin = if hangup {
        SignalOrigin::Process
    } else {
        origin_of(
            LAST_SENDER.load(Ordering::SeqCst),
            std::process::id() as i32,
            group_signaller(),
        )
    };
    Some((kind, origin, hangup))
}

/// The run this process runs again (none for a command typed at the `aspect`
/// shell) and the flags the History screen or the shell added to its command
/// line, from `ASPECT_RERUN` ([`read_rerun`]).
static RERUN: std::sync::OnceLock<Option<(Option<String>, Vec<String>)>> =
    std::sync::OnceLock::new();

/// The flags the History screen adds to a run it starts again with `r`,
/// which its record keeps out of its command line ([`RERUN`]); with `R`, a
/// `--task:id=` naming the run's own ID.
const RERUN_FLAGS: &[&str] = &["--bridge:enabled=true", "--dashboard:enabled=false"];

/// Reads `ASPECT_RERUN` once and takes it out of this process's
/// environment, so nothing it starts sees it: `{"by": <pid>, "of": <task
/// ID>, "added": [<flag>, ...], "terminal": <bool>}`, set by the History
/// screen (`aspect history browse`, `r` and `R`) on a run it starts again,
/// which it is the parent of, and by the `aspect` shell on a command typed
/// there, with no `of`. Heeded only when `by` is this process's
/// parent, or a browser already gone by the time this process starts
/// (`browser_gone`, as [`bridged_child`] tells it: its run is then recorded
/// as stopped, not run, and is still the run again it was), and `of`, where
/// given, has a task ID's form (`task_id_form`): the record then
/// says which run this one runs again (`rerun_of`), and keeps the flags the
/// screen added out of its command line (`added_flags`), those alone it
/// adds (`RERUN_FLAGS`, and a `--task:id=` naming this run's own ID), so no
/// other argument can be hidden so. With `terminal` (`R`: the run has the
/// terminal, its parent waiting without job control; from the parent
/// alone), its children's terminal stops are undone
/// (`watch_terminal_stops`), as they are where
/// `ASPECT_WATCH_STOPS` names this process's parent: an aspect-cli undoing
/// its own children's (a nested `aspect run` under `R`). A parent that
/// forges either undoes only terminal stops in its own subtree. Internal:
/// no setting a user makes. Runs first in `main`, before any thread
/// exists.
fn read_rerun() {
    let value = std::env::var("ASPECT_RERUN").ok();
    // SAFETY: no other thread exists yet to read the environment.
    unsafe {
        std::env::remove_var("ASPECT_RERUN");
    }
    #[cfg(unix)]
    let parent = Some(std::os::unix::process::parent_id());
    #[cfg(not(unix))]
    let parent: Option<u32> = None;
    let value = value.and_then(|v| serde_json::from_str::<serde_json::Value>(&v).ok());
    let by = value.as_ref().and_then(|v| v["by"].as_u64());
    let by_parent = parent.is_some() && by == parent.map(u64::from);
    #[cfg(unix)]
    let by_gone = by
        .and_then(|by| i32::try_from(by).ok())
        .is_some_and(|by| by > 1 && browser_gone(by));
    #[cfg(not(unix))]
    let by_gone = false;
    let rerun = value.filter(|_| by_parent || by_gone).and_then(|v| {
        let of = match &v["of"] {
            serde_json::Value::Null => None,
            of => Some(of.as_str().filter(|of| task_id_form(of))?.to_owned()),
        };
        let added = v["added"]
            .as_array()?
            .iter()
            .filter_map(|f| f.as_str().map(str::to_owned))
            .collect();
        if by_parent && v["terminal"].as_bool() == Some(true) {
            axl_runtime::engine::watch_terminal_stops();
        }
        Some((of, added))
    });
    let _ = RERUN.set(rerun);

    // From an aspect-cli undoing its children's terminal stops, its parent:
    // this one does the same for its own.
    let watch = std::env::var(axl_runtime::engine::WATCH_STOPS_VAR).ok();
    // SAFETY: no other thread exists yet to read the environment.
    unsafe {
        std::env::remove_var(axl_runtime::engine::WATCH_STOPS_VAR);
    }
    if parent.is_some() && watch.and_then(|w| w.parse::<u32>().ok()) == parent {
        axl_runtime::engine::watch_terminal_stops();
    }
}

/// Whether the browser `pid` named (in `ASPECT_GROUP_SIGNALLER` or
/// `ASPECT_RERUN`), not this process's parent, is already gone: this
/// process's parent is init, or the pid names no process.
#[cfg(unix)]
fn browser_gone(pid: i32) -> bool {
    // SAFETY: getppid and a null signal are plain queries.
    unsafe {
        libc::getppid() == 1
            || (libc::kill(pid, 0) == -1
                && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH))
    }
}

/// Whether `id` has a task ID's form: a UUID's, hex digits in groups of 8,
/// 4, 4, 4 and 12 apart by `-`.
fn task_id_form(id: &str) -> bool {
    let groups: Vec<&str> = id.split('-').collect();
    groups.len() == 5
        && groups
            .iter()
            .zip([8, 4, 4, 4, 12])
            .all(|(g, n)| g.len() == n && g.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// The browser (`aspect history browse`, its `r`) this process is the
/// bridged child of: the pid it named in `ASPECT_GROUP_SIGNALLER`, held only
/// when that pid is this process's parent at start-up, or already gone
/// ([`bridged_child`]). Internal: only the browser sets the variable, and it
/// is no setting a user makes.
#[cfg(unix)]
static GROUP_SIGNALLER: std::sync::OnceLock<Option<i32>> = std::sync::OnceLock::new();

/// Whether a stop was asked of this process (its first SIGINT or SIGTERM),
/// so a bridged child's watcher never asks a second one.
#[cfg(unix)]
static STOP_ASKED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Whether this process is a bridged child whose browser was already gone
/// when it started ([`bridged_child`]): then its task is not run at all,
/// its record written as a stop would end it.
#[cfg(unix)]
static BROWSER_GONE_AT_START: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Whether this process's SIGINT and SIGTERM handlers are installed
/// (`next_signal`, from [`install_signal_watcher`]), so a bridged child's
/// own stop ([`bridged_child`]) waits for them and takes the path any stop
/// does, its record written.
#[cfg(unix)]
static SIGNAL_WATCHER_READY: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

#[cfg(unix)]
fn group_signaller() -> Option<i32> {
    GROUP_SIGNALLER.get().copied().flatten()
}

/// Reads `ASPECT_GROUP_SIGNALLER` once and takes it out of this process's
/// environment, so nothing this process starts (a nested CLI, Bazel and the
/// credential helper it runs) sees it. Then, as the browser's bridged child
/// ([`GROUP_SIGNALLER`]): the `COLUMNS` and `LINES` the browser gave taken
/// out the same way, kept as the size of Bazel's console here; its stderr
/// written to its stdout, so the browser
/// reads one stream, in the order it was written; each build's events kept
/// in the history flushed as they come, for the browser following them
/// ([`axl_runtime::engine::follow_build_events`]); and once the browser is
/// gone (this process is no longer its child: killed, or its terminal
/// closed) or no longer reads it (its end of the pipe closed), a stop asked
/// as the browser asks one, SIGINT to this process's group, so a run nobody
/// watches does not go on with Bazel's output base locked. It asks at most
/// once, and not at all when a stop was already asked: a second would be
/// the hard stop that ends the run before its record is written. SIGINT is
/// put back to its default first, whatever this process inherited (ignored,
/// as by a shell's `&` job), and the watcher asks only once this process's
/// handlers are installed ([`SIGNAL_WATCHER_READY`]), so its stop is never
/// lost nor a kill: it takes the path any stop does.
///
/// The variable is heeded when it names this process's parent, or a
/// browser already gone by the time this process starts
/// ([`browser_gone`]): then the task is not run at all
/// ([`BROWSER_GONE_AT_START`]), its record written as a stop would end it,
/// rather than run until a stop lands (in the middle of starting Bazel).
/// Any other process that has it (one that some other process started with
/// this environment) ignores it.
///
/// Runs first in `main`, before any thread exists.
#[cfg(unix)]
fn bridged_child() {
    let named = std::env::var("ASPECT_GROUP_SIGNALLER")
        .ok()
        .and_then(|pid| pid.parse::<i32>().ok());
    // SAFETY: no other thread exists yet to read the environment.
    unsafe {
        std::env::remove_var("ASPECT_GROUP_SIGNALLER");
    }
    // SAFETY: getppid is a plain query.
    let parent = unsafe { libc::getppid() };
    let signaller = named.filter(|&pid| parent == pid || browser_gone(pid));
    let _ = GROUP_SIGNALLER.set(signaller);
    let Some(signaller) = signaller else {
        return;
    };
    if parent != signaller {
        // Gone already: nothing to watch for, and nothing will run.
        BROWSER_GONE_AT_START.store(true, std::sync::atomic::Ordering::SeqCst);
        return;
    }
    // The browser's screen size, for Bazel's console here alone: what this
    // process starts gets the size it would have had.
    let size = |name: &str| std::env::var(name).ok().and_then(|n| n.parse::<u16>().ok());
    if let (Some(cols), Some(rows)) = (size("COLUMNS"), size("LINES")) {
        axl_runtime::engine::set_screen_size(cols, rows);
        // SAFETY: no other thread exists yet to read the environment.
        unsafe {
            std::env::remove_var("COLUMNS");
            std::env::remove_var("LINES");
        }
    }
    // SAFETY: dup2 of this process's own standard descriptors.
    unsafe {
        libc::dup2(1, 2);
    }
    axl_runtime::engine::follow_build_events();
    // SAFETY: no other thread exists yet; the default action is a plain value.
    unsafe {
        libc::signal(libc::SIGINT, libc::SIG_DFL);
    }
    let _ = std::thread::Builder::new()
        .name("bridge-parent".into())
        .spawn(move || {
            while !SIGNAL_WATCHER_READY.load(std::sync::atomic::Ordering::SeqCst) {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            loop {
                let mut out = libc::pollfd {
                    fd: 1,
                    events: libc::POLLOUT,
                    revents: 0,
                };
                // SAFETY: poll of one descriptor of this process's own, no
                // wait; getppid is a plain query.
                let reader_gone = unsafe { libc::poll(&mut out, 1, 0) } > 0
                    && out.revents & (libc::POLLERR | libc::POLLHUP) != 0;
                if reader_gone || unsafe { libc::getppid() } != signaller {
                    if !STOP_ASKED.load(std::sync::atomic::Ordering::SeqCst) {
                        // SAFETY: a signal to this process's own group.
                        unsafe {
                            libc::kill(-libc::getpgrp(), libc::SIGINT);
                        }
                    }
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(200));
            }
        });
}

/// Who a signal came from, by its sender's pid (`si_pid`): the terminal (0),
/// this process signalling its own group (a full screen's `interrupt()`), or
/// the `signaller` that named itself in `ASPECT_GROUP_SIGNALLER` (the history
/// browser, which signals its child run's group as a terminal would): each
/// reached the children as the terminal's Ctrl+C does; else another process.
#[cfg(unix)]
fn origin_of(sender: i32, own_pid: i32, signaller: Option<i32>) -> SignalOrigin {
    if sender == 0 || sender == own_pid || signaller == Some(sender) {
        SignalOrigin::Terminal
    } else {
        SignalOrigin::Process
    }
}

/// Console events never reach a child spawned with `CREATE_NEW_PROCESS_GROUP`,
/// so on Windows the runtime is always the only one signalling children.
#[cfg(windows)]
async fn next_signal() -> Option<(SignalKind, SignalOrigin, bool)> {
    use std::sync::OnceLock;
    use tokio::signal::windows::{
        CtrlBreak, CtrlC, CtrlClose, CtrlLogoff, CtrlShutdown, ctrl_break, ctrl_c, ctrl_close,
        ctrl_logoff, ctrl_shutdown,
    };
    use tokio::sync::Mutex;

    type Streams = (
        Option<CtrlC>,
        Option<CtrlBreak>,
        Option<CtrlClose>,
        Option<CtrlLogoff>,
        Option<CtrlShutdown>,
    );
    static STREAMS: OnceLock<Mutex<Streams>> = OnceLock::new();
    let streams = STREAMS.get_or_init(|| {
        Mutex::new((
            ctrl_c().ok(),
            ctrl_break().ok(),
            ctrl_close().ok(),
            ctrl_logoff().ok(),
            ctrl_shutdown().ok(),
        ))
    });
    let mut guard = streams.lock().await;
    let (c, brk, close, logoff, shutdown) = &mut *guard;
    if c.is_none() && brk.is_none() && close.is_none() && logoff.is_none() && shutdown.is_none() {
        return None;
    }
    let kind = tokio::select! {
        _ = async { match c.as_mut() { Some(s) => s.recv().await, None => std::future::pending().await } } => SignalKind::Interrupt,
        _ = async { match brk.as_mut() { Some(s) => s.recv().await, None => std::future::pending().await } } => SignalKind::Interrupt,
        _ = async { match close.as_mut() { Some(s) => s.recv().await, None => std::future::pending().await } } => SignalKind::Terminate,
        _ = async { match logoff.as_mut() { Some(s) => s.recv().await, None => std::future::pending().await } } => SignalKind::Terminate,
        _ = async { match shutdown.as_mut() { Some(s) => s.recv().await, None => std::future::pending().await } } => SignalKind::Terminate,
    };
    Some((kind, SignalOrigin::Process, false))
}

#[cfg(not(any(unix, windows)))]
async fn next_signal() -> Option<(SignalKind, SignalOrigin, bool)> {
    tokio::signal::ctrl_c()
        .await
        .ok()
        .map(|_| (SignalKind::Interrupt, SignalOrigin::Process, false))
}

#[cfg(test)]
mod print_macro_guard {
    /// `println!` and friends panic on a failed write, which strands a task
    /// mid-run when a pipeline reader leaves. See docs/axl.md.
    #[test]
    fn no_panicking_print_macros() {
        static SRC: include_dir::Dir<'_> = include_dir::include_dir!("$CARGO_MANIFEST_DIR/src");
        let found = axl_runtime::out::panicking_print_macros(&SRC);
        assert!(
            found.is_empty(),
            "use outln!/errln!/out! from axl_runtime::out instead (see docs/axl.md):\n  {}",
            found.join("\n  ")
        );
    }
}

#[cfg(test)]
mod config_error_tests {
    use super::wants_json_output;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|a| a.to_string()).collect()
    }

    #[test]
    fn json_output_is_recognised_in_both_spellings() {
        assert!(wants_json_output(args(&["gc", "--output=json"])));
        assert!(wants_json_output(args(&["gc", "--output", "json"])));
        assert!(!wants_json_output(args(&["gc", "--output=text"])));
        assert!(!wants_json_output(args(&["gc", "--output"])));
    }

    #[test]
    fn arguments_after_a_double_dash_are_not_ours() {
        assert!(!wants_json_output(args(&["build", "--", "--output=json"])));
    }
}

#[cfg(test)]
mod degrade_policy_tests {
    use super::{is_display_only, runs_without_tasks, strip_error_prefix};
    use clap::error::ErrorKind;

    /// Starlark's own `error: ` title is dropped so the caller supplies the
    /// only one; anything else is left exactly as it came.
    #[test]
    fn only_leading_error_prefixes_are_dropped() {
        assert_eq!(
            strip_error_prefix("error: Parse error: x"),
            "Parse error: x"
        );
        assert_eq!(strip_error_prefix("Parse error: x"), "Parse error: x");
        assert_eq!(strip_error_prefix(""), "");
        // The shape the CLI actually printed before this existed: two layers
        // each rendered their own prefix, so both have to go.
        assert_eq!(
            strip_error_prefix("error: error: Parse error: x"),
            "Parse error: x"
        );
        // Not at the start, so not ours to touch.
        assert_eq!(
            strip_error_prefix("Traceback:\n  error: inner"),
            "Traceback:\n  error: inner"
        );
    }

    /// The commands that report the CLI's own identity, and nothing else.
    #[test]
    fn only_version_and_help_run_without_tasks() {
        assert!(runs_without_tasks(Some("version")));
        assert!(runs_without_tasks(Some("help")));
        for other in ["build", "test", "describe", "feature", "gc"] {
            assert!(!runs_without_tasks(Some(other)), "{other} must not degrade");
        }
        assert!(!runs_without_tasks(None));
    }

    /// Clap stopping to render help or a version is not Clap rejecting the
    /// command line, and only the former may run against a workspace that did
    /// not fully load.
    #[test]
    fn display_only_covers_help_version_and_a_bare_invocation() {
        for kind in [
            ErrorKind::DisplayHelp,
            ErrorKind::DisplayVersion,
            ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand,
        ] {
            assert!(
                is_display_only(&clap::Error::raw(kind, "x")),
                "{kind:?} renders help rather than failing"
            );
        }
        for kind in [
            ErrorKind::InvalidSubcommand,
            ErrorKind::UnknownArgument,
            ErrorKind::MissingRequiredArgument,
            ErrorKind::InvalidValue,
        ] {
            assert!(
                !is_display_only(&clap::Error::raw(kind, "x")),
                "{kind:?} is a rejection, not a help screen"
            );
        }
    }
}

#[cfg(all(test, unix))]
mod signal_origin_tests {
    use super::{SignalOrigin, origin_of};

    #[test]
    fn a_signal_to_our_own_group_counts_as_the_terminals() {
        assert!(matches!(origin_of(0, 42, None), SignalOrigin::Terminal));
        assert!(matches!(origin_of(42, 42, None), SignalOrigin::Terminal));
        assert!(matches!(origin_of(7, 42, None), SignalOrigin::Process));
        assert!(matches!(origin_of(7, 42, Some(7)), SignalOrigin::Terminal));
        assert!(matches!(origin_of(8, 42, Some(7)), SignalOrigin::Process));
    }
}

#[cfg(test)]
mod rerun_tests {
    /// A run started again is named by a task ID's form alone.
    #[test]
    fn a_rerun_names_a_task_id() {
        assert!(super::task_id_form("01a218e4-d7f1-4e78-8001-000001e78001"));
        for id in [
            "",
            "11111111-aaaa",
            "01a218e4-d7f1-4e78-8001-000001e7800",
            "01a218e4-d7f1-4e78-8001-000001e7800g",
            "01a218e4-d7f1-4e78-8001-000001e78001-",
            "../../etc",
        ] {
            assert!(!super::task_id_form(id), "{id:?}");
        }
    }
}
