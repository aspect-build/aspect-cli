mod builtins;
mod cli_metrics;
mod cmd;
mod command_list;
mod console_exporter;
mod crash_handler;
mod credential_helper;
mod helpers;
mod otlp_http;
mod trace;
mod trace_buffer;
mod warming_archive;
mod warming_restore;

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

/// mimalloc's `mi_option_purge_delay`, index 15 in `mi_option_e`
/// (`include/mimalloc.h`), which libmimalloc-sys does not name.
const MI_OPTION_PURGE_DELAY: libmimalloc_sys::mi_option_t = 15;

/// The milliseconds mimalloc waits before returning freed pages to the OS.
const PURGE_DELAY_MS: std::ffi::c_long = 10;

/// Return freed memory to the OS after [`PURGE_DELAY_MS`] rather than v3's
/// default of a second, unless the environment sets mimalloc's purge delay.
///
/// Work that runs on threads for a fraction of a second frees most of what it
/// allocates within the second, and holding all of it lifts the peak: a
/// `build` or `test` that streams its events peaks 5-9% lower at 10 ms, in
/// the same wall and CPU time. An immediate purge lowers it further but costs
/// a madvise per freed page, which shows in the wall time of short,
/// allocation-heavy runs.
///
/// mimalloc keeps a value it read from the environment (under any spelling it
/// accepts) and replaces only its built-in default, so a user's setting wins.
/// Call it before any other thread starts: mimalloc writes the option without
/// synchronisation.
fn set_default_purge_delay() {
    // SAFETY: `main` calls this before starting any other thread.
    unsafe { libmimalloc_sys::mi_option_set_default(MI_OPTION_PURGE_DELAY, PURGE_DELAY_MS) };
}

use axl_runtime::{TaskExit, errln, outln};
use std::path::Path;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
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
use axl_runtime::engine::task::TaskDisplay;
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
    #[cfg(unix)]
    take_sigint_once_watched().await;
    // A bridged child's builds follow its screen's resizes.
    #[cfg(unix)]
    axl_runtime::engine::bridge::listen_for_resizes();

    if !do_not_track() {
        axl_runtime::engine::cancellation::with_sigint_blocked_for_new_threads(spawn_telemetry);
    }

    let mut _tracing =
        axl_runtime::engine::cancellation::with_sigint_blocked_for_new_threads(|| {
            time("tracing", trace::init)
        });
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
                "the current directory no longer exists; if it was a worktree that was released, \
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
        for (name, root, auto_use) in module_roots {
            let r#mod = mode.evaluate_dep(name, root, auto_use)?;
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
    // How another thread waits for this one, the main thread, to run once
    // more, answered by the loop that awaits the task below: a stop this
    // thread was given before (Linux and macOS give one sent to the process
    // to this thread first) has then been noted.
    let (asks, mut asked) = tokio::sync::mpsc::unbounded_channel::<std::sync::mpsc::Sender<()>>();
    axl_runtime::engine::cancellation::set_main_thread_signal_handlers_wait(move |bound| {
        let (done, wait) = std::sync::mpsc::channel();
        if asks.send(done).is_ok() {
            let _ = wait.recv_timeout(bound);
        }
    });
    let mut out = spawn_blocking(move || -> Result<ExitCode, anyhow::Error> {
        // The task's thread passes SIGINT on to the programs it starts,
        // whichever thread made it (`take_sigint_once_watched`).
        #[cfg(unix)]
        if bridged() {
            block_sigint(false);
        }
        let _enter = parent_span.enter();
        let root_span = &parent_span;
        let cli_version = cargo_pkg_short_version();

        ModuleEnv::with(|env| -> Result<ExitCode, anyhow::Error> {
            // Never dropped, and this is required for memory safety: gRPC
            // dispatch and wasm host functions hold bare `FrozenValue`s from
            // loaded files, so the loader must outlive every server and wasm
            // instance (see `axl_runtime::engine::frozen_handler`). It is also
            // cheaper: freeing every loaded file's frozen heap costs ~9ms per
            // command. They hold only what module-level code built, which has
            // no `ctx` and so owns no file or child; process exit releases
            // them. The task heap, which can, is still dropped.
            let loader = std::mem::ManuallyDrop::new(
                Loader::new(
                    cli_version.clone(),
                    aspect_root.clone(),
                    bazel_root.clone(),
                    git_root.clone(),
                    &modules,
                )
                .with_generate_languages(Mod::generate_languages(&root_mod, &modules)),
            );
            let mut mpe = MultiPhaseEval::new(env, &loader);
            mpe.load_internal_tasks(tui_may_open());

            // What the two phases could not load, and what that costs the
            // command the user typed — see `Unloadable` for the policy it
            // implements. Past the degraded-run decision below there is
            // nothing left unreported, so the raises after it are ordinary.
            let mut unloadable = Unloadable::default();

            // Phase 1: discover tasks and features.
            // A stop before the task begins ends the run at the next of
            // start-up's checks once the task it was for is known, recorded
            // as stopped (`settled_startup_stop`): a phase the stop itself
            // ended is not a failure.
            let phase1 = time("discover", || mpe.eval(&scripts, &root_mod, &modules));
            unloadable.scripts = phase1.files;
            if let Some(error) = phase1.ended
                && !is_startup_stop(TaskExit::from_eval_error(&error, Signals::global()))
            {
                return Err(unloadable.reporting(error.into()));
            }
            // A name two tasks take is reported now, alone, rather than
            // after a config that customises one of them trips over the
            // other.
            cmd::check_command_paths(&mpe.tasks(), &aspect_root, &modules)
                .map_err(|err| unloadable.reporting(err.into()))?;

            // Phase 2: run config files, none once a stop came.
            enter_stage(StartupStage::Configs);
            let config_entries: Vec<(&Path, &Mod)> = configs
                .iter()
                .map(|path| (path.as_path(), &root_mod))
                .chain(
                    user_config
                        .iter()
                        .map(|(path, r#mod)| (path.as_path(), r#mod)),
                )
                .collect();
            let phase2 = if settled_startup_stop().is_some() {
                Default::default()
            } else {
                time("configs", || mpe.execute_configs(&config_entries))
            };
            enter_stage(StartupStage::Features);
            unloadable.configs = phase2.files;
            if let Some(error) = phase2.ended
                && !is_startup_stop(TaskExit::from_eval_error(&error, Signals::global()))
            {
                return Err(unloadable
                    .reporting(anyhow::Error::from(error))
                    .context(ConfigError));
            }

            // Build the CLI surface from current eval state.
            let cmd = Cmd {
                tasks: mpe.tasks(),
                features: mpe.features(),
                groups: mpe.task_groups(),
                layout: command_list::Layout::of_process(),
                aspect_root: &aspect_root,
                modules: &modules,
            };
            // A name conflict among the tasks a config added is judged
            // here, on the finished surface, so it is one of the raise
            // paths that has to report what did not load on its way out.
            let cli_step = StepTimer::start("cli");
            let argv: Vec<std::ffi::OsString> = args().to_vec();
            let typed_internal = typed_internal_command(&argv);
            let opening = argv.len() == 1 && opens_tui_bare(unloadable.is_empty());
            for warning in cmd.group_warnings() {
                axl_runtime::diag::warn(&warning);
            }
            let mut root_cmd = cmd
                .build_with(&cli_version, opening, cmd::Surface::Parse)
                .map_err(|err| unloadable.reporting(err.into()))?;
            // Finalize the surface (this is what injects `--help`) so routing
            // sees every flag Clap knows, then let the selected task collect the
            // flags Clap would reject (see `Cmd::route_unrecognized_flags`).
            // Nothing to route means argv comes back verbatim, so a task that
            // forwards nothing still gets Clap's parse error. Building it in
            // full here means the parse only recomputes names `build()`
            // already set, so `feature_flag_conflict` below, which reports on
            // this surface, sees it as parsed. That relies on `Cmd::build`
            // giving the root `.bin_name("aspect")`: without one, the parse
            // would take it from argv[0]. The help and error paths render the
            // help surface instead (`help_surface`).
            root_cmd.build();
            // Help is rendered from the help surface, the same layout with
            // `--tui` listed, which the parse surface does not declare.
            // Built only where help or a parse error is printed: building
            // it costs every other command tens of milliseconds.
            let help_surface = || -> Result<clap::Command, anyhow::Error> {
                let mut help = cmd.build_with(&cli_version, opening, cmd::Surface::Help)?;
                help.build();
                Ok(help)
            };
            let mut argv = argv;
            if let Some(id) = TUI_OPEN.get().filter(|_| argv.len() == 1) {
                if !opening {
                    // `aspect history open` checked the run is kept; whether
                    // the TUI opens here is what it could not tell.
                    errln!("{}", open_refused(id, unloadable.is_empty()));
                    return Ok(ExitCode::from(2));
                }
                argv.push(TUI_COMMAND.into());
                argv.push(tui_command_words_arg(&cmd, &cli_version));
                argv.push(format!("--open={id}").into());
            } else if opening {
                argv.push(TUI_COMMAND.into());
                argv.push(tui_command_words_arg(&cmd, &cli_version));
            }
            if let Some(name) = typed_internal {
                // The internal tasks are the CLI's to run, not a user's to
                // name.
                errln!(
                    "error: unrecognized subcommand '{name}'\n\nFor more information, try '--help'."
                );
                return Ok(ExitCode::from(2));
            }
            let typed_argv = argv.clone();
            let argv = cmd.route_unrecognized_flags(&root_cmd, argv);
            let typed: Vec<String> = argv
                .iter()
                .map(|a| a.to_string_lossy().into_owned())
                .collect();

            let parsed = root_cmd.try_get_matches_from_mut(argv.clone());
            cli_step.finish();
            let matches = match parsed {
                Ok(m) => m,
                Err(err) => {
                    // No task to record a stop for: the command line names
                    // none, or one a config that never ran would have added.
                    if let Some(exit) = settled_startup_stop() {
                        unloadable.warn();
                        return Ok(report_stop(&exit));
                    }
                    // `--help`, `--version` and a bare `aspect` all land here:
                    // Clap renders them itself rather than failing, and none
                    // needs a task definition, so they still run degraded.
                    if is_display_only(&err) {
                        unloadable.warn();
                        let cmd_for_help = help_surface()?;
                        // `--help` rendered by the help surface, `--tui`
                        // listed (`with_tui_listed`).
                        let err = with_tui_listed(&cmd_for_help, argv.clone(), err);
                        // A bare `aspect` or `aspect <group>` is help asked
                        // for implicitly: print it to stdout, the stream the
                        // help layout is measured on, rather than where Clap
                        // sends it, keeping Clap's exit code.
                        if err.kind()
                            == clap::error::ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand
                            && let cmd::HelpFor::Show(help) = cmd::help_for(
                                &cmd_for_help,
                                &cmd::typed_command_path(&cmd_for_help, &typed),
                            )
                        {
                            print_clap_error(&help);
                        } else {
                            print_clap_error(&err);
                        }
                        return Ok(ExitCode::from(err.exit_code() as u8));
                    }
                    // Any other parse error was judged against a surface built
                    // from a workspace that did not fully load, so the command
                    // the user typed may be one of the tasks that went missing.
                    // The load failure explains that; Clap's does not.
                    if let Some(err) = unloadable.into_error() {
                        return Err(err);
                    }
                    let err = cmd::reword_unrecognized_command(err, &help_surface()?);
                    let err = cmd.reword_namespaced_value(&root_cmd, &typed_argv, err);
                    print_clap_error(&err);
                    return Ok(ExitCode::from(err.exit_code() as u8));
                }
            };

            // A stop that came by now runs nothing more: the task the
            // command names, if it names one, is recorded as stopped.
            if let Some(exit) = settled_startup_stop() {
                unloadable.warn();
                let names_a_task = !matches
                    .subcommand_name()
                    .is_some_and(cmd::is_builtin_command)
                    && cmd::group_without_task(&matches).is_none();
                return match names_a_task.then(|| cmd.dispatch(matches)) {
                    Some(Ok(dispatch)) => record_stopped(&mut mpe, &cmd, &dispatch, &exit),
                    _ => Ok(report_stop(&exit)),
                };
            }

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
                    // Integrations parse the first line as a bare version.
                    outln!("{}", cargo_pkg_display_version());
                    if let Ok(v) = std::env::var("ASPECT_LAUNCHER_VERSION") {
                        outln!("aspect launcher {v}");
                    }
                    return Ok(ExitCode::SUCCESS);
                }
                Some(cmd::HELP_COMMAND) => {
                    let path: Vec<String> = matches
                        .subcommand_matches(cmd::HELP_COMMAND)
                        .and_then(|m| m.get_many::<String>(cmd::HELP_PATH_ARG))
                        .map(|names| names.cloned().collect())
                        .unwrap_or_default();
                    let mut cmd_for_help = help_surface()?;
                    if path.is_empty() {
                        print_clap_output(&cmd_for_help.render_help(), ClapStream::Stdout);
                        return Ok(ExitCode::SUCCESS);
                    }
                    match cmd::help_for(&cmd_for_help, &path) {
                        cmd::HelpFor::Show(err) => {
                            print_clap_error(&err);
                            return Ok(ExitCode::from(err.exit_code() as u8));
                        }
                        cmd::HelpFor::Routed(routed) => {
                            if let Some(feature) = routed.subcommand_matches(cmd::FEATURE_COMMAND) {
                                let name = feature.get_one::<String>("name").map(String::as_str);
                                return Ok(cmd.print_feature_help(&cli_version, name));
                            }
                            print_clap_output(&cmd_for_help.render_help(), ClapStream::Stdout);
                            return Ok(ExitCode::SUCCESS);
                        }
                    }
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

            // A group, or the root, given only the CLI's own options prints
            // its help, as a bare group or a bare `aspect` does, with Clap's
            // exit code for that.
            if let Some(path) = cmd::group_without_task(&matches) {
                if let cmd::HelpFor::Show(help) = cmd::help_for(&help_surface()?, &path) {
                    print_clap_error(&help);
                }
                return Ok(ExitCode::from(2));
            }

            // The parse surface draws the same usage line as the help one.
            if let Err(err) = cmd.feature_flag_conflict(&mut root_cmd, &matches) {
                print_clap_error(&err);
                return Ok(ExitCode::from(err.exit_code() as u8));
            }
            let mut dispatch = step("dispatch", || cmd.dispatch(matches))?;

            // A bridged child asked to run a task that needs the terminal
            // (`task(display = "terminal")`) runs nothing: the TUI gives the
            // terminal to it instead.
            #[cfg(unix)]
            if bridged() && cmd.tasks[dispatch.task_id].display() == TaskDisplay::Terminal {
                axl_runtime::engine::bridge::refuse_for_terminal();
                return Ok(ExitCode::SUCCESS);
            }

            // A bridged run's record says how the TUI shows it. A task that
            // asks for its run view from its start (`task(display =
            // "view")`) says so first, as a build says it at its start.
            // `--tui` means nothing to a bridged child.
            #[cfg(unix)]
            if bridged() {
                let display = cmd.tasks[dispatch.task_id].display();
                axl_runtime::engine::bridge::set_task_display(display.as_str());
                if display == TaskDisplay::View {
                    let _ = axl_runtime::engine::bridge::send(serde_json::json!({"t": "view"}));
                }
            }

            // `--tui` (or `console.tui` set to `auto`) runs the command as the TUI's
            // first run, where the TUI can take the terminal.
            let tui_opens =
                !cmd.tasks[dispatch.task_id].internal() && tui_takes_command(&cmd, &dispatch);
            if tui_opens {
                let mut with_internal =
                    match cmd.build_with(&cli_version, true, cmd::Surface::Parse) {
                        Ok(with_internal) => with_internal,
                        Err(err) => return record_stop_or(&mut mpe, &cmd, &dispatch, err.into()),
                    };
                let typed = args();
                let mut tui_argv: Vec<std::ffi::OsString> = vec![
                    typed[0].clone(),
                    TUI_COMMAND.into(),
                    tui_command_words_arg(&cmd, &cli_version),
                    "--".into(),
                ];
                tui_argv.extend(typed[1..].iter().cloned());
                let tui = with_internal
                    .try_get_matches_from_mut(tui_argv)
                    .map_err(|err| anyhow::anyhow!("the terminal UI could not be started: {err}"))
                    .and_then(|matches| Ok(step("dispatch", || cmd.dispatch(matches))?));
                dispatch = match tui {
                    Ok(tui) => tui,
                    Err(err) => return record_stop_or(&mut mpe, &cmd, &dispatch, err),
                };
            }

            note_task_command_line_and_secrets(&mpe, &cmd, dispatch.task_id);

            // A bridged run whose TUI was gone before it began: nothing
            // would watch it, so nothing of it runs (no feature, no Bazel),
            // its record ended as a stop would end it.
            #[cfg(unix)]
            if PARENT_GONE_AT_START.load(std::sync::atomic::Ordering::SeqCst) {
                mpe.record_unstarted(
                    dispatch.task_id,
                    dispatch.task_name.clone(),
                    dispatch.task_uuid.clone(),
                    130,
                    None,
                )
                .map_err(anyhow::Error::from)?;
                errln!("aspect-cli: the TUI that started this run is gone; not running it");
                return Ok(ExitCode::from(130));
            }

            if let Some(exit) = settled_startup_stop() {
                return record_stopped(&mut mpe, &cmd, &dispatch, &exit);
            }

            // Resolve the `Console` feature's templates before anything is
            // printed, so they frame the whole run. Templates it cannot use
            // are a config error.
            let console =
                match mpe.resolve_console(dispatch.task_id, &dispatch.task_name, |f, h| {
                    dispatch.feature_args(f, h)
                }) {
                    Ok(console) => console,
                    Err(e) => {
                        let err = anyhow::Error::from(e).context(ConfigError);
                        return record_stop_or(&mut mpe, &cmd, &dispatch, err);
                    }
                };

            // Print the "Running <task>" header before feature
            // implementations run so any diagnostic output from feature
            // initialization (auth WARNINGs, tip blocks, etc.) is
            // framed by the header.
            if let Err(e) = mpe.print_running_task_header(
                &console,
                dispatch.task_id,
                &dispatch.task_name,
                dispatch.task_name_meaningful,
                machine_output(&cmd, &dispatch).is_some(),
            ) {
                return record_stop_or(&mut mpe, &cmd, &dispatch, e.into());
            }

            let internal_task = cmd.tasks[dispatch.task_id].internal();
            // Phase 3: run enabled feature impls. An internal task (the TUI)
            // runs none, and none of the hooks config files registered: its
            // screen is all it shows, and the runs it shows are child CLIs
            // that run their own.
            let features = if internal_task {
                mpe.drop_task_hooks();
                Ok(())
            } else {
                time("features", || {
                    mpe.execute_features_with_args(|f, h| dispatch.feature_args(f, h))
                })
            };
            if let Err(e) = features {
                return record_stop_or(&mut mpe, &cmd, &dispatch, e.into());
            }

            // Phase 3.5: install exporters from any registered via
            // `ctx.telemetry.exporters.add(...)`. Replays buffered spans
            // and logs to them before phase 4 starts emitting task traces.
            // No-op (and disables further OTel work for the rest of the run)
            // if no exporter was registered.
            // None for an internal task: the TUI's runs are its children's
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
                                 {owner}; redirecting it to stderr."
                            );
                            file.destination = FileDestination::Stderr;
                        }
                    }
                }
            }
            if let Err(err) = step("exporters", || trace::install_late_exporters(exporters)) {
                return record_stop_or(&mut mpe, &cmd, &dispatch, err);
            }

            report_startup(root_span, &dispatch.task_kind);

            // Phase 4: execute the selected task, unless a stop came first:
            // one from here on is the task's.
            enter_stage(StartupStage::Task);
            if let Some(exit) = settled_startup_stop() {
                return record_stopped(&mut mpe, &cmd, &dispatch, &exit);
            }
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

    // Until the task ends, the main thread runs again for any thread that
    // asks it to (`cancellation::wait_for_main_thread_signal_handlers`).
    let joined = loop {
        tokio::select! {
            joined = &mut out => break joined,
            Some(done) = asked.recv() => {
                let _ = done.send(());
            }
        }
    };
    let result = match joined {
        Ok(result) => result,
        Err(err) => {
            axl_runtime::engine::release_terminal();
            // Only reached where a panic unwinds; a release build aborts on
            // one, leaving its temp console folders to `aspect gc`.
            axl_runtime::engine::temp_console::end();
            panic!("{:?}", err)
        }
    };
    // A full-screen feature that did not give the terminal back.
    axl_runtime::engine::release_terminal();
    // Cleanup the task left running, and a Bazel client a stop never
    // reached, get their stop sequences, and the exit window to finish
    // them; past it, say so and leave.
    if !axl_runtime::engine::wind_down(Signals::global(), exit_drain()).await {
        errln!(
            "aspect-cli: some child processes were still stopping after {}s",
            exit_drain().as_secs()
        );
    }
    // What children's pipes still carry (a grandchild holding one), passed
    // on: after the wind-down, which stops a grandchild in a waited cleanup
    // child's group rather than leaving it to hold this wait to its bound.
    axl_runtime::engine::finish_forwarders();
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
            Some(failure) => format!("{}; fix that first", failure.path.display()),
            None => "the failures above; fix those first".to_owned(),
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
    subcommand.is_some_and(cmd::is_identity_command)
}

/// The internal command (`cmd::INTERNAL_COMMAND_PREFIX`) that runs the
/// terminal UI, the full screen that runs tasks as its children
/// (`@aspect//private/task/tui.axl`): a bare `aspect` ([`opens_tui_bare`]), or a command it
/// runs first ([`tui_takes_command`]), which it is given after a `--`.
const TUI_COMMAND: &str = "__tui";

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

/// The command line as the process got it, set once by `main`.
static RAW_ARGS: std::sync::OnceLock<Vec<std::ffi::OsString>> = std::sync::OnceLock::new();

/// The command line as the process got it, `--tui` still in it.
fn raw_args() -> &'static [std::ffi::OsString] {
    RAW_ARGS.get().map_or(&[], Vec::as_slice)
}

/// The command line, `--tui` taken out ([`strip_tui`]), and what
/// it said, set once by `main`.
static ARGS: std::sync::OnceLock<(Vec<std::ffi::OsString>, Option<bool>)> =
    std::sync::OnceLock::new();

/// The command line as the CLI reads it: `--tui` taken out.
fn args() -> &'static [std::ffi::OsString] {
    &ARGS.get().expect("main sets the arguments").0
}

/// What `--tui` said, the last of them: None when not given.
fn tui_flag() -> Option<bool> {
    ARGS.get().and_then(|(_, flag)| *flag)
}

/// The Bazel flags that take their value as the next argument (`-c opt`,
/// `--test_arg x`), read from the table the `args.passthrough()` buckets
/// use (`bazel/value_flags.axl`): its quoted flags, startup ones included.
fn bazel_value_flags() -> &'static std::collections::HashSet<&'static str> {
    static FLAGS: std::sync::OnceLock<std::collections::HashSet<&'static str>> =
        std::sync::OnceLock::new();
    FLAGS.get_or_init(|| {
        include_str!("builtins/aspect/bazel/value_flags.axl")
            .lines()
            .filter_map(|line| line.trim().strip_prefix('"')?.strip_suffix("\","))
            .filter(|flag| flag.starts_with('-'))
            .collect()
    })
}

/// Take `--tui`, `--tui=true` and `--tui=false` out of `argv`,
/// anywhere after the program and before a `--`, and what the last of them
/// said. Taken out before Clap sees them, so no task's argument and no
/// feature's shorthand can be named so, and Clap declares `--tui` on its
/// help surface alone ([`cmd::Surface`]). Any other value is an error. One
/// right after a Bazel flag that takes its value as the next argument
/// ([`bazel_value_flags`]: `--test_arg --tui`) is that flag's value, and
/// stays, reaching the task as typed. That table is the builtin one: a
/// repository's `args.bazel_value_flags` override is not read here, as no
/// config has run yet, so a flag only it adds does not keep a `--tui`
/// after it. The table is read for every task, a repository's own
/// included: a `--tui` after a task flag spelled as a Bazel value flag
/// (`-c`) is that flag's value too. A `--` ends the strip even where it is
/// such a flag's value (`--test_arg --`): nothing after it is taken out.
fn strip_tui(
    argv: Vec<std::ffi::OsString>,
) -> Result<(Vec<std::ffi::OsString>, Option<bool>), String> {
    let (taken, flag) = tui_flag_positions(&argv)?;
    let kept = argv
        .into_iter()
        .enumerate()
        .filter(|(i, _)| !taken.contains(i))
        .map(|(_, a)| a)
        .collect();
    Ok((kept, flag))
}

/// The positions of the words [`strip_tui`] takes out of `argv`, and what
/// the last of them said.
fn tui_flag_positions(argv: &[std::ffi::OsString]) -> Result<(Vec<usize>, Option<bool>), String> {
    let mut flag = None;
    let mut taken = vec![];
    let mut ours = true;
    // Whether the argument is the value of the Bazel flag before it.
    let mut a_value = false;
    for (i, arg) in argv.iter().enumerate() {
        if i == 0 || !ours {
            continue;
        }
        let text = arg.to_string_lossy();
        if text == "--" {
            ours = false;
        } else if std::mem::take(&mut a_value) {
            // Kept as it is.
        } else if text == "--tui" {
            flag = Some(true);
            taken.push(i);
        } else if let Some(value) = text.strip_prefix("--tui=") {
            flag = Some(match value {
                "true" => true,
                "false" => false,
                _ => return Err("--tui takes true or false".into()),
            });
            taken.push(i);
        } else {
            a_value = bazel_value_flags().contains(text.as_ref());
        }
    }
    Ok((taken, flag))
}

/// The smallest terminal the TUI draws in.
const SCREEN_MIN: (i32, i32) = (40, 12);

/// Whether the TUI can take the terminal ([`screen_check`]).
#[derive(Debug, Clone, PartialEq, Eq)]
enum ScreenCheck {
    /// It can: an interactive terminal of [`SCREEN_MIN`] at least.
    Open,
    /// Not here, for a reason nobody asking for it needs told: stdin,
    /// stdout or stderr is not a terminal, `CI` is set, or the terminal
    /// gives no size (a background job, `script`, `ssh -tt`).
    Silent,
    /// Not here, for the reason given, which `--tui` is told of.
    Note(String),
}

/// [`ScreenCheck`] for this process, judged once: whether the TUI's tasks
/// load ([`tui_may_open`]) and whether it opens ([`opens_tui_bare`],
/// [`tui_takes_command`]) read the same answer, however the terminal
/// changes between them.
fn screen_check() -> &'static ScreenCheck {
    use std::io::IsTerminal;
    static CHECK: std::sync::OnceLock<ScreenCheck> = std::sync::OnceLock::new();
    CHECK.get_or_init(|| {
        screen_check_of(
            |name| std::env::var_os(name),
            [
                std::io::stdin().is_terminal(),
                std::io::stdout().is_terminal(),
                std::io::stderr().is_terminal(),
            ],
            axl_runtime::engine::terminal_size(),
        )
    })
}

/// The `console.tui` setting, the user's `config.json`'s over the
/// repository's ([`axl_runtime::config_json::tui_mode`]), read once,
/// as [`screen_check`] is, so a config edit between the TUI's tasks loading
/// and the command running changes neither. `Off` in a bridged child,
/// which never opens the TUI: the file is not read, so a bad value is
/// warned about by the TUI that started it alone, not in every run it
/// starts.
fn tui_mode() -> axl_runtime::config_json::TuiMode {
    use axl_runtime::config_json::TuiMode;
    static MODE: std::sync::OnceLock<TuiMode> = std::sync::OnceLock::new();
    *MODE.get_or_init(|| {
        if bridged() {
            TuiMode::Off
        } else {
            axl_runtime::config_json::tui_mode()
        }
    })
}

/// [`ScreenCheck`] for an environment read through `var`, whether stdin,
/// stdout and stderr are terminals, and the terminal's size: [`Silent`]
/// first, then a [`Note`] for a coding agent running this
/// ([`axl_runtime::agent`]), `TERM` unset or `dumb`, or a terminal under
/// [`SCREEN_MIN`].
///
/// [`Silent`]: ScreenCheck::Silent
/// [`Note`]: ScreenCheck::Note
fn screen_check_of(
    var: impl Fn(&str) -> Option<std::ffi::OsString>,
    ttys: [bool; 3],
    size: Option<(i32, i32)>,
) -> ScreenCheck {
    let ci = var("CI").filter(|v| !v.is_empty());
    if ttys.contains(&false) || axl_runtime::ci::ci_value_marks_ci(ci) {
        return ScreenCheck::Silent;
    }
    let Some((cols, rows)) = size else {
        return ScreenCheck::Silent;
    };
    if axl_runtime::agent::detected(&var) {
        return ScreenCheck::Note("a coding agent is running this".into());
    }
    match var("TERM") {
        None => return ScreenCheck::Note("TERM is not set".into()),
        Some(t) if t.is_empty() => return ScreenCheck::Note("TERM is not set".into()),
        Some(t) if t == "dumb" => return ScreenCheck::Note("TERM is dumb".into()),
        Some(_) => {}
    }
    if cols < SCREEN_MIN.0 || rows < SCREEN_MIN.1 {
        return ScreenCheck::Note(format!(
            "the terminal is {cols}x{rows}, under {}x{}",
            SCREEN_MIN.0, SCREEN_MIN.1
        ));
    }
    ScreenCheck::Open
}

/// Whether this run may open the TUI, judged before any AXL loads, so its
/// task files (and all they load) cost only a run that may run it
/// (`MultiPhaseEval::load_internal_tasks`): no bridged child, no
/// `--tui=false`, a terminal the TUI can take ([`screen_check`]), and a
/// bare `aspect`, `--tui`, or `console.tui` set to `auto`. Where it is
/// false, neither [`opens_tui_bare`] nor [`tui_takes_command`] opens it.
fn tui_may_open() -> bool {
    use axl_runtime::config_json::TuiMode;
    let flag = tui_flag();
    if flag == Some(false) || !tui_can_open() {
        return false;
    }
    args().len() == 1 || flag == Some(true) || tui_mode() == TuiMode::Auto
}

/// Whether the TUI asks the terminal's background itself, so the run's
/// theme does not: a bare `aspect` that may open it, decided before the
/// theme is first looked up (if the TUI then cannot open, as after a config
/// error, the help printed instead is not asked). A command (`--tui`, or
/// one `console.tui` set to `auto` sends to the TUI) is known to
/// open it only once parsed, which is after the first theme lookup, and the
/// TUI may yet refuse it; its run asks as a plain one would, and the TUI
/// reads that answer rather than asking again.
fn tui_asks_background() -> bool {
    args().len() == 1 && tui_may_open()
}

/// Whether a bare `aspect` opens the TUI: not `--tui=false` (whatever the
/// `console.tui`), every file loaded (`loaded`), and a terminal the TUI
/// can take ([`screen_check`]). Else it prints the help, after one line
/// on stderr saying why on a terminal ([`ScreenCheck::Note`]'s reason, or
/// a task or config file that did not load): `ignored --tui: <reason>`
/// when `--tui` asked for it, else `the TUI did not open: <reason>`. Off
/// a terminal or on CI ([`ScreenCheck::Silent`]) it says nothing.
fn opens_tui_bare(loaded: bool) -> bool {
    let flag = tui_flag();
    if bridged() || flag == Some(false) {
        return false;
    }
    let why = match screen_check() {
        ScreenCheck::Open if loaded => return true,
        ScreenCheck::Open => "a task or config file did not load".to_owned(),
        ScreenCheck::Note(reason) => reason.clone(),
        ScreenCheck::Silent => return false,
    };
    if flag == Some(true) {
        errln!("ignored --tui: {why}");
    } else {
        errln!("the TUI did not open: {why}");
    }
    false
}

/// Whether the TUI runs the task `dispatch` selected, as its first run:
/// wanted (`--tui`, else `console.tui` set to `auto`,
/// [`axl_runtime::config_json::tui_mode`], for a task that keeps history),
/// this process no bridged child, the run's output no program's
/// ([`machine_output`]), the task not one that needs the terminal
/// (`task(display = "terminal")`), and a terminal the TUI can take
/// ([`screen_check`]). Else the task runs as it would without the flag:
/// `--tui` given says why in one line (`ignored --tui: ...`) where
/// a reason is worth telling.
fn tui_takes_command(cmd: &Cmd<'_, '_>, dispatch: &cmd::Dispatch) -> bool {
    use axl_runtime::config_json::TuiMode;
    if bridged() {
        return false;
    }
    let flag = tui_flag();
    let task = cmd.tasks[dispatch.task_id];
    let wanted = flag.unwrap_or_else(|| task.keep_history() && tui_mode() == TuiMode::Auto);
    if !wanted {
        return false;
    }
    if let Some(why) = machine_output(cmd, dispatch) {
        if flag.is_some() {
            errln!("ignored --tui: {why}");
        }
        return false;
    }
    if task.display() == TaskDisplay::Terminal {
        if flag.is_some() {
            let words: Vec<&str> = task
                .group()
                .iter()
                .map(String::as_str)
                .chain([dispatch.task_kind.as_str()])
                .collect();
            errln!(
                "ignored --tui: aspect {} needs the terminal",
                words.join(" ")
            );
        }
        return false;
    }
    match screen_check() {
        ScreenCheck::Open => true,
        ScreenCheck::Note(reason) => {
            if flag.is_some() {
                errln!("ignored --tui: {reason}");
            }
            false
        }
        ScreenCheck::Silent => false,
    }
}

/// Why the run of the task `dispatch` selected writes for a program rather
/// than a screen, if it does: `--output=json` asked of a task that takes
/// `--output` itself (to any other, such as `build`, it is Bazel's flag),
/// or a task whose stdout is a protocol ([`stdout_protocol_owner`]).
fn machine_output(cmd: &Cmd<'_, '_>, dispatch: &cmd::Dispatch) -> Option<String> {
    if cmd.task_takes_flag(dispatch.task_id, "output")
        && wants_json_output(
            args()
                .iter()
                .skip(1)
                .map(|a| a.to_string_lossy().into_owned()),
        )
    {
        return Some("--output=json writes for a program".into());
    }
    stdout_protocol_owner(&dispatch.task_kind).map(str::to_owned)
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

/// `err`, Clap's help for `argv` (or its version), as the help surface
/// (`help`, [`cmd::Surface::Help`]) renders it: with `--tui` listed, which
/// the parse surface does not declare. `err` itself where that surface does
/// not render help for `argv` too.
fn with_tui_listed(
    help: &clap::Command,
    argv: Vec<std::ffi::OsString>,
    err: clap::Error,
) -> clap::Error {
    if err.kind() == clap::error::ErrorKind::DisplayVersion {
        return err;
    }
    match help.clone().try_get_matches_from_mut(argv) {
        Err(shown) if is_display_only(&shown) => shown,
        _ => err,
    }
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
    // Before any handler of the CLI's own: what `exec()` passes on.
    #[cfg(unix)]
    axl_runtime::engine::note_inherited_dispositions();
    read_display_mark();
    read_typed();
    read_tui_open();
    #[cfg(unix)]
    read_bridge();
    // The values typed variables gave the run are its secrets from the
    // start: before a parse error or anything else can show one.
    if let Some(typed) = TYPED.get() {
        axl_runtime::out::add_secrets(typed.values.iter().cloned());
    }
    let raw: Vec<std::ffi::OsString> = std::env::args_os().collect();
    let _ = RAW_ARGS.set(raw.clone());
    let args = match strip_tui(raw) {
        Ok(args) => args,
        Err(message) => {
            // A bridged child's TUI gets the error as a CLI line, then the
            // run's end: stopped where a Ctrl+C already reached this process.
            // No handler is installed yet, so that is a SIGINT still held
            // blocked for it (a SIGTERM or a hangup would have ended the
            // process before here).
            axl_runtime::engine::route_cli_output();
            errln!("error: {message}");
            #[cfg(unix)]
            axl_runtime::engine::bridge::finish_by(
                None,
                2,
                axl_runtime::engine::cancellation::blocked_stop_pending(),
                None,
            );
            return ExitCode::from(2);
        }
    };
    let _ = ARGS.set(args);
    axl_runtime::engine::set_tui_can_open(tui_can_open());
    if tui_asks_background() {
        axl_runtime::theme::leave_background_to_the_tui();
    }
    axl_runtime::engine::history::set_tui_refusal_reason(tui_refusal_reason());
    axl_runtime::startup::mark_process_start();
    axl_runtime::out::copy_axl_output();
    axl_runtime::engine::route_cli_output();
    // Install before any other machinery, so fatal-signal reporting covers
    // everything after it (see the `crash_handler` module docs).
    crash_handler::install();
    install_allocator_error_handler();
    set_default_purge_delay();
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

    // The bootstrap's warming restore runs as root while the caches it clears
    // are unsafe to read (see `warming_restore`).
    {
        let args: Vec<std::ffi::OsString> = std::env::args_os().collect();
        if warming_restore::is_invocation(&args) {
            return warming_restore::run(&args[2..]);
        }
    }
    // Likewise the warming archiver (see `warming_archive`).
    if warming_archive::is_invocation() {
        return warming_archive::run();
    }

    let result = exit_after_startup_stop(run());
    // A run that ended before its configs ran still says what was wrong
    // with the theme.
    axl_runtime::theme::flush_warnings();
    let code = exit_code(result);
    // The TUI gets what is left of this run's output, and its end, last.
    #[cfg(unix)]
    axl_runtime::engine::bridge::finish(true, exit_code_value(code));
    code
}

/// The number `code` exits with. `ExitCode` keeps it private, but compares:
/// every code this process exits with is made from a `u8`.
fn exit_code_value(code: ExitCode) -> u8 {
    (0..=u8::MAX)
        .find(|&n| ExitCode::from(n) == code)
        .unwrap_or(1)
}

/// The exit code `result`, the run's, ends the process with, after printing
/// its error, if any.
fn exit_code(result: Result<ExitCode, anyhow::Error>) -> ExitCode {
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
                if wants_json_output(
                    args()
                        .iter()
                        .skip(1)
                        .map(|a| a.to_string_lossy().into_owned()),
                ) {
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

/// How long a bridged child (a run the TUI shows) still stopping is waited
/// for, from when it was asked to stop: its own ladder, [`body_grace`] and
/// [`exit_drain`], and a margin for its end to be read, so it ends its
/// record itself rather than being killed mid-way ([`bridged_until`]).
fn bridged_grace(on_ci: bool) -> Duration {
    body_grace(on_ci) + exit_drain() + Duration::from_secs(2)
}

/// When the body's end stops waiting for the bridged children still alive
/// after this process's signal at `signalled`: the latest of each one's
/// [`bridged_grace`], counted from when the task first asked it to stop
/// (the TUI's SIGINT, sent once its loop sees the signal, or an earlier
/// Ctrl+C of the run), as its ladder is, or from `signalled` for one not
/// asked yet.
fn bridged_until(
    asked: &[Option<std::time::Instant>],
    signalled: tokio::time::Instant,
    on_ci: bool,
) -> tokio::time::Instant {
    asked
        .iter()
        .map(|at| at.map_or(signalled, tokio::time::Instant::from_std))
        .max()
        .unwrap_or(signalled)
        + bridged_grace(on_ci)
}

/// The body's grace when nothing was bound to the root at the signal: a task
/// at a prompt or in a pure computation has nothing to wait for.
const PROMPT_GRACE: Duration = Duration::from_secs(1);

/// The longest a stop that came before the task began waits for the
/// children start-up bound to the root (a config's, a feature's) to end
/// before start-up is ended: past their SIGTERM rung
/// ([`axl_runtime::engine::children::CHILD_GRACE`]), with a margin for it
/// to land.
const STARTUP_CHILD_WAIT: Duration =
    Duration::from_millis(axl_runtime::engine::children::CHILD_GRACE.as_millis() as u64 + 500);

/// How long start-up is still given, once the children it bound to the root
/// are gone (at once, where it had none, or the stop ended them as it came),
/// before a stop that came before the task began ends it: for a config's
/// wait on one of them to return how it ended rather than as the stop.
const STARTUP_CHILD_SETTLE: Duration = Duration::from_millis(100);

/// How long a second stop before the task began waits for start-up to
/// record the run while it is still loading (a fetch, a module's own
/// code), which may not reach a step for a while; past loading it gets what
/// is left of the exit window from start-up's end.
const SECOND_STOP_LOADING_WAIT: Duration = Duration::from_secs(1);

/// How long a stop waits for a run starting the program it hands itself
/// over to (`exec()`) to have it running, or to fail to: a spawn takes
/// far less.
#[cfg(unix)]
const HANDING_OVER_WAIT: Duration = Duration::from_millis(500);

/// How long a forced exit waits for the runs the TUI shows (bridged
/// children) to end on the second signal passed to them, each writing its
/// record's end (at most 500 ms, `history::end_forced`), before the
/// backstop kills them.
const BRIDGED_END_WAIT: Duration = Duration::from_millis(600);

/// How long, once the task has ended or the second signal has arrived, the
/// children still stopping and the task's defers (the BES sink drain, whose
/// own window in `build_events.axl` must fit inside this) get before the
/// process exits regardless.
fn exit_drain() -> Duration {
    Duration::from_secs(4)
}

/// A pause before the signal watcher records the first stop, from
/// `ASPECT_TEST_SIGNAL_WATCHER_DELAY_MS` (at most 1 s): for tests, to widen
/// the window in which the signal handler has noted a stop
/// ([`axl_runtime::engine::cancellation::note_stop`]) and the root is not
/// yet cancelled, which a loaded machine opens by chance.
fn signal_watcher_test_delay() -> Option<Duration> {
    test_delay("ASPECT_TEST_SIGNAL_WATCHER_DELAY_MS")
}

/// A pause at the start of the handler of a stop (SIGINT or SIGTERM), from
/// `ASPECT_TEST_SIGNAL_HANDLER_DELAY_MS` (at most 1 s): for tests, to hold
/// up the handling of a stop as a loaded machine holds up the thread it is
/// delivered to, before anything notes it.
#[cfg(unix)]
fn signal_handler_test_delay() -> Option<Duration> {
    test_delay("ASPECT_TEST_SIGNAL_HANDLER_DELAY_MS")
}

/// A pause at the start of the hook that notes a stop (SIGINT or SIGTERM)
/// and its sender, which runs after tokio's part of the handler has woken
/// the signal watcher, from `ASPECT_TEST_SIGNAL_ORIGIN_DELAY_MS` (at most
/// 1 s): for tests, as a loaded machine can preempt the thread the stop is
/// delivered to between the two.
#[cfg(unix)]
fn signal_origin_test_delay() -> Option<Duration> {
    test_delay("ASPECT_TEST_SIGNAL_ORIGIN_DELAY_MS")
}

/// The pause `var` asks for, in milliseconds, at most 1 s.
fn test_delay(var: &str) -> Option<Duration> {
    std::env::var(var)
        .ok()
        .and_then(|ms| ms.parse::<u64>().ok())
        .map(|ms| Duration::from_millis(ms.min(1000)))
}

/// How long the signal watcher waits for the hook that notes a stop's
/// sender to run, once tokio's part of the handler has woken it. A stop that
/// lands after the streams are installed and before the hook is never
/// counted, so it waits this long and reads as the terminal's.
#[cfg(unix)]
const ORIGIN_HOOK_WAIT: Duration = Duration::from_secs(1);

/// Where the CLI is in its run, for a stop: one that comes before the task
/// begins ends the run at once and is recorded with the stage it came in
/// (`stopped_in` in the task's record).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
enum StartupStage {
    /// Reading the AXL files and discovering the tasks (phase 1, and what
    /// leads to it).
    Load = 1,
    /// Running the `config.axl` files (phase 2).
    Configs = 2,
    /// From the configs until the task begins: reading the command line and
    /// running the features (phase 3).
    Features = 3,
    /// The task itself (phase 4): start-up is over.
    Task = 4,
}

impl StartupStage {
    fn from_u8(n: u8) -> Option<StartupStage> {
        match n {
            1 => Some(StartupStage::Load),
            2 => Some(StartupStage::Configs),
            3 => Some(StartupStage::Features),
            4 => Some(StartupStage::Task),
            _ => None,
        }
    }

    /// The stage's name in a record's `stopped_in`; None once the task
    /// began.
    fn name(self) -> Option<&'static str> {
        match self {
            StartupStage::Load => Some("load"),
            StartupStage::Configs => Some("configs"),
            StartupStage::Features => Some("features"),
            StartupStage::Task => None,
        }
    }
}

/// The stage the run is in ([`enter_stage`]).
static STAGE: AtomicU8 = AtomicU8::new(StartupStage::Load as u8);

/// The stage the first stop came in ([`note_stop_stage`]), 0 for none yet.
static STOP_STAGE: AtomicU8 = AtomicU8::new(0);

/// Set once start-up has ended a run a stop reached before its task began:
/// its record written, when it has one ([`record_stopped`]), or its stop
/// reported ([`report_stop`]). The backstop waits for it on a second stop.
static STOPPED_RUN_ENDED: AtomicBool = AtomicBool::new(false);

/// Set while start-up records a run a stop reached before its task began
/// ([`record_stopped`]): on a second stop the backstop waits for it, within
/// the exit window from start-up's end.
static RECORDING_STOP: AtomicBool = AtomicBool::new(false);

fn enter_stage(stage: StartupStage) {
    STAGE.store(stage as u8, Ordering::SeqCst);
}

/// The stage the run is in.
fn current_stage() -> StartupStage {
    StartupStage::from_u8(STAGE.load(Ordering::SeqCst)).unwrap_or(StartupStage::Load)
}

/// Note the stage the run is in as the one the first stop came in. Called
/// by the signal handler as the stop lands, and again by the signal watcher
/// (a no-op then, but where no handler notes it). Async-signal-safe:
/// atomics alone.
fn note_stop_stage() {
    let _ = STOP_STAGE.compare_exchange(
        0,
        STAGE.load(Ordering::SeqCst),
        Ordering::SeqCst,
        Ordering::SeqCst,
    );
}

/// The stage the first stop came in, if one came.
fn stage_of_stop() -> Option<StartupStage> {
    StartupStage::from_u8(STOP_STAGE.load(Ordering::SeqCst))
}

/// Whether the first stop came before the task began, as noted when it
/// landed ([`note_stop_stage`]).
fn stopped_in_startup() -> bool {
    stage_of_stop().is_some_and(|stage| stage != StartupStage::Task)
}

/// What the first stop asked for, by its signal as the signal handler
/// noted it ([`axl_runtime::engine::cancellation::first_stop_signal`]); None
/// where no handler noted one.
fn first_noted_kind() -> Option<SignalKind> {
    #[cfg(unix)]
    match axl_runtime::engine::cancellation::first_stop_signal() {
        libc::SIGINT => return Some(SignalKind::Interrupt),
        libc::SIGTERM | libc::SIGHUP => return Some(SignalKind::Terminate),
        _ => {}
    }
    None
}

/// What the first stop asked for: as the handler noted it
/// ([`first_noted_kind`]), or as the watcher recorded it where no handler
/// notes one.
fn first_stop_kind() -> SignalKind {
    first_noted_kind()
        .or_else(|| Signals::global().kind())
        .unwrap_or(SignalKind::Interrupt)
}

/// The exit a stop that came before the task began ends the run with, as
/// noted when it landed ([`stopped_in_startup`], [`first_stop_kind`]): 130
/// "interrupted", or 143 "terminated" for SIGTERM or a hangup. None without
/// one.
fn noted_startup_stop() -> Option<TaskExit> {
    stopped_in_startup().then(|| {
        let kind = first_stop_kind();
        TaskExit::new(kind.exit_code(), Some(kind.message().to_owned()))
    })
}

/// [`noted_startup_stop`], once a stop the signal handler noted has been
/// waited for until the watcher cancelled the root
/// ([`axl_runtime::engine::cancellation::settle_noted_stop`], at most 1s),
/// so what start-up spawned is stopping as it ends, and the exit's
/// wind-down waits for it. Start-up asks this after each step until the
/// task begins, and on every way out of its eval before it.
fn settled_startup_stop() -> Option<TaskExit> {
    axl_runtime::engine::cancellation::settle_noted_stop(Signals::global());
    noted_startup_stop()
}

/// Whether `exit`, the one an error that ended a step of start-up carries,
/// is the stop that came before the task began: its code and message are
/// the stop's ([`noted_startup_stop`]). Any other error (a config's own
/// `ctx.std.process.exit(130, "...")`, an rc Bazel would refuse) is the
/// run's end, stop or not.
fn is_startup_stop(exit: Option<TaskExit>) -> bool {
    exit.is_some_and(|exit| noted_startup_stop() == Some(exit))
}

/// The exit `err` carries, if it carries one.
fn exit_of(err: &anyhow::Error) -> Option<TaskExit> {
    TaskExit::from_anyhow(err, Signals::global())
}

/// End a run a stop reached before its task began, with no record: print
/// `exit`'s message as the task runner would, and return the code the run
/// exits with.
fn report_stop(exit: &TaskExit) -> ExitCode {
    exit.report_message();
    STOPPED_RUN_ENDED.store(true, Ordering::SeqCst);
    ExitCode::from(exit.code)
}

/// End the run of `dispatch`'s task, which a stop reached before it began:
/// `exit`'s message printed, and the run recorded as stopped (cancelled,
/// `exit`'s code, the stage the stop came in) with its command line,
/// nothing of the task run. The backstop waits while this runs
/// ([`RECORDING_STOP`]).
fn record_stopped(
    mpe: &mut MultiPhaseEval<'_, '_, '_>,
    cmd: &Cmd<'_, '_>,
    dispatch: &cmd::Dispatch,
    exit: &TaskExit,
) -> Result<ExitCode, anyhow::Error> {
    RECORDING_STOP.store(true, Ordering::SeqCst);
    exit.report_message();
    note_task_command_line_and_secrets(mpe, cmd, dispatch.task_id);
    let recorded = mpe.record_unstarted(
        dispatch.task_id,
        dispatch.task_name.clone(),
        dispatch.task_uuid.clone(),
        exit.code,
        stage_of_stop().and_then(StartupStage::name),
    );
    STOPPED_RUN_ENDED.store(true, Ordering::SeqCst);
    RECORDING_STOP.store(false, Ordering::SeqCst);
    recorded?;
    Ok(ExitCode::from(exit.code))
}

/// `err`, which ended start-up once the task it was for was known
/// (`dispatch`), unless it is the stop that came before the task began
/// ([`is_startup_stop`]): the run is then recorded as stopped
/// ([`record_stopped`]) instead.
fn record_stop_or(
    mpe: &mut MultiPhaseEval<'_, '_, '_>,
    cmd: &Cmd<'_, '_>,
    dispatch: &cmd::Dispatch,
    err: anyhow::Error,
) -> Result<ExitCode, anyhow::Error> {
    match settled_startup_stop() {
        Some(exit) if is_startup_stop(exit_of(&err)) => record_stopped(mpe, cmd, dispatch, &exit),
        _ => Err(err),
    }
}

/// The run's end as it left it (`result`), unless a stop came before the
/// task began and the run ended without running it: a command that ran no
/// task (printed a version, help) then exits with the stop's code, as does
/// an error that is the stop ([`is_startup_stop`]), the stop reported
/// unless start-up did already ([`STOPPED_RUN_ENDED`]). Any other error is
/// left as it is, to be printed with its own code. Runs once the runtime
/// and its signal watcher are gone, so it reads the stop as the handler
/// noted it ([`noted_startup_stop`]) and waits for nothing.
fn exit_after_startup_stop(
    result: Result<ExitCode, anyhow::Error>,
) -> Result<ExitCode, anyhow::Error> {
    if current_stage() == StartupStage::Task {
        return result;
    }
    let Some(exit) = noted_startup_stop() else {
        return result;
    };
    match result {
        Err(err) if !is_startup_stop(exit_of(&err)) => Err(err),
        _ if STOPPED_RUN_ENDED.load(Ordering::SeqCst) => Ok(ExitCode::from(exit.code)),
        _ => Ok(report_stop(&exit)),
    }
}

/// The task `task_id`'s command line for its record, as typed, without
/// `--tui`, and the run's secrets (its secret flags' values too, now its
/// flags are known), which everything it shows is redacted of, whether or
/// not it keeps a history entry.
fn note_task_command_line_and_secrets(
    mpe: &MultiPhaseEval<'_, '_, '_>,
    cmd: &Cmd<'_, '_>,
    task_id: usize,
) {
    let argv: Vec<String> = args()
        .iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    mpe.set_task_command_line(
        argv,
        cmd.secret_flags(task_id),
        cmd.value_short_flags(task_id),
    );
    mpe.set_task_typed(typed_for_record(raw_args()));
    axl_runtime::out::add_secrets(mpe.task_secret_values());
}

/// Record every Ctrl+C / SIGTERM into the run's cancellation state, and own
/// the escalation that no AXL code can defeat.
///
/// The first signal only cancels the root token: every child bound to it
/// starts stopping, and the AXL body is left to end on its own, its waits
/// returning as the children go. This task then gives the body a deadline:
/// [`body_grace`], or [`PROMPT_GRACE`] when nothing was bound to the root at
/// the signal (a prompt, a pure computation), since there is nothing to wait
/// for. A stop that came before the task began ([`stage_of_stop`]) has no
/// body to wait for: the deadline is the moment the children start-up bound
/// to the root (a config's, a feature's) are gone, and
/// [`STARTUP_CHILD_SETTLE`] more, so a config's wait on one usually returns
/// how it ended, and at most [`STARTUP_CHILD_WAIT`]; start-up then ends at
/// its next blocking call or evaluation step and records the run as stopped
/// ([`settled_startup_stop`]). Held, while a bridged child (the TUI's run)
/// is still stopping on its own ladder, until it is gone (and
/// [`PROMPT_GRACE`] more, for the body to see it) or [`bridged_grace`] has
/// passed since it was asked to stop ([`bridged_until`]). Past it the body
/// is ended at its next blocking call with 128 + the signal, hooks and
/// defers still running. Then, or on a second signal at any point, the
/// backstop: end a start-up a stop reached before its task began at once, if
/// it was not already, and give it what is left of the [`exit_drain`] from
/// that end to record the run ([`STOPPED_RUN_ENDED`]), or
/// [`SECOND_STOP_LOADING_WAIT`] while it is still loading, exiting with the
/// first stop's code (the one its record has); pass the signal on to the
/// runs the TUI shows (bridged children) and give them [`BRIDGED_END_WAIT`]
/// to end their records, kill every child still alive, end the task's record
/// as a stopped run (bounded, [`axl_runtime::engine::history::end_forced`]),
/// before what is left to pass on, and exit.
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
        let Some((first, origin, hangup)) = next_signal().await else {
            return;
        };
        note_stop_stage();
        // The stop the handler noted first, where two came at once and the
        // streams gave the other first: start-up reads that one too.
        let first = first_noted_kind().unwrap_or(first);
        if let Some(delay) = signal_watcher_test_delay() {
            tokio::time::sleep(delay).await;
        }
        let signals = Signals::global();
        signals.record(first, origin);
        errln!("aspect-cli: {}, stopping…", first.message());
        #[cfg(unix)]
        {
            use axl_runtime::engine::bridge;
            // A run starting the program it hands itself over to: which
            // path the stop takes waits until it runs, or could not start.
            let until = tokio::time::Instant::now() + HANDING_OVER_WAIT;
            while bridge::handing_over() && tokio::time::Instant::now() < until {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            if bridge::handed_over() {
                stop_with_handed_over(first, origin, hangup, signals.on_ci()).await;
            }
        }

        let before_task = stopped_in_startup();
        let grace = if before_task {
            Duration::ZERO
        } else if signals.had_children_at_stop() {
            body_grace(signals.on_ci())
        } else {
            PROMPT_GRACE
        };
        let signalled = tokio::time::Instant::now();
        let deadline = async {
            tokio::time::sleep(grace).await;
            if before_task {
                while signals.has_live_children()
                    && tokio::time::Instant::now() < signalled + STARTUP_CHILD_WAIT
                {
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
                tokio::time::sleep(STARTUP_CHILD_SETTLE).await;
            }
            if signals.has_live_bridged() {
                while signals.has_live_bridged()
                    && tokio::time::Instant::now()
                        < bridged_until(&signals.bridged_asked(), signalled, signals.on_ci())
                {
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
                // The body learns its run ended at its next look.
                tokio::time::sleep(PROMPT_GRACE).await;
            }
        };
        let mut forced_at = None;
        let kind = tokio::select! {
            kind = another_signal(first) => kind,
            _ = deadline => {
                // The body did not return on its own: end it, then give the
                // exit path (hooks, defers, draining) the exit window before
                // the backstop.
                signals.force();
                forced_at = Some(tokio::time::Instant::now());
                tokio::select! {
                    kind = another_signal(first) => kind,
                    _ = tokio::time::sleep(exit_drain()) => first,
                }
            }
        };
        if before_task {
            // A second stop before the task began ends start-up at once, if
            // the first had not yet. One recording the run, or past its
            // loading (and so at its next step), gets what is left of the
            // exit window from that end to write the record; one still
            // loading (a fetch, a module's own code) gets
            // [`SECOND_STOP_LOADING_WAIT`]. Asked again each time, as
            // start-up moves on.
            signals.force();
            let now = tokio::time::Instant::now();
            let window = forced_at.unwrap_or(now) + exit_drain();
            let loading_until = now + SECOND_STOP_LOADING_WAIT;
            loop {
                if STOPPED_RUN_ENDED.load(Ordering::SeqCst) {
                    break;
                }
                let now = tokio::time::Instant::now();
                let past_loading = RECORDING_STOP.load(Ordering::SeqCst)
                    || current_stage() >= StartupStage::Configs;
                if now >= window || (!past_loading && now >= loading_until) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }
        // A run stopped before its task began exits with the code its
        // record has, or would have had, the first stop's, whatever the
        // second was.
        let code = if before_task {
            first_stop_kind().exit_code()
        } else {
            kind.exit_code()
        };
        // The task does not end, so remove what its end would have, but for
        // the raw logs of the builds still running, named once stopped.
        let cut_off = axl_runtime::engine::temp_console::cut_off();
        #[cfg(unix)]
        kill_handed_over(kind.exit_code());
        // A run the TUI shows gets the second signal too, and a moment to
        // end its record as a stopped run's, before the backstop kills it.
        if signals.stop_bridged_again(kind) > 0 {
            let until = tokio::time::Instant::now() + BRIDGED_END_WAIT;
            while signals.has_live_bridged() && tokio::time::Instant::now() < until {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
        let killed = signals.kill_all(signals.on_ci());
        if killed > 0 {
            errln!("aspect-cli: killed {killed} child process(es) that were still running");
        }
        // The record's end first: what follows can take a while (output a
        // process left behind still holds, passed on for up to 2s), and a
        // TUI waiting on this run kills it well before that.
        axl_runtime::engine::history::end_forced(code);
        axl_runtime::engine::release_terminal();
        axl_runtime::engine::finish_forwarders();
        for log in axl_runtime::engine::temp_console::name_cut_off(cut_off) {
            errln!("Bazel's raw log: {}", log.display());
        }
        errln!("aspect-cli: exiting with code {code}");
        #[cfg(unix)]
        axl_runtime::engine::bridge::finish(false, code);
        std::process::exit(i32::from(code));
    });
}

/// A stop asked of a run that handed itself over to a program (`exec()` in
/// a bridged run; `bridge::handed_over_pid`), which this process waits on and
/// whose end is its own. A Ctrl+C or a SIGTERM reached the program as its
/// group's (the TUI signals its run's group, as a terminal does), and is
/// passed on where it did not ([`missed_by_program`]); a `hangup` is
/// passed on to it as SIGTERM. Either way the program is then continued
/// (SIGCONT, by the pass or `bridge::resume_handed_over`), so a program
/// stopped by a SIGSTOP or SIGTSTP sent to it acts on the stop rather than
/// holding it. The program gets [`bridged_grace`] to end; past it, or on a
/// second signal, it is killed with what is left in the run's group, its
/// own children among them, and the run ends with the signal's code,
/// whatever the kill did to the program (`bridge::end_handed_over`). A stop
/// that comes once the program has ended (its run passing on what it left)
/// takes this path too: the run ends with the program's code, as its record
/// says, and a second signal, or the grace running out, only ends that wait
/// sooner.
#[cfg(unix)]
async fn stop_with_handed_over(
    first: SignalKind,
    origin: SignalOrigin,
    hangup: bool,
    on_ci: bool,
) -> ! {
    use axl_runtime::engine::bridge;
    match first {
        SignalKind::Terminate if hangup || missed_by_program(bridge::handed_over_pid(), origin) => {
            if !bridge::pass_stop_once(libc::SIGTERM) {
                bridge::resume_handed_over();
            }
        }
        SignalKind::Interrupt if missed_by_program(bridge::handed_over_pid(), origin) => {
            if !bridge::pass_stop_once(libc::SIGINT) {
                bridge::resume_handed_over();
            }
        }
        SignalKind::Terminate | SignalKind::Interrupt => bridge::resume_handed_over(),
    }
    let kind = tokio::select! {
        kind = another_signal(first) => kind,
        _ = tokio::time::sleep(bridged_grace(on_ci)) => first,
    };
    axl_runtime::engine::bridge::end_handed_over(kind.exit_code());
}

/// Whether `program`, the one a run handed itself over to, did not get the
/// SIGINT this process got from `origin`: one sent to this process alone,
/// or a program in a process group other than this process's (its command
/// chose one, or it made its own), which a SIGINT to this process's group
/// does not reach.
#[cfg(unix)]
fn missed_by_program(program: i32, origin: SignalOrigin) -> bool {
    // SAFETY: getpgid and getpgrp only read process group ids.
    origin == SignalOrigin::Process || unsafe { libc::getpgid(program) != libc::getpgrp() }
}

/// How long a program a run handed itself over to has to end on the stop
/// passed to it, counted from the pass, before it is killed: long enough
/// for a shell's trap under load, which runs once its foreground command
/// returns.
#[cfg(unix)]
const LATE_PROGRAM_GRACE: Duration = Duration::from_secs(1);

/// The program a run handed itself over to and what is left in the run's
/// group killed, the run ending with `code`
/// ([`axl_runtime::engine::bridge::end_handed_over`]), if there is one: a
/// program that started too late for the stop to wait on it gets the stop
/// first, unless it got one already
/// ([`axl_runtime::engine::bridge::pass_stop_once`]), and either way
/// [`LATE_PROGRAM_GRACE`] from that pass to end on it. A program that has
/// ended already (the run passing on what it left) is no one's to kill:
/// the run ends with its code, sooner. A hand-over being started is waited
/// out ([`HANDING_OVER_WAIT`]), as the signal watch waits it out; where none
/// runs then, the hand-over is closed
/// ([`axl_runtime::engine::bridge::close_hand_over`]): no program starts
/// from then on, and one that was starting is killed as it starts.
#[cfg(unix)]
fn kill_handed_over(code: u8) {
    use axl_runtime::engine::bridge;
    let until = std::time::Instant::now() + HANDING_OVER_WAIT;
    while bridge::handing_over() && std::time::Instant::now() < until {
        std::thread::sleep(Duration::from_millis(5));
    }
    if bridge::close_hand_over() {
        return;
    }
    bridge::pass_stop_once(bridge::stop_signal());
    if let Some(passed) = bridge::stop_passed_at() {
        let until = passed + LATE_PROGRAM_GRACE;
        while bridge::handed_over_running() && std::time::Instant::now() < until {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    bridge::end_handed_over(code);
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
///
/// The registry runs a signal's actions in the order registered, tokio's
/// first, and tokio's wakes this task while the hook may have yet to run on
/// the thread the signal was delivered to. The sender is read only once the
/// hook has noted a signal of that kind ([`take_signal`], [`ORIGIN_HOOK_WAIT`]
/// at most). Read earlier, it is the previous one's or none, which reads as
/// the terminal's, and the children would miss the SIGINT the runtime then
/// takes them to have had already.
///
/// Cancel safe, as callers race it in `select!`: a signal taken from the
/// streams is kept until it is returned ([`take_signal`]).
#[cfg(unix)]
async fn next_signal() -> Option<(SignalKind, SignalOrigin, bool)> {
    use std::sync::OnceLock;
    use tokio::signal::unix::{Signal, SignalKind as Unix, signal};
    use tokio::sync::Mutex;

    static SENDERS: Senders = Senders::new();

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

    /// SIGINT's, SIGTERM's and SIGHUP's streams, and the signal taken from
    /// them and not yet returned ([`take_signal`]).
    type Streams = (Option<Signal>, Option<Signal>, Option<Signal>, Taken);

    // Installed once and kept for the life of the process (see above).
    static STREAMS: OnceLock<Mutex<Streams>> = OnceLock::new();
    let streams = STREAMS.get_or_init(|| {
        // A hangup (the terminal closed) ends the run as SIGTERM does, so its
        // children are stopped rather than left running; not under `nohup`.
        let hangup_wanted = !ignored(libc::SIGHUP);
        // For tests: a stop's handler held up before any of it runs, as a
        // loaded machine holds up the thread a stop is delivered to; first,
        // as the registry runs a signal's actions in the order registered.
        if let Some(delay) = signal_handler_test_delay() {
            let pause = libc::timespec {
                tv_sec: delay.as_secs() as libc::time_t,
                tv_nsec: delay.subsec_nanos() as libc::c_long,
            };
            for signo in [libc::SIGINT, libc::SIGTERM] {
                // SAFETY: the action only calls nanosleep, which is
                // async-signal-safe.
                let _ = unsafe {
                    signal_hook_registry::register_sigaction(signo, move |_: &libc::siginfo_t| {
                        libc::nanosleep(&pause, std::ptr::null_mut());
                    })
                };
            }
        }
        // The streams first, then the hooks that note a stop: a signal
        // between the two then reaches the watcher, which cancels the root,
        // rather than being noted alone, which a build would wait out
        // (`cancellation::settle_noted_stop`).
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
        let origin_pause = signal_origin_test_delay().map(|delay| libc::timespec {
            tv_sec: delay.as_secs() as libc::time_t,
            tv_nsec: delay.subsec_nanos() as libc::c_long,
        });
        for signo in [libc::SIGINT, libc::SIGTERM] {
            // SAFETY: the action only calls nanosleep and stores into
            // atomics, which is async-signal-safe.
            let registered = unsafe {
                signal_hook_registry::register_sigaction(signo, move |info: &libc::siginfo_t| {
                    if let Some(pause) = &origin_pause {
                        libc::nanosleep(pause, std::ptr::null_mut());
                    }
                    note_stop_stage();
                    axl_runtime::engine::cancellation::note_stop(signo);
                    SENDERS.note(signo, sender_of(info));
                })
            };
            if let Err(e) = registered {
                tracing::warn!("failed to install the signal-origin hook for {signo}: {e}");
            }
        }
        if hangup_wanted {
            // SAFETY: as above.
            let registered = unsafe {
                signal_hook_registry::register_sigaction(libc::SIGHUP, |_: &libc::siginfo_t| {
                    note_stop_stage();
                    axl_runtime::engine::cancellation::note_stop(libc::SIGHUP);
                })
            };
            if let Err(e) = registered {
                tracing::warn!("failed to install the stop hook for SIGHUP: {e}");
            }
        }
        SIGNAL_WATCHER_READY.store(true, Ordering::SeqCst);
        Mutex::new((interrupt, terminate, hangup, None))
    });
    let mut guard = streams.lock().await;
    let (interrupt, terminate, hangup, taken) = &mut *guard;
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
    let next = async {
        tokio::select! {
            _ = recv(interrupt) => libc::SIGINT,
            _ = recv(terminate) => libc::SIGTERM,
            _ = recv(hangup) => libc::SIGHUP,
        }
    };
    let (signo, sender) = take_signal(taken, &SENDERS, next).await;
    let kind = if signo == libc::SIGINT {
        SignalKind::Interrupt
    } else {
        SignalKind::Terminate
    };
    let hangup = signo == libc::SIGHUP;
    let origin = if hangup {
        SignalOrigin::Process
    } else {
        origin_of(sender, std::process::id() as i32, group_signaller())
    };
    Some((kind, origin, hangup))
}

/// A stop signal [`next_signal`] took from tokio's streams and has yet to
/// return, and until when it waits for the origin hook to note its sender.
#[cfg(unix)]
type Taken = Option<(libc::c_int, tokio::time::Instant)>;

/// The signal `taken` holds, else the one `next` takes from the streams,
/// and its sender as the origin hook noted it ([`Senders::read`], waiting
/// [`ORIGIN_HOOK_WAIT`] at most; 0 for a SIGHUP, whose sender is not
/// kept). The signal stays in `taken` until its sender is read: the
/// streams have given it up, so a caller that drops this future during the
/// wait (a `select!` whose other branch won) gets it on its next call
/// rather than losing it.
#[cfg(unix)]
async fn take_signal(
    taken: &mut Taken,
    senders: &Senders,
    next: impl std::future::Future<Output = libc::c_int>,
) -> (libc::c_int, i32) {
    let (signo, until) = match *taken {
        Some(held) => held,
        None => {
            let held = (next.await, tokio::time::Instant::now() + ORIGIN_HOOK_WAIT);
            *taken = Some(held);
            held
        }
    };
    let sender = if signo == libc::SIGHUP {
        0
    } else {
        senders.read(signo, until).await
    };
    *taken = None;
    (signo, sender)
}

/// Per stop signal, SIGINT's and SIGTERM's: the pid of its last sender (0
/// when the kernel sent it) as the origin hook in [`next_signal`] noted
/// it, how many of it the hook has noted, and how many of those the
/// watcher had seen when it last read the sender. Kept apart per signal, so one
/// arriving with the other neither takes its sender nor waits on its count.
#[cfg(unix)]
struct Senders {
    last: [std::sync::atomic::AtomicI32; 2],
    noted: [std::sync::atomic::AtomicU32; 2],
    seen: [std::sync::atomic::AtomicU32; 2],
}

#[cfg(unix)]
impl Senders {
    const fn new() -> Self {
        use std::sync::atomic::{AtomicI32, AtomicU32};
        Self {
            last: [AtomicI32::new(0), AtomicI32::new(0)],
            noted: [AtomicU32::new(0), AtomicU32::new(0)],
            seen: [AtomicU32::new(0), AtomicU32::new(0)],
        }
    }

    /// The index of `signo`, SIGINT (0) or SIGTERM (1).
    fn slot(signo: libc::c_int) -> usize {
        usize::from(signo == libc::SIGTERM)
    }

    /// Keep `sender` as `signo`'s last, then count it. Async-signal-safe:
    /// atomics alone.
    fn note(&self, signo: libc::c_int, sender: i32) {
        let i = Self::slot(signo);
        self.last[i].store(sender, Ordering::SeqCst);
        self.noted[i].fetch_add(1, Ordering::SeqCst);
    }

    /// `signo`'s last sender, once the hook has noted one the watcher has
    /// not seen, or once `until` has passed (polled every 1 ms). Every note
    /// so far counts as seen then, so deliveries tokio merged into one wake
    /// read as the latest. One merged delivery whose note lands only after
    /// that read counts toward the next wake instead, which then reads at
    /// once, possibly that delivery's sender.
    async fn read(&self, signo: libc::c_int, until: tokio::time::Instant) -> i32 {
        let i = Self::slot(signo);
        while self.noted[i].load(Ordering::SeqCst) == self.seen[i].load(Ordering::SeqCst)
            && tokio::time::Instant::now() < until
        {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        self.seen[i].store(self.noted[i].load(Ordering::SeqCst), Ordering::SeqCst);
        self.last[i].load(Ordering::SeqCst)
    }
}

/// Note a run the TUI gave the terminal to (`ASPECT_TUI_DISPLAY` set to
/// `"terminal"`), so its record says how the TUI showed it
/// ([`axl_runtime::engine::bridge::set_on_terminal`]). The variable is
/// cleared, so no process this one starts inherits it.
///
/// Runs first in `main`, before any thread exists ([`read_bridge`], which
/// may start one, runs after it).
fn read_display_mark() {
    use axl_runtime::engine::bridge;
    let value = std::env::var_os(bridge::DISPLAY_VAR);
    // SAFETY: no other thread exists yet to read the environment.
    unsafe {
        std::env::remove_var(bridge::DISPLAY_VAR);
    }
    if value.is_some_and(|v| v == "terminal") {
        bridge::set_on_terminal();
    }
}

use axl_runtime::engine::task_record::{TYPED_VAR, TypedLine};

pub(crate) use axl_runtime::color::ClapStream;

/// Print `styled`, what Clap rendered (an error, the help an error carries,
/// a command's help), to `stream` through the CLI's own output, never
/// Clap's print: in a bridged child that output is the feed the TUI reads,
/// redacted of the run's secrets ([`axl_runtime::out::add_secrets`]),
/// where Clap's print writes to fds 1 and 2 past it (an invalid value a
/// typed variable gave would reach the pane in the clear). Coloured by
/// Clap's own rule for the stream
/// ([`axl_runtime::color::clap_supports_color`]: a terminal's, or the TUI's
/// screen in a bridged child, never a CI log's); where it takes none, a
/// bridged child's is plain, every escape left out.
pub(crate) fn print_clap_output(styled: &clap::builder::StyledStr, stream: ClapStream) {
    let text = if axl_runtime::color::clap_supports_color(stream) {
        styled.ansi().to_string()
    } else if bridged() {
        axl_runtime::out::strip_escapes(&styled.ansi().to_string())
    } else {
        styled.to_string()
    };
    let text = text.trim_end_matches('\n');
    match stream {
        ClapStream::Stdout => outln!("{text}"),
        ClapStream::Stderr => errln!("{text}"),
    }
}

/// Print a Clap error, or the help it carries, as `err.print()` would, to
/// the stream Clap picks for it ([`print_clap_output`]).
fn print_clap_error(err: &clap::Error) {
    let stream = if err.use_stderr() {
        ClapStream::Stderr
    } else {
        ClapStream::Stdout
    };
    print_clap_output(&err.render(), stream);
}

/// What this run was typed with ([`TYPED_VAR`]), as the CLI got it.
static TYPED: std::sync::OnceLock<TypedLine> = std::sync::OnceLock::new();

/// Note how this run was typed with variables ([`TYPED`]), for its
/// record, and clear the variable, so no process this one starts
/// inherits it. Runs before any thread exists, which could read the
/// environment meanwhile.
fn read_typed() {
    let value = std::env::var(TYPED_VAR).ok();
    if value.is_none() {
        return;
    }
    // SAFETY: no other thread exists yet to read the environment.
    unsafe {
        std::env::remove_var(TYPED_VAR);
    }
    if let Some(typed) = value.as_deref().and_then(TypedLine::parse) {
        let _ = TYPED.set(typed);
    }
}

/// What this run's record keeps of how it was typed ([`TYPED`]), for the
/// command line `raw` as the process got it ([`typed_line_for`]).
fn typed_for_record(raw: &[std::ffi::OsString]) -> TypedLine {
    TYPED
        .get()
        .map(|typed| typed_line_for(typed, raw))
        .unwrap_or_default()
}

/// What a run with the command line `raw` (as the process got it, before
/// [`strip_tui`]) records of `typed`: the values its variables gave it,
/// secrets of the run whoever started it, and its typed words where they
/// match `raw` word for word ([`TypedLine::for_run`]), less the words
/// `strip_tui` takes out ([`tui_flag_positions`]). A line told by
/// anything but the TUI can only name more words variables, which
/// redacts more.
fn typed_line_for(typed: &TypedLine, raw: &[std::ffi::OsString]) -> TypedLine {
    let words: Vec<String> = raw
        .iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    let mut run = typed.for_run(&words);
    if !run.words.is_empty() {
        let taken = tui_flag_positions(raw).map(|(t, _)| t).unwrap_or_default();
        run.words = run
            .words
            .into_iter()
            .enumerate()
            .filter(|(i, _)| !taken.contains(i))
            .map(|(_, w)| w)
            .collect();
    }
    run
}

#[cfg(test)]
mod typed_line_tests {
    use super::{TypedLine, typed_line_for};

    /// A run typed with `--tui` words records its typed words without
    /// them, as its command line goes without them, the values kept.
    #[test]
    fn the_tui_words_go_from_the_typed_words_too() {
        let typed = TypedLine {
            words: ["aspect", "talk", "--tui", "--define=X=$P", "--tui=false"]
                .map(String::from)
                .to_vec(),
            values: vec!["pv4l".into()],
        };
        let raw: Vec<std::ffi::OsString> = [
            "/bin/aspect",
            "talk",
            "--tui",
            "--define=X=pv4l",
            "--tui=false",
        ]
        .map(Into::into)
        .to_vec();
        let got = typed_line_for(&typed, &raw);
        assert_eq!(got.words, ["/bin/aspect", "talk", "--define=X=$P"]);
        assert_eq!(got.values, ["pv4l"]);
    }
}

/// Why `aspect history open <id>` does not open the TUI, the run `id`
/// names, as the error it prints: `--tui=false`, a run the TUI started,
/// a config that did not load (`loaded` false), or the terminal
/// ([`screen_check`]'s reason, else that there is none to take); each
/// naming `aspect history info` to read the run instead.
fn open_refused(id: &str, loaded: bool) -> String {
    let why = if loaded {
        tui_refusal_reason().unwrap_or_else(|| "it cannot start here".to_owned())
    } else {
        "the config did not load".to_owned()
    };
    axl_runtime::engine::history::open_refusal(id, &why)
}

/// Whether the TUI could open on this terminal, the terminal alone: not a
/// run the TUI started, and a terminal it can take ([`screen_check`]).
/// What `std.term.tui_can_open` tells AXL; [`tui_may_open`] and
/// [`tui_refusal_reason`] add `--tui=false` to it.
fn tui_can_open() -> bool {
    !bridged() && *screen_check() == ScreenCheck::Open
}

/// Why the TUI could not open for this command, the whole reason, None
/// where it could: `--tui=false`, then why the terminal will not do
/// ([`tui_can_open`]: a run the TUI started, [`screen_check`]'s reason,
/// else that there is none to take). What `std.history.open_refusal`
/// refuses with (`aspect history open`), as [`open_refused`] does.
fn tui_refusal_reason() -> Option<String> {
    if tui_flag() == Some(false) {
        return Some("--tui=false turns it off".to_owned());
    }
    if bridged() {
        return Some("a run the TUI started cannot open another".to_owned());
    }
    match screen_check() {
        ScreenCheck::Note(reason) => Some(reason.clone()),
        ScreenCheck::Silent => {
            Some("no terminal to take: a pipe, CI, or a background job".to_owned())
        }
        ScreenCheck::Open => None,
    }
}

/// The run `aspect history open` opens the TUI on ([`TUI_OPEN_VAR`]).
static TUI_OPEN: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// The variable `aspect history open` names the run to open in, as it
/// execs a bare `aspect`.
const TUI_OPEN_VAR: &str = "ASPECT_TUI_OPEN";

/// Note the run `aspect history open` asked the TUI to open
/// ([`TUI_OPEN`]), and clear the variable, so no process this one starts
/// inherits it. Runs before any thread exists, as [`read_typed`].
fn read_tui_open() {
    let value = std::env::var(TUI_OPEN_VAR).ok();
    if value.is_none() {
        return;
    }
    // SAFETY: no other thread exists yet to read the environment.
    unsafe {
        std::env::remove_var(TUI_OPEN_VAR);
    }
    if let Some(id) = value.filter(|v| !v.is_empty()) {
        let _ = TUI_OPEN.set(id);
    }
}

/// The TUI task's `--command-words`: the first words of this workspace's
/// commands ([`cmd::Cmd::command_words`]), which its prompt tells a
/// shell's command from without asking `aspect describe`.
fn tui_command_words_arg(cmd: &cmd::Cmd, version: &str) -> std::ffi::OsString {
    format!("--command-words={}", cmd.command_words(version).join(" ")).into()
}

/// Whether this process is a bridged child of the TUI
/// ([`axl_runtime::engine::bridge`], accepted by [`read_bridge`]).
fn bridged() -> bool {
    #[cfg(unix)]
    return axl_runtime::engine::bridge::accepted().is_some();
    #[cfg(not(unix))]
    return false;
}

/// Whether the TUI `pid` named (in `ASPECT_BRIDGE`), not this process's
/// parent, is already gone: this process's parent is init, or the pid names
/// no process.
#[cfg(unix)]
fn parent_gone(pid: i32) -> bool {
    // SAFETY: getppid and a null signal are plain queries.
    unsafe {
        libc::getppid() == 1
            || (libc::kill(pid, 0) == -1
                && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH))
    }
}

/// Whether this process was offered a bridge by a TUI already gone when
/// it started ([`read_bridge`]): then its task is not run at all, its record
/// written as a stop would end it.
#[cfg(unix)]
static PARENT_GONE_AT_START: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Whether this process's SIGINT and SIGTERM handlers are installed
/// (`next_signal`, from [`install_signal_watcher`]), so a bridged child's
/// own stop ([`read_bridge`]) waits for them and takes the path any stop
/// does, its record written.
#[cfg(unix)]
static SIGNAL_WATCHER_READY: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// The TUI this process is the bridged child of, whose SIGINT to this
/// process's group is the terminal's.
#[cfg(unix)]
fn group_signaller() -> Option<i32> {
    axl_runtime::engine::bridge::accepted().map(|offer| offer.pid)
}

/// Read `ASPECT_BRIDGE` once and take it out of this process's environment,
/// so nothing this process starts (a nested CLI, Bazel and the credential
/// helper it runs) sees it, and judge it
/// ([`axl_runtime::engine::bridge::judge`]).
///
/// Accepted (its parent offered it, on a descriptor that is open), this
/// process is the TUI's bridged child: the descriptor closed on exec and the
/// CLI's own output routed into the bridge's feed
/// ([`axl_runtime::engine::bridge::accept`]); the screen size it was given
/// kept as the size of Bazel's console here, until the TUI says it changed
/// ([`axl_runtime::engine::bridge::listen_for_resizes`]); its stderr
/// written to its stdout, so whatever reads them reads one stream, in the
/// order it was written; each build's events kept in the history flushed
/// as they come, for the TUI following them
/// ([`axl_runtime::engine::flush_build_events_each`]);
/// and once the TUI is gone (this process is not its child now: killed, or
/// its terminal closed) or stops reading the bridge (its read end closed),
/// a stop asked as the TUI asks one, SIGINT to this process's group (to
/// this process alone, should it lead none), so a run nobody watches does
/// not go on with Bazel's output base locked. It
/// asks at most once, and not at all when a stop was already asked: a second
/// would be the hard stop that ends the run before its record is written.
/// SIGINT is put back to its default first, whatever this process inherited
/// (ignored, as by a shell's `&` job), and blocked in every thread until
/// this process's handlers are installed ([`SIGNAL_WATCHER_READY`]), when
/// the main thread unblocks it ([`take_sigint_once_watched`]): a Ctrl+C
/// before then (the TUI spawns its runs with SIGINT already blocked, so
/// from their first instruction) waits for the handlers and stops the run
/// as any stop does, its record written, rather than killing it. The
/// watcher asks only once the handlers are installed too, so its stop is
/// never lost nor a kill.
///
/// An offer by a process that is not this one's parent and is already gone
/// ([`parent_gone`]), does not run the
/// task at all ([`PARENT_GONE_AT_START`]), its record written as a stop
/// would end it, rather than run until a stop lands (in the middle of
/// starting Bazel). Any other offer is ignored. Neither is a bridged
/// child: SIGINT, SIGTERM and SIGHUP are unblocked in it, whatever its
/// parent left blocked (the TUI's SIGINT for one, or a stop blocked by
/// whatever started it), so a stop is never held unseen while every wait
/// on the watcher runs its full second. A bridged child unblocks SIGTERM
/// and SIGHUP; SIGINT stays blocked until watched, as above.
///
/// Runs in `main` before any thread exists, just after [`read_display_mark`].
#[cfg(unix)]
fn read_bridge() {
    use axl_runtime::engine::bridge::{self, Verdict};
    let value = std::env::var(bridge::VAR).ok();
    // SAFETY: no other thread exists yet to read the environment.
    unsafe {
        std::env::remove_var(bridge::VAR);
    }
    // SAFETY: getppid is a plain query.
    let parent = unsafe { libc::getppid() };
    let offer = match bridge::judge(value.as_deref(), parent, bridge::fd_open, parent_gone) {
        Verdict::Plain => {
            unblock(&EVERY_STOP);
            return;
        }
        Verdict::ParentGone => {
            PARENT_GONE_AT_START.store(true, std::sync::atomic::Ordering::SeqCst);
            unblock(&EVERY_STOP);
            return;
        }
        Verdict::Accepted(offer) => offer,
    };
    unblock(&TERM_AND_HANGUP);
    bridge::accept(offer);
    if let Some(dir) = value.as_deref().and_then(bridge::run_dir_of) {
        bridge::set_run_dir(dir);
    }
    axl_runtime::engine::set_screen_size(offer.cols, offer.rows);
    // SAFETY: dup2 of this process's own standard descriptors.
    unsafe {
        libc::dup2(1, 2);
    }
    axl_runtime::engine::flush_build_events_each();
    // SAFETY: no other thread exists yet; the default action is a plain value.
    unsafe {
        libc::signal(libc::SIGINT, libc::SIG_DFL);
    }
    block_sigint(true);
    let _ = std::thread::Builder::new()
        .name("bridge-parent".into())
        .spawn(move || {
            while !SIGNAL_WATCHER_READY.load(std::sync::atomic::Ordering::SeqCst) {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            loop {
                // SAFETY: getppid is a plain query.
                if bridge::reader_gone() || unsafe { libc::getppid() } != offer.pid {
                    // A stop already asked reached this process's group as
                    // the TUI's SIGINT does. One that lands between this
                    // read and the SIGINT below (the TUI's own, as it went)
                    // is a second SIGINT to a program the run handed over
                    // to: no portable way to read and signal at once closes
                    // that window, a scheduling moment wide.
                    let mut group_reached = axl_runtime::engine::cancellation::stop_noted();
                    if !group_reached {
                        // SAFETY: a signal to this process's own group, or
                        // to this process alone when it leads none.
                        unsafe {
                            let group = libc::getpgrp();
                            if group == libc::getpid() {
                                group_reached = libc::kill(-group, libc::SIGINT) == 0;
                            } else {
                                libc::kill(libc::getpid(), libc::SIGINT);
                            }
                        }
                    }
                    stop_handed_over(group_reached);
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(200));
            }
        });
}

/// How long the main thread of a bridged child waits for its signal
/// handlers ([`SIGNAL_WATCHER_READY`]) before it takes SIGINT regardless.
#[cfg(unix)]
const WATCHER_READY_WAIT: Duration = Duration::from_secs(5);

/// For a bridged child, whose SIGINT [`read_bridge`] blocked: once its
/// handlers are installed ([`SIGNAL_WATCHER_READY`], for
/// [`WATCHER_READY_WAIT`] at most), SIGINT unblocked on the main thread,
/// which lives as long as the process does, a SIGINT already pending then
/// taken as any stop. The main thread and not another: macOS keeps a
/// signal that arrived while every thread blocked it pending on one thread
/// (the main one), which only that thread's unblocking delivers.
///
/// A thread inherits the mask of the thread that starts it, and a program
/// that of the thread that starts it. Threads made before this keep SIGINT
/// blocked (the runtime's workers among them, and the blocking-pool
/// threads they start), and so do those that start no program made after,
/// which start with it blocked
/// (`cancellation::with_sigint_blocked_for_new_threads`): those the main
/// thread starts, and a handed-over program's forwarders and `cli-lines`
/// (`process.rs`).
/// The task's thread unblocks it as it starts, whichever thread made it, as
/// the programs it starts (the Bazel client, the task's own) must get it;
/// so do the blocking-pool threads the main thread starts after this.
/// Linux and macOS give a signal sent to the process to the main thread
/// first, which a handed-over program's end waits for
/// (`cancellation::wait_for_main_thread_signal_handlers`).
#[cfg(unix)]
async fn take_sigint_once_watched() {
    if !bridged() {
        return;
    }
    let deadline = tokio::time::Instant::now() + WATCHER_READY_WAIT;
    while !SIGNAL_WATCHER_READY.load(std::sync::atomic::Ordering::SeqCst)
        && tokio::time::Instant::now() < deadline
    {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    block_sigint(false);
}

/// Every signal a stop comes as, which a process that is no bridged child
/// unblocks ([`unblock`]).
#[cfg(unix)]
const EVERY_STOP: [libc::c_int; 3] = [libc::SIGINT, libc::SIGTERM, libc::SIGHUP];

/// The stops a bridged child unblocks as it starts ([`unblock`]); its
/// SIGINT stays blocked until watched ([`take_sigint_once_watched`]).
#[cfg(unix)]
const TERM_AND_HANGUP: [libc::c_int; 2] = [libc::SIGTERM, libc::SIGHUP];

/// Unblock `signals` in this thread, whatever this process inherited
/// blocked, one pending then delivered here. Called before any other
/// thread exists, so every thread made after inherits it.
#[cfg(unix)]
fn unblock(signals: &[libc::c_int]) {
    // SAFETY: a signal set made empty, then `signals` added, for this
    // thread's own mask.
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        for &signal in signals {
            libc::sigaddset(&mut set, signal);
        }
        libc::pthread_sigmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut());
    }
}

/// Block SIGINT in this thread (`block`), or unblock it, a SIGINT pending
/// then delivered here. A thread made after inherits it.
#[cfg(unix)]
fn block_sigint(block: bool) {
    // SAFETY: a signal set made empty, then SIGINT added, for this thread's
    // own mask.
    unsafe {
        let mut int: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut int);
        libc::sigaddset(&mut int, libc::SIGINT);
        let how = if block {
            libc::SIG_BLOCK
        } else {
            libc::SIG_UNBLOCK
        };
        libc::pthread_sigmask(how, &int, std::ptr::null_mut());
    }
}

/// The program a run handed itself over to (`exec()` in a bridged run, a
/// child of this process; `bridge::handed_over_pid`), its TUI gone, waited for
/// while it is being started ([`HANDING_OVER_WAIT`], as the signal watch
/// waits), stopped as its group's Ctrl+C would stop it:
///
/// - a SIGINT passed once ([`axl_runtime::engine::bridge::pass_stop_once`]),
///   unless `group_reached` (this process's group was just sent one, or a
///   stop already asked reached it) and the program is in that group, as it
///   is unless its command chose another. A second would be a repeat, which
///   a program may take as the cue to quit at once.
/// - SIGCONT either way (by the pass, or `bridge::resume_handed_over`), so a
///   program stopped by a SIGSTOP or SIGTSTP sent to it acts on the SIGINT.
/// - Where it outlasts three seconds, it and what is left in the run's group
///   killed, the run ending with 130 (`bridge::end_handed_over`), so nothing
///   runs on unwatched.
///
/// Nothing without one.
#[cfg(unix)]
fn stop_handed_over(group_reached: bool) {
    use axl_runtime::engine::bridge;
    let until = std::time::Instant::now() + HANDING_OVER_WAIT;
    while bridge::handing_over() && std::time::Instant::now() < until {
        std::thread::sleep(Duration::from_millis(5));
    }
    let program = bridge::handed_over_pid();
    if program <= 0 {
        return;
    }
    // SAFETY: getpgid and getpgrp only read process group ids.
    let reached = group_reached && unsafe { libc::getpgid(program) == libc::getpgrp() };
    if reached {
        bridge::resume_handed_over();
    } else if !bridge::pass_stop_once(libc::SIGINT) {
        bridge::resume_handed_over();
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while std::time::Instant::now() < deadline {
        if !axl_runtime::engine::bridge::handed_over_running() {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    axl_runtime::engine::bridge::end_handed_over(130);
}

/// Who a signal came from, by its sender's pid (`si_pid`): the terminal (0),
/// this process signalling its own group (a full screen's `interrupt()`), or
/// the `signaller` this process is the bridged child of (the TUI, which
/// signals its child run's group as a terminal would): each reached the
/// children as the terminal's Ctrl+C does; else another process.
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

#[cfg(test)]
mod exit_code_tests {
    /// Every code a `u8` makes reads back as itself.
    #[test]
    fn an_exit_code_reads_back_as_its_number() {
        for n in 0..=u8::MAX {
            assert_eq!(super::exit_code_value(std::process::ExitCode::from(n)), n);
        }
        assert_eq!(super::exit_code_value(std::process::ExitCode::SUCCESS), 0);
        assert_eq!(super::exit_code_value(std::process::ExitCode::FAILURE), 1);
    }
}

#[cfg(all(test, unix))]
mod signal_origin_tests {
    use super::{Senders, SignalOrigin, Taken, origin_of, take_signal};
    use std::time::Duration;
    use tokio::time::{Instant, timeout};

    /// A sender is read only once the hook has noted it, and a signal's
    /// note is not the other's.
    #[tokio::test]
    async fn a_sender_is_read_once_its_hook_notes_it() {
        static SENDERS: Senders = Senders::new();
        let noting = std::thread::spawn(|| {
            std::thread::sleep(Duration::from_millis(50));
            SENDERS.note(libc::SIGTERM, 7);
        });
        let read = SENDERS.read(libc::SIGTERM, Instant::now() + Duration::from_secs(30));
        assert_eq!(timeout(Duration::from_secs(30), read).await, Ok(7));
        noting.join().unwrap();
        let until = Instant::now() + Duration::from_millis(20);
        assert_eq!(SENDERS.read(libc::SIGINT, until).await, 0);
        assert!(Instant::now() >= until, "SIGTERM's note is not SIGINT's");
    }

    /// A signal whose hook never notes it reads as the last sender once the
    /// wait is up, and leaves the count in step for the next one.
    #[tokio::test]
    async fn a_sender_the_hook_never_notes_reads_as_the_last() {
        let senders = Senders::new();
        senders.note(libc::SIGINT, 7);
        assert_eq!(senders.read(libc::SIGINT, Instant::now()).await, 7);
        let until = Instant::now() + Duration::from_millis(20);
        assert_eq!(senders.read(libc::SIGINT, until).await, 7);
        assert!(Instant::now() >= until);
        senders.note(libc::SIGINT, 0);
        assert_eq!(senders.read(libc::SIGINT, Instant::now()).await, 0);
    }

    /// Two of a signal tokio merged into one wake read as the later one's
    /// sender, and the next wake waits for a note of its own.
    #[tokio::test]
    async fn merged_signals_read_as_the_latest_sender() {
        let senders = Senders::new();
        senders.note(libc::SIGINT, 7);
        senders.note(libc::SIGINT, 0);
        assert_eq!(senders.read(libc::SIGINT, Instant::now()).await, 0);
        let until = Instant::now() + Duration::from_millis(20);
        assert_eq!(senders.read(libc::SIGINT, until).await, 0);
        assert!(Instant::now() >= until, "the merged note was read again");
    }

    /// A wait on the hook dropped part way (a `select!` whose other branch
    /// won) keeps the signal the streams gave up: the next call returns it
    /// without taking another.
    #[tokio::test]
    async fn a_signal_taken_and_dropped_is_returned_next() {
        let senders = Senders::new();
        let mut taken: Taken = None;
        let first = take_signal(&mut taken, &senders, async { libc::SIGTERM });
        assert!(timeout(Duration::from_millis(20), first).await.is_err());
        senders.note(libc::SIGTERM, 7);
        let again = take_signal(&mut taken, &senders, std::future::pending());
        assert_eq!(
            timeout(Duration::from_secs(30), again).await,
            Ok((libc::SIGTERM, 7))
        );
        assert_eq!(taken, None);
    }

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
mod tui_tests {
    use super::{ScreenCheck, screen_check_of, strip_tui};
    use std::ffi::OsString;

    fn os(list: &[&str]) -> Vec<OsString> {
        list.iter().map(OsString::from).collect()
    }

    /// Taken out before or after the task, never after a `--`, the last
    /// one winning; any value but true or false refused.
    #[test]
    fn tui_is_taken_off_the_command_line() {
        let strip = |list: &[&str]| strip_tui(os(list));
        assert_eq!(strip(&["aspect"]), Ok((os(&["aspect"]), None)));
        assert_eq!(
            strip(&["aspect", "--tui"]),
            Ok((os(&["aspect"]), Some(true)))
        );
        assert_eq!(
            strip(&["aspect", "--tui", "build", "//a"]),
            Ok((os(&["aspect", "build", "//a"]), Some(true)))
        );
        assert_eq!(
            strip(&["aspect", "build", "//a", "--tui=false"]),
            Ok((os(&["aspect", "build", "//a"]), Some(false)))
        );
        assert_eq!(
            strip(&["aspect", "--tui=false", "build", "--tui=true"]),
            Ok((os(&["aspect", "build"]), Some(true))),
            "the last wins"
        );
        assert_eq!(
            strip(&["aspect", "run", "//a", "--", "--tui", "--tui=x"]),
            Ok((
                os(&["aspect", "run", "//a", "--", "--tui", "--tui=x"]),
                None
            )),
            "after `--` it is the program's"
        );
        assert_eq!(
            strip(&["--tui", "build"]),
            Ok((os(&["--tui", "build"]), None)),
            "the program is never a flag"
        );
        assert_eq!(
            strip(&["aspect", "--tuis", "--tui-x"]),
            Ok((os(&["aspect", "--tuis", "--tui-x"]), None))
        );
        for bad in ["--tui=", "--tui=yes", "--tui=1", "--tui=True"] {
            assert_eq!(
                strip(&["aspect", "build", bad]),
                Err("--tui takes true or false".to_string()),
                "{bad}"
            );
        }
    }

    /// A `--tui` right after a Bazel flag that takes its value as the next
    /// argument is that value, kept; one after the value, or after such a
    /// flag written with `=`, is taken.
    #[test]
    fn tui_as_a_flags_value_is_kept() {
        let strip = |list: &[&str]| strip_tui(os(list));
        assert_eq!(
            strip(&["aspect", "test", "//x", "--test_arg", "--tui"]),
            Ok((os(&["aspect", "test", "//x", "--test_arg", "--tui"]), None))
        );
        assert_eq!(
            strip(&["aspect", "build", "-c", "--tui=x", "//x", "--tui"]),
            Ok((os(&["aspect", "build", "-c", "--tui=x", "//x"]), Some(true)))
        );
        assert_eq!(
            strip(&["aspect", "test", "--test_arg", "--test_arg", "--tui"]),
            Ok((
                os(&["aspect", "test", "--test_arg", "--test_arg"]),
                Some(true)
            )),
            "a value is no flag taking the next"
        );
        assert_eq!(
            strip(&["aspect", "test", "--test_arg=--tui", "--tui=false"]),
            Ok((os(&["aspect", "test", "--test_arg=--tui"]), Some(false)))
        );
    }

    /// A bridged child is waited for its grace from when it was first asked
    /// to stop, the latest of several, else from the signal.
    #[test]
    fn a_bridged_child_is_waited_for_from_its_ask() {
        let signalled = tokio::time::Instant::now();
        let grace = super::bridged_grace(false);
        let later = signalled.into_std() + std::time::Duration::from_secs(3);
        assert_eq!(
            super::bridged_until(&[], signalled, false),
            signalled + grace
        );
        assert_eq!(
            super::bridged_until(&[None], signalled, false),
            signalled + grace
        );
        assert_eq!(
            super::bridged_until(&[None, Some(later)], signalled, false),
            tokio::time::Instant::from_std(later) + grace
        );
    }

    /// Silent off a terminal, under CI or with no size; a reason for a
    /// coding agent, a dumb or missing TERM and a small terminal.
    #[test]
    fn the_screen_check_says_why_not() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |name: &str| {
                pairs
                    .iter()
                    .find(|(k, _)| *k == name)
                    .map(|(_, v)| OsString::from(v))
            }
        };
        let term = env(&[("TERM", "xterm-256color")]);
        let ttys = [true, true, true];
        assert_eq!(
            screen_check_of(&term, ttys, Some((80, 24))),
            ScreenCheck::Open
        );
        assert_eq!(
            screen_check_of(&term, ttys, Some((40, 12))),
            ScreenCheck::Open
        );
        for off in [
            [false, true, true],
            [true, false, true],
            [true, true, false],
        ] {
            assert_eq!(
                screen_check_of(&term, off, Some((80, 24))),
                ScreenCheck::Silent,
                "{off:?}"
            );
        }
        assert_eq!(screen_check_of(&term, ttys, None), ScreenCheck::Silent);
        assert_eq!(
            screen_check_of(
                env(&[("TERM", "xterm"), ("CI", "true")]),
                ttys,
                Some((80, 24))
            ),
            ScreenCheck::Silent
        );
        assert_eq!(
            screen_check_of(env(&[("TERM", "xterm"), ("CI", "")]), ttys, Some((80, 24))),
            ScreenCheck::Open,
            "an empty CI is none"
        );
        assert_eq!(
            screen_check_of(env(&[("TERM", "xterm"), ("CI", "0")]), ttys, Some((80, 24))),
            ScreenCheck::Open,
            "CI=0 is none"
        );
        assert_eq!(
            screen_check_of(
                env(&[("TERM", "xterm"), ("CLAUDECODE", "1")]),
                ttys,
                Some((80, 24))
            ),
            ScreenCheck::Note("a coding agent is running this".into())
        );
        assert_eq!(
            screen_check_of(env(&[("TERM", "dumb")]), ttys, Some((80, 24))),
            ScreenCheck::Note("TERM is dumb".into())
        );
        assert_eq!(
            screen_check_of(env(&[]), ttys, Some((80, 24))),
            ScreenCheck::Note("TERM is not set".into())
        );
        assert_eq!(
            screen_check_of(env(&[("TERM", "")]), ttys, Some((80, 24))),
            ScreenCheck::Note("TERM is not set".into())
        );
        assert_eq!(
            screen_check_of(&term, ttys, Some((39, 30))),
            ScreenCheck::Note("the terminal is 39x30, under 40x12".into())
        );
        assert_eq!(
            screen_check_of(&term, ttys, Some((100, 11))),
            ScreenCheck::Note("the terminal is 100x11, under 40x12".into())
        );
    }
}

#[cfg(test)]
mod purge_delay_tests {
    use super::MI_OPTION_PURGE_DELAY;
    use std::ffi::{CStr, c_char, c_void};

    unsafe extern "C" {
        /// Writes mimalloc's version, then one `option '<name>': ...` line per
        /// option in `mi_option_e` order, to `out`.
        fn mi_options_print_out(out: libmimalloc_sys::mi_output_fun, arg: *mut c_void);
    }

    unsafe extern "C" fn collect(msg: *const c_char, arg: *mut c_void) {
        // SAFETY: `arg` is the `String` passed below, and mimalloc passes a
        // NUL-terminated message.
        let out = unsafe { &mut *(arg as *mut String) };
        out.push_str(&unsafe { CStr::from_ptr(msg) }.to_string_lossy());
    }

    /// The constant names mimalloc's purge delay, read from mimalloc's own
    /// option table, whatever the environment sets the option to.
    #[test]
    fn purge_delay_option_index_matches_mimalloc() {
        let mut printed = String::new();
        // SAFETY: `collect` only appends to `printed`, which outlives the call.
        unsafe { mi_options_print_out(Some(collect), &mut printed as *mut String as *mut c_void) };
        let names: Vec<&str> = printed
            .lines()
            .filter_map(|line| line.strip_prefix("option '")?.split('\'').next())
            .collect();
        assert_eq!(
            names.get(MI_OPTION_PURGE_DELAY as usize),
            Some(&"purge_delay"),
            "{printed}"
        );
    }
}
