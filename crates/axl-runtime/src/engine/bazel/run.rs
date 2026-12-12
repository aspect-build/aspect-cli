//! `ctx.bazel.run` and `ctx.bazel.run_all`: build targets for running, the
//! way `bazel run` does, without changing a single configuration option.
//!
//! Both start one `bazel build` and inject only command options: the
//! `runinfo` aspect (what `bazel run` reads but no provider exposes: the
//! executable, the expanded `args` attribute, `RunEnvironmentInfo`), its
//! output group, and `--remote_download_outputs=toplevel` when the rc and the
//! call's `flags` resolve to `minimal`, which is the download set Bazel's own
//! RUN mode computes. The runfiles tree is built from the manifest after the
//! fact ([`super::runfiles`]), so `--build_runfile_links` is never touched and
//! the analysis cache survives.
//!
//! A tracker thread follows the build's BES stream and settles one slot per
//! target the moment its default and `aspect_runinfo` output groups, and every
//! fileset they reference, have arrived. `run_all` hands those slots out as
//! `Future[Runnable]` in completion order; `run` additionally spawns the one
//! target's process as soon as it is ready and hands out `Future[Child]`.
//!
//! Bazel's console goes through the same console processor as
//! `ctx.bazel.build`'s ([`super::console_for`]) wherever its stderr is left
//! to the CLI: the trait's stages, the theme's colours for Bazel's own.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};

use allocative::Allocative;
use derive_more::Display;
use futures::FutureExt;
use futures::future::{BoxFuture, Shared};
use starlark::environment::{Methods, MethodsBuilder, MethodsStatic};
use starlark::eval::Evaluator;
use starlark::values::dict::UnpackDictEntries;
use starlark::values::list::UnpackList;
use starlark::values::none::{NoneOr, NoneType};
use starlark::values::{
    self, AllocValue, Heap, NoSerialize, ProvidesStaticType, StarlarkValue, Trace, ValueLike,
    starlark_value,
};
use starlark::{StarlarkResultExt, starlark_module, starlark_simple_value};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use super::build::{Build, BuildEventIter, BuildStatus};
use super::wrappers::ExecLogSink;
use crate::engine::r#async::future::{FutureAlloc, FutureOf};
use crate::engine::cancellation::{self, Signals};
use crate::engine::children;
use crate::engine::error::native_error;
use crate::engine::std::process::{Child, Command, stdio_from};
use crate::engine::std::stream::Writable;
use crate::engine::store::Env;
use bazel::command::run::{Dirs, Failure, OnSettled, Outcome, PrepareError, Tracker};
use bazel::label::LabelResolver;
use bazel::runfiles::SymlinksMode;

native_error! {
    /// A target cannot be run as asked, known before the build starts: the rc
    /// disables `--build_runfile_manifests`, which `bazel run` refuses too.
    pub(crate) struct RunError = "bazel.run.Error" {}
}

native_error! {
    /// The build that was to produce the target failed. `code` is Bazel's
    /// exit code; its diagnostics have already reached the terminal.
    pub(crate) struct BuildError = "bazel.run.BuildError" {
        /// The target, as it was asked for.
        target: String,
        /// Bazel's exit code for the build.
        code: i32,
    }
}

native_error! {
    /// The build ended without reporting this target built: an alias, a
    /// target filtered out, or one the build never reached after another
    /// target's failure stopped it.
    pub(crate) struct NotBuilt = "bazel.run.NotBuilt" {
        /// The target, as it was asked for.
        target: String,
    }
}

native_error! {
    /// The target built but has nothing to run: no executable among its
    /// default outputs, the shape of a library or a filegroup.
    pub(crate) struct NotRunnable = "bazel.run.NotRunnable" {
        /// The target, as it was asked for.
        target: String,
    }
}

/// The error a script sees for a slot that settled without a `Runnable`.
fn failure_error(failure: Failure) -> anyhow::Error {
    match failure {
        Failure::NotBuilt { target } => NotBuilt {
            message: format!("{target} was not built: the build ended without reporting it"),
            target,
        }
        .into(),
        Failure::NotRunnable { target } => NotRunnable {
            message: format!("{target} built but is not runnable: it has no executable output"),
            target,
        }
        .into(),
        Failure::Build { target, code } => BuildError {
            message: format!("the build of {target} failed with exit code {code}"),
            target,
            code,
        }
        .into(),
        Failure::ManifestsDisabled { target } => RunError {
            message: format!(
                "{target} has runfiles but Bazel wrote no runfiles manifest for it: \
                 --nobuild_runfile_manifests is in effect, and the runfiles tree is built \
                 from the manifest. Remove it from the rc for this invocation."
            ),
        }
        .into(),
        Failure::Internal(message) => anyhow::anyhow!(message),
    }
}

type SharedOutcome = Shared<BoxFuture<'static, Outcome>>;

/// A built target, materialized and ready to spawn: what `bazel run` would
/// have in hand right before it executes. A script's view of
/// [`bazel::command::run::Runnable`], whose fields it reads through.
#[derive(Debug, Clone, ProvidesStaticType, Display, NoSerialize, Allocative)]
#[display("<bazel.run.Runnable {}>", _0.label)]
pub struct Runnable(#[allocative(skip)] bazel::command::run::Runnable);

impl std::ops::Deref for Runnable {
    type Target = bazel::command::run::Runnable;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

starlark_simple_value!(Runnable);

#[starlark_value(type = "bazel.run.Runnable")]
impl<'v> StarlarkValue<'v> for Runnable {
    fn get_methods() -> Option<&'static Methods> {
        static RES: MethodsStatic = MethodsStatic::new("runnable_methods", runnable_methods);
        Some(RES.methods())
    }
}

impl FutureAlloc for Runnable {
    fn alloc_value_fut<'v>(self: Box<Self>, heap: Heap<'v>) -> values::Value<'v> {
        self.alloc_value(heap)
    }
}

/// Where a spawned process is told the workspace and the CLI live, for this
/// task.
fn dirs_from_env(env: &Env) -> Dirs {
    Dirs {
        bazel_root: env.bazel_root_dir.clone(),
        aspect_root: env.aspect_root_dir.clone(),
        git_root: env.git_root_dir.clone(),
        cwd: std::env::current_dir().unwrap_or_else(|_| env.bazel_root_dir.clone()),
    }
}

fn os(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

#[starlark_module]
fn runnable_methods(registry: &mut MethodsBuilder) {
    /// The target, as it was asked for.
    #[starlark(attribute)]
    fn label<'v>(this: values::Value<'v>) -> anyhow::Result<String> {
        Ok(this.downcast_ref::<Runnable>().unwrap().label.clone())
    }

    /// The main repository's name inside runfiles trees: `_main` under
    /// bzlmod, the `WORKSPACE` name otherwise.
    #[starlark(attribute)]
    fn workspace_name<'v>(this: values::Value<'v>) -> anyhow::Result<String> {
        Ok(this
            .downcast_ref::<Runnable>()
            .unwrap()
            .workspace_name
            .clone())
    }

    /// The executable's absolute path on disk.
    #[starlark(attribute)]
    fn path<'v>(this: values::Value<'v>) -> anyhow::Result<String> {
        Ok(os(&this.downcast_ref::<Runnable>().unwrap().path))
    }

    /// The executable's path relative to the execution root, e.g.
    /// `bazel-out/k8-fastbuild/bin/pkg/tool`.
    #[starlark(attribute)]
    fn exec_path<'v>(this: values::Value<'v>) -> anyhow::Result<String> {
        Ok(this.downcast_ref::<Runnable>().unwrap().exec_path.clone())
    }

    /// The runfiles directory's path relative to the execution root:
    /// `exec_path + ".runfiles"`.
    #[starlark(attribute)]
    fn runfiles_exec_path<'v>(this: values::Value<'v>) -> anyhow::Result<String> {
        Ok(this
            .downcast_ref::<Runnable>()
            .unwrap()
            .runfiles_exec_path
            .clone())
    }

    /// The input runfiles manifest Bazel wrote next to the executable, or
    /// `None` for an executable without runfiles support.
    #[starlark(attribute)]
    fn runfiles_manifest<'v>(this: values::Value<'v>) -> anyhow::Result<NoneOr<String>> {
        Ok(NoneOr::from_option(
            this.downcast_ref::<Runnable>()
                .unwrap()
                .runfiles_manifest
                .as_deref()
                .map(os),
        ))
    }

    /// The materialized runfiles tree, `<path>.runfiles`, or `None` when the
    /// executable has no runfiles. It exists by the time you hold this value.
    #[starlark(attribute)]
    fn runfiles_dir<'v>(this: values::Value<'v>) -> anyhow::Result<NoneOr<String>> {
        Ok(NoneOr::from_option(
            this.downcast_ref::<Runnable>()
                .unwrap()
                .runfiles_dir
                .as_deref()
                .map(os),
        ))
    }

    /// `runfiles_dir/<workspace_name>`, the working directory `bazel run`
    /// starts the process in, or `None` without a runfiles tree.
    #[starlark(attribute)]
    fn workspace_dir<'v>(this: values::Value<'v>) -> anyhow::Result<NoneOr<String>> {
        Ok(NoneOr::from_option(
            this.downcast_ref::<Runnable>()
                .unwrap()
                .workspace_dir
                .as_deref()
                .map(os),
        ))
    }

    /// The target's `args` attribute, location- and make-variable-expanded
    /// and shell-tokenized the way `bazel run` does it.
    #[starlark(attribute)]
    fn args<'v>(this: values::Value<'v>) -> anyhow::Result<Vec<String>> {
        Ok(this.downcast_ref::<Runnable>().unwrap().args.clone())
    }

    /// `RunEnvironmentInfo.environment`: the variables the rule asks to be
    /// set when the target runs.
    #[starlark(attribute)]
    fn env<'v>(this: values::Value<'v>) -> anyhow::Result<Vec<(String, String)>> {
        Ok(this.downcast_ref::<Runnable>().unwrap().env.clone())
    }

    /// `RunEnvironmentInfo.inherited_environment`: variable names the rule
    /// asks to be passed through from the invoking environment. They are, by
    /// virtue of the process inheriting the CLI's environment.
    #[starlark(attribute)]
    fn inherited_env<'v>(this: values::Value<'v>) -> anyhow::Result<Vec<String>> {
        Ok(this
            .downcast_ref::<Runnable>()
            .unwrap()
            .inherited_env
            .clone())
    }

    /// The target's `tags`.
    #[starlark(attribute)]
    fn tags<'v>(this: values::Value<'v>) -> anyhow::Result<Vec<String>> {
        Ok(this.downcast_ref::<Runnable>().unwrap().tags.clone())
    }

    /// Absolute paths of every file in the target's default output group,
    /// the executable among them.
    #[starlark(attribute)]
    fn default_outputs<'v>(this: values::Value<'v>) -> anyhow::Result<Vec<String>> {
        Ok(this
            .downcast_ref::<Runnable>()
            .unwrap()
            .default_outputs
            .iter()
            .map(|p| os(p))
            .collect())
    }

    /// A `std.process.Command` set up the way `bazel run` would start this
    /// target, for callers that want to spawn it themselves.
    ///
    /// The argv is the target's `args` attribute followed by `args`. The
    /// environment is `RunEnvironmentInfo`, then `BUILD_WORKSPACE_DIRECTORY`,
    /// `BUILD_WORKING_DIRECTORY` and the `ASPECT_*` directories, then the
    /// runfiles variables when the target has a runfiles tree, then `env`,
    /// where a `None` value removes the variable. `BUILD_WORKING_DIRECTORY`
    /// and `ASPECT_WORKING_DIRECTORY` are the directory the task was invoked
    /// from, even when the build ran elsewhere through `directory`; pass
    /// them in `env` to say otherwise. `cwd` defaults to `workspace_dir`,
    /// the directory `bazel run` uses, else the directory the task was
    /// invoked from. The command runs in the CLI's process group, as
    /// `bazel run` runs its target; its streams are set as for any other
    /// command. A long-lived process that must be stopped with everything
    /// it started (a server a watch restarts) takes `process_group(0)`.
    /// Outside the terminal's foreground group, such a process is stopped
    /// by the kernel if it reads the terminal or changes its modes, so it
    /// keeps the default stdin (`/dev/null`) rather than `"inherit"`.
    ///
    /// ```python
    /// child = r.command(args = ["--port", "8080"]).process_group(0).spawn()
    /// ```
    fn command<'v>(
        this: values::Value<'v>,
        #[starlark(require = named, default = UnpackList::default())] args: UnpackList<String>,
        #[starlark(require = named, default = UnpackDictEntries::default())] env: UnpackDictEntries<
            String,
            NoneOr<String>,
        >,
        #[starlark(require = named, default = NoneOr::None)] cwd: NoneOr<String>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<Command> {
        let runnable = this.downcast_ref_err::<Runnable>().into_anyhow_result()?;
        let dirs = dirs_from_env(Env::from_eval(eval)?);
        let env: Vec<(String, Option<String>)> = env
            .entries
            .into_iter()
            .map(|(k, v)| (k, v.into_option()))
            .collect();
        let cmd = runnable.command(
            &dirs,
            &args.items,
            &env,
            cwd.into_option().as_deref().map(Path::new),
        );
        Ok(Command::from_std(cmd))
    }
}

/// What `run` spawns once its target is ready.
struct SpawnSpec {
    args: Vec<String>,
    env: Vec<(String, Option<String>)>,
    cwd: Option<PathBuf>,
    stdin: Stdio,
    stdout: Stdio,
    stderr: Stdio,
    token: CancellationToken,
    signals: Arc<Signals>,
    tx: oneshot::Sender<Result<Child, Failure>>,
}

/// Start the process `run` asked for and hand it to the `child` future.
fn spawn_child(runnable: &bazel::command::run::Runnable, dirs: &Dirs, spec: SpawnSpec) {
    let SpawnSpec {
        args,
        env,
        cwd,
        stdin,
        stdout,
        stderr,
        token,
        signals,
        tx,
    } = spec;
    let mut cmd = runnable.command(dirs, &args, &env, cwd.as_deref());
    cmd.stdin(stdin).stdout(stdout).stderr(stderr);
    let result = children::spawn(&mut cmd, &signals, &token, None, children::Kind::Process)
        .map(|(child, bound)| Child::from_parts(child, bound))
        .map_err(|e| {
            Failure::Internal(format!("failed to spawn {}: {e}", runnable.path.display()))
        });
    let _ = tx.send(result);
}

/// The Bazel command both verbs build with: the rc is resolved for it, and the
/// injected flags read that command line as it does.
const BUILD_COMMAND: &str = "build";

/// The flags both verbs add to the command line (the rc's expansion and the
/// call's `flags`), and the runfiles mode it implies; see
/// [`bazel::command::run::prepare_flags`].
/// Probed on `token`; a stop that ended the probe fails as the stop.
fn prepare_flags(
    signals: &Arc<Signals>,
    token: &CancellationToken,
    flags: &mut Vec<String>,
    startup_flags: &[String],
) -> anyhow::Result<SymlinksMode> {
    let runner = super::runner::TokenRunner(signals, token);
    let server = bazel::server::Server::new(&runner, startup_flags);
    bazel::command::run::prepare_flags(&server, flags, BUILD_COMMAND).map_err(|e| {
        // A stop that ended its probe fails the run as the stop, as a
        // build's server probe does.
        crate::engine::cancellation::settle_noted_stop(signals);
        if token.is_cancelled() && signals.root().is_cancelled() {
            return std::io::Error::other(signals.exit_for()).into();
        }
        match e {
            PrepareError::Refused(message) => RunError { message }.into(),
            PrepareError::Other(e) => e,
        }
    })
}

/// What both verbs share after the build is spawned.
struct Started {
    build: Build,
    shared: HashMap<String, SharedOutcome>,
    completed: mpsc::Receiver<String>,
    done: Arc<AtomicBool>,
    labels: LabelResolver,
    /// Each target's key, mapped to the spelling it was asked for by.
    given: HashMap<String, String>,
}

/// The build's command line, before the console's flags are added.
struct Resolved {
    flags: Vec<String>,
    startup_flags: Vec<String>,
    options: crate::engine::option_origins::OptionOrigins,
    mode: SymlinksMode,
}

/// Resolve the build's command line: `rc` is the one given, else the active
/// one from `use_rc`, else none, in which case Bazel reads its own rc files.
/// The call's own `flags` follow the rc's expansion, each with the origin its
/// label in `flag_origins` names, as on `ctx.bazel.build`; a
/// `(flag, version_condition)` pair is kept only where the rc's Bazel
/// version, else the running Bazel's, matches it.
fn resolve<'v>(
    this: values::Value<'v>,
    env: &Env,
    rc: Option<bazel::rc::Bazelrc>,
    flags: &[Either<values::StringValue<'v>, (values::StringValue<'v>, values::StringValue<'v>)>],
    flag_origins: &[String],
    cancellation: &CancellationToken,
) -> anyhow::Result<Resolved> {
    super::require_claimed_flags(this)?;
    super::check_flag_origins(flag_origins, flags.len())?;
    let rc = rc.or_else(|| super::read_active_rc(this));
    let (mut cmd, startup_flags, mut options) = match &rc {
        Some(rc) => {
            let (startup, cmd, options) = rc.resolve_with_options(BUILD_COMMAND)?;
            (cmd, startup, options)
        }
        None => (vec![], super::read_startup_flags(this)?, Vec::new()),
    };
    let extras = super::resolve_gated_flags(
        &env.signals,
        flags,
        &startup_flags,
        rc.as_ref().and_then(|rc| rc.version()),
    )?;
    options.extend(super::call_options(&extras, flag_origins)?);
    cmd.extend(extras.into_iter().map(|(_, flag)| flag));
    let options = crate::engine::option_origins::OptionOrigins::new(
        &options,
        rc.is_none(),
        &env.history.secret_values(),
    );
    let mut flags = cmd;
    let mode = prepare_flags(&env.signals, cancellation, &mut flags, &startup_flags)?;
    Ok(Resolved {
        flags,
        startup_flags,
        options,
        mode,
    })
}

/// The console processor for the build, as `ctx.bazel.build` gives one
/// (`super::console_for`): from `BazelTrait`'s output stages, when Bazel's
/// stderr is left to the CLI. Its flags are added to `flags`.
fn console_config<'v>(
    flags: &mut Vec<String>,
    stderr_free: bool,
    stdout_inherited: bool,
    directory: Option<&str>,
    eval: &mut Evaluator<'v, '_, '_>,
) -> anyhow::Result<Option<bazel::console::Config>> {
    let (mut console, _) = super::console_for(
        None,
        stderr_free,
        stdout_inherited,
        flags,
        BUILD_COMMAND,
        eval,
    )?;
    // Bazel's own relative paths are the workspace's it runs in.
    if let (Some(c), Some(root)) = (console.as_mut(), super::build::workspace_of(directory)) {
        c.link_from(root);
    }
    Ok(console)
}

#[allow(clippy::too_many_arguments)]
fn start(
    env: &Env,
    targets: &[String],
    build_events: (bool, Vec<super::build::BuildEventSink>, Vec<BuildEventIter>),
    execution_log: (bool, Vec<ExecLogSink>, Vec<super::iter::ExecLogIter>),
    resolved: Resolved,
    directory: Option<String>,
    (build_stdout, build_stderr): (Stdio, Stdio),
    console: Option<bazel::console::Config>,
    stdout_inherited: bool,
    announce: super::build::AnnounceSpawn,
    cancellation: &CancellationToken,
    spawn: Option<SpawnSpec>,
    profile: bool,
) -> anyhow::Result<Started> {
    let Resolved {
        flags,
        startup_flags,
        options,
        mode,
    } = resolved;
    let dirs = dirs_from_env(env);
    let labels = dirs.labels(directory.as_deref());
    let mut given = HashMap::new();
    let mut keys = Vec::new();
    for target in targets {
        let key = labels.normalize(target);
        if given.insert(key.clone(), target.clone()).is_none() {
            keys.push(key);
        }
    }

    let mut senders = HashMap::new();
    let mut shared = HashMap::new();
    for key in &keys {
        let (tx, rx) = oneshot::channel::<Outcome>();
        senders.insert(key.clone(), tx);
        let fut: BoxFuture<'static, Outcome> = rx
            .map(|r| {
                r.unwrap_or_else(|_| {
                    Err(Failure::Internal(
                        "the build ended before this target was resolved".to_owned(),
                    ))
                })
            })
            .boxed();
        shared.insert(key.clone(), fut.shared());
    }

    let (mut sinks, mut iters) = (build_events.1, build_events.2);
    let ours = BuildEventIter::new(env.signals.clone(), None, None);
    iters.push(ours.clone());
    let _ = &mut sinks;

    let build = Build::spawn(
        "build",
        targets.iter().cloned(),
        (true, sinks, iters),
        execution_log,
        (false, vec![]),
        flags,
        startup_flags,
        options,
        build_stdout,
        build_stderr,
        console,
        stdout_inherited,
        directory,
        announce,
        env.signals.clone(),
        &env.telemetry,
        cancellation,
        env.rt.clone(),
        &env.history,
        bazel::bes::sink::keep::Keep::default(),
        false,
        profile,
    )?;

    let recv = ours
        .take_recv()
        .ok_or_else(|| anyhow::anyhow!("the run tracker's BES subscription was not bound"))?;
    let (completed_tx, completed_rx) = mpsc::channel();
    let done = Arc::new(AtomicBool::new(false));
    // The one target `run` starts is spawned the moment it settles, from the
    // tracker's thread, or told why it never will be.
    let on_settled = spawn.map(|spec| -> OnSettled {
        Box::new(move |settled| match settled {
            Ok(runnable) => spawn_child(runnable, &dirs, spec),
            Err(failure) => {
                let _ = spec.tx.send(Err(failure.clone()));
            }
        })
    });
    let tracker = Tracker::new(
        given.clone(),
        keys.iter().cloned(),
        senders,
        completed_tx,
        mode,
        on_settled,
    );
    let done_flag = done.clone();
    std::thread::Builder::new()
        .name("bazel-run-tracker".to_owned())
        .spawn(move || tracker.run(recv, done_flag))?;

    Ok(Started {
        build,
        shared,
        completed: completed_rx,
        done,
        labels,
        given,
    })
}

fn runnable_future<'v>(shared: &SharedOutcome) -> FutureOf<'v, Runnable> {
    let fut = shared.clone();
    FutureOf::from_future(async move { fut.await.map(Runnable).map_err(failure_error) })
}

/// One target built for running: the handle `ctx.bazel.run` returns.
#[derive(ProvidesStaticType, Display, Trace, NoSerialize, Allocative)]
#[display("<bazel.run.Run {label}>")]
pub struct Run<'v> {
    label: String,
    /// The `bazel.build.Build`, as the console hooks are given it.
    #[allocative(skip)]
    build: values::Value<'v>,
    #[allocative(skip)]
    runnable: SharedOutcome,
    #[allocative(skip)]
    child: RefCell<Option<oneshot::Receiver<Result<Child, Failure>>>>,
    #[allocative(skip)]
    status: RefCell<Option<BuildStatus>>,
    #[allocative(skip)]
    signals: Arc<Signals>,
}

impl std::fmt::Debug for Run<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Run").field("label", &self.label).finish()
    }
}

impl<'v> AllocValue<'v> for Run<'v> {
    fn alloc_value(self, heap: Heap<'v>) -> values::Value<'v> {
        heap.alloc_complex_no_freeze(self)
    }
}

#[starlark_value(type = "bazel.run.Run")]
impl<'v> StarlarkValue<'v> for Run<'v> {
    fn get_methods() -> Option<&'static Methods> {
        static RES: MethodsStatic = MethodsStatic::new("run_methods", run_methods);
        Some(RES.methods())
    }
}

/// The build's status, as `build.wait()` gives it, kept in `status` for
/// the next call.
fn wait_cached<'v>(
    build: values::Value<'v>,
    status: &RefCell<Option<BuildStatus>>,
    eval: &mut Evaluator<'v, '_, '_>,
) -> anyhow::Result<BuildStatus> {
    if let Some(status) = status.borrow().as_ref() {
        return Ok(status.clone());
    }
    let got = super::build::wait(build, eval)?;
    status.replace(Some(got.clone()));
    Ok(got)
}

/// `build`, a `bazel.build.Build` value.
fn build_of(build: values::Value<'_>) -> &Build {
    build
        .downcast_ref::<Build>()
        .expect("a run handle holds a bazel.build.Build")
}

impl<'v> Run<'v> {
    fn build_status(&self, eval: &mut Evaluator<'v, '_, '_>) -> anyhow::Result<BuildStatus> {
        wait_cached(self.build, &self.status, eval)
    }

    fn take_child(&self) -> anyhow::Result<oneshot::Receiver<Result<Child, Failure>>> {
        self.child.borrow_mut().take().ok_or_else(|| {
            anyhow::anyhow!(
                "run.child was already taken for {}: the process is handed out once",
                self.label
            )
        })
    }
}

#[starlark_module]
fn run_methods(registry: &mut MethodsBuilder) {
    /// The target, as it was asked for.
    #[starlark(attribute)]
    fn label<'v>(this: values::Value<'v>) -> anyhow::Result<String> {
        Ok(this.downcast_ref::<Run<'v>>().unwrap().label.clone())
    }

    /// The built target, once it is built and its runfiles tree exists.
    /// Fails with `bazel.run.BuildError`, `bazel.run.NotBuilt` or
    /// `bazel.run.NotRunnable`. Each access is a new future over the same
    /// result.
    #[starlark(attribute)]
    fn runnable<'v>(this: values::Value<'v>) -> anyhow::Result<FutureOf<'v, Runnable>> {
        Ok(runnable_future(
            &this.downcast_ref::<Run<'v>>().unwrap().runnable,
        ))
    }

    /// The target's process, spawned the moment the target was ready. A
    /// `std.process.Child`: `wait`, `try_wait`, `stdout`, `kill` as usual.
    /// Fails the way `runnable` does when the target did not build. Handed
    /// out once; a second access is an error.
    #[starlark(attribute)]
    fn child<'v>(this: values::Value<'v>) -> anyhow::Result<FutureOf<'v, Child>> {
        let run = this.downcast_ref_err::<Run<'v>>().into_anyhow_result()?;
        let rx = run.take_child()?;
        Ok(FutureOf::from_future(async move {
            match rx.await {
                Ok(Ok(child)) => Ok(child),
                Ok(Err(failure)) => Err(failure_error(failure)),
                Err(_) => Err(anyhow::anyhow!(
                    "the build ended before the process was spawned"
                )),
            }
        }))
    }

    /// Join the build as `status()` does, ending its console, then block
    /// until the process exits and return its `std.process.ExitStatus`.
    /// Raises the build errors `runnable` would, and a console hook's error
    /// as `status()` does: before the build's error when the process never
    /// started, and once the process has exited when it did. Takes `child`,
    /// so use one or the other.
    fn wait<'v>(
        this: values::Value<'v>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<crate::engine::std::process::ExitStatus> {
        let run = this.downcast_ref_err::<Run<'v>>().into_anyhow_result()?;
        let rx = run.take_child()?;
        // The console first: its frames go on while the build runs, and its
        // end hooks run whether or not the target ever starts. A hook's error
        // waits for a started process, so none is left running past the task.
        let built = run.build_status(eval);
        let env: &Env = Env::from_eval(eval)?;
        let child = match env.signals.block(rx) {
            Ok(Ok(Ok(child))) => child,
            Ok(Ok(Err(failure))) => {
                built?;
                return Err(failure_error(failure));
            }
            Ok(Err(_)) => {
                built?;
                anyhow::bail!("the build ended before the process was spawned")
            }
            Err(exit) => return Err(exit.into()),
        };
        let status = child
            .wait_status(None)?
            .ok_or_else(|| anyhow::anyhow!("a wait without a timeout reports a status"))?;
        built?;
        Ok(crate::engine::std::process::ExitStatus(status))
    }

    /// Block until the build finishes and return its `BuildStatus`, as
    /// `bazel.build.Build`'s `wait()` does: the console's hooks answer every
    /// line it holds until it ends, then its `output_frame` and `output_end`
    /// hooks run, and a hook's error is raised here. The process, if it was
    /// spawned, keeps running. A task that uses only `child` or `runnable`
    /// calls this to end the console.
    fn status<'v>(
        this: values::Value<'v>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<BuildStatus> {
        this.downcast_ref_err::<Run<'v>>()
            .into_anyhow_result()?
            .build_status(eval)
    }

    /// `run_output_hooks()` of the build, as on `bazel.build.Build`: for a
    /// task's build loop, so held console lines are answered and frames
    /// drawn while the build runs.
    fn run_output_hooks<'v>(
        this: values::Value<'v>,
        #[starlark(require = named, default = false)] until_ended: bool,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<NoneType> {
        let run = this.downcast_ref_err::<Run<'v>>().into_anyhow_result()?;
        super::build::run_output_hooks(run.build, until_ended, eval)?;
        Ok(NoneType)
    }

    /// `output_feed()` of the build, as on `bazel.build.Build`.
    fn output_feed<'v>(
        this: values::Value<'v>,
        heap: values::Heap<'v>,
    ) -> anyhow::Result<values::Value<'v>> {
        let run = this.downcast_ref_err::<Run<'v>>().into_anyhow_result()?;
        super::build::output_feed(run.build, heap)
    }

    /// The invocation id every gRPC BES sink filed this build under, or `""`
    /// without sinks. As on `bazel.build.Build`.
    #[starlark(attribute)]
    fn sink_invocation_id<'v>(this: values::Value<'v>) -> anyhow::Result<String> {
        let run = this.downcast_ref_err::<Run<'v>>().into_anyhow_result()?;
        Ok(build_of(run.build).sink_invocation_id())
    }

    /// The invocation id of every attempt the gRPC BES sinks streamed so far,
    /// the first attempt's first, or empty without sinks. Complete once every
    /// gRPC sink's `wait()` has returned True. As on `bazel.build.Build`.
    #[starlark(attribute)]
    fn sink_invocation_ids<'v>(this: values::Value<'v>) -> anyhow::Result<Vec<String>> {
        let run = this.downcast_ref_err::<Run<'v>>().into_anyhow_result()?;
        Ok(build_of(run.build).sink_invocation_ids())
    }

    /// The build's cancellation token: cancelling it interrupts Bazel. The
    /// process has its own, the one passed as `cancellation =`.
    #[starlark(attribute)]
    fn cancellation<'v>(this: values::Value<'v>) -> anyhow::Result<cancellation::Token> {
        let run = this.downcast_ref_err::<Run<'v>>().into_anyhow_result()?;
        Ok(cancellation::Token::new(
            build_of(run.build).cancellation_token().clone(),
            run.signals.clone(),
        ))
    }
}

/// Many targets built for running: the handle `ctx.bazel.run_all` returns.
#[derive(ProvidesStaticType, Display, Trace, NoSerialize, Allocative)]
#[display("<bazel.run.Runs>")]
pub struct Runs<'v> {
    /// The `bazel.build.Build`, as the console hooks are given it.
    #[allocative(skip)]
    build: values::Value<'v>,
    #[allocative(skip)]
    shared: HashMap<String, SharedOutcome>,
    #[allocative(skip)]
    given: HashMap<String, String>,
    #[allocative(skip)]
    completed: Mutex<mpsc::Receiver<String>>,
    #[allocative(skip)]
    queue: RefCell<VecDeque<String>>,
    #[allocative(skip)]
    done: Arc<AtomicBool>,
    #[allocative(skip)]
    status: RefCell<Option<BuildStatus>>,
    #[allocative(skip)]
    labels: LabelResolver,
    #[allocative(skip)]
    signals: Arc<Signals>,
    #[allocative(skip)]
    popped: Cell<usize>,
}

impl std::fmt::Debug for Runs<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Runs")
            .field("targets", &self.shared.len())
            .finish()
    }
}

impl<'v> AllocValue<'v> for Runs<'v> {
    fn alloc_value(self, heap: Heap<'v>) -> values::Value<'v> {
        heap.alloc_complex_no_freeze(self)
    }
}

#[starlark_value(type = "bazel.run.Runs")]
impl<'v> StarlarkValue<'v> for Runs<'v> {
    fn get_methods() -> Option<&'static Methods> {
        static RES: MethodsStatic = MethodsStatic::new("runs_methods", runs_methods);
        Some(RES.methods())
    }
}

impl Runs<'_> {
    fn drain(&self) {
        let rx = self.completed.lock().unwrap();
        let mut queue = self.queue.borrow_mut();
        while let Ok(key) = rx.try_recv() {
            queue.push_back(key);
        }
    }
}

#[starlark_module]
fn runs_methods(registry: &mut MethodsBuilder) {
    /// The next target to finish building, as `(label, Future[Runnable])`
    /// in completion order, or `None` when none is ready yet. The future is
    /// already settled: `block()` returns at once, with the `Runnable` or
    /// one of `bazel.run.BuildError`, `NotBuilt`, `NotRunnable`.
    fn try_pop<'v>(
        this: values::Value<'v>,
    ) -> anyhow::Result<NoneOr<(String, FutureOf<'v, Runnable>)>> {
        let runs = this.downcast_ref_err::<Runs<'v>>().into_anyhow_result()?;
        runs.drain();
        let Some(key) = runs.queue.borrow_mut().pop_front() else {
            return Ok(NoneOr::None);
        };
        runs.popped.set(runs.popped.get() + 1);
        let label = runs.given.get(&key).cloned().unwrap_or_else(|| key.clone());
        let shared = runs
            .shared
            .get(&key)
            .ok_or_else(|| anyhow::anyhow!("no slot for {key}"))?;
        Ok(NoneOr::Other((label, runnable_future(shared))))
    }

    /// Every target has settled and been popped.
    #[starlark(attribute)]
    fn done<'v>(this: values::Value<'v>) -> anyhow::Result<bool> {
        let runs = this.downcast_ref_err::<Runs<'v>>().into_anyhow_result()?;
        runs.drain();
        Ok(runs.done.load(Ordering::SeqCst)
            && runs.queue.borrow().is_empty()
            && runs.popped.get() >= runs.shared.len())
    }

    /// The `Future[Runnable]` for one of the targets, by label, however it
    /// was spelled. Blocks on `block()` until that target settles.
    fn get<'v>(
        this: values::Value<'v>,
        #[starlark(require = pos)] label: String,
    ) -> anyhow::Result<FutureOf<'v, Runnable>> {
        let runs = this.downcast_ref_err::<Runs<'v>>().into_anyhow_result()?;
        let key = runs.labels.normalize(&label);
        let shared = runs.shared.get(&key).ok_or_else(|| {
            anyhow::anyhow!("{label} is not one of the targets this run_all was started with")
        })?;
        Ok(runnable_future(shared))
    }

    /// Block until the build finishes and return its `BuildStatus`, as
    /// `bazel.build.Build`'s `wait()` does: the console's hooks first answer
    /// every line it holds until it ends, then its last `output_frame` and
    /// its `output_end` hooks run, and a hook's error is raised here.
    fn wait<'v>(
        this: values::Value<'v>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<BuildStatus> {
        let runs = this.downcast_ref_err::<Runs<'v>>().into_anyhow_result()?;
        wait_cached(runs.build, &runs.status, eval)
    }

    /// The build's profile summary, as `profile()` on `bazel.build.Build`
    /// gives it: call `wait()` first.
    fn profile<'v>(
        this: values::Value<'v>,
    ) -> anyhow::Result<NoneOr<super::profile::ProfileSummary>> {
        let runs = this.downcast_ref_err::<Runs<'v>>().into_anyhow_result()?;
        build_of(runs.build).profile_summary()
    }

    /// `run_output_hooks()` of the build, as on `bazel.build.Build`: for a
    /// task's build loop, so held console lines are answered and frames
    /// drawn while the build runs.
    fn run_output_hooks<'v>(
        this: values::Value<'v>,
        #[starlark(require = named, default = false)] until_ended: bool,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<NoneType> {
        let runs = this.downcast_ref_err::<Runs<'v>>().into_anyhow_result()?;
        super::build::run_output_hooks(runs.build, until_ended, eval)?;
        Ok(NoneType)
    }

    /// `output_feed()` of the build, as on `bazel.build.Build`.
    fn output_feed<'v>(
        this: values::Value<'v>,
        heap: values::Heap<'v>,
    ) -> anyhow::Result<values::Value<'v>> {
        let runs = this.downcast_ref_err::<Runs<'v>>().into_anyhow_result()?;
        super::build::output_feed(runs.build, heap)
    }

    /// The invocation id every gRPC BES sink filed this build under, or `""`
    /// without sinks. As on `bazel.build.Build`.
    #[starlark(attribute)]
    fn sink_invocation_id<'v>(this: values::Value<'v>) -> anyhow::Result<String> {
        let runs = this.downcast_ref_err::<Runs<'v>>().into_anyhow_result()?;
        Ok(build_of(runs.build).sink_invocation_id())
    }

    /// The invocation id of every attempt the gRPC BES sinks streamed so far,
    /// the first attempt's first, or empty without sinks. Complete once every
    /// gRPC sink's `wait()` has returned True. As on `bazel.build.Build`.
    #[starlark(attribute)]
    fn sink_invocation_ids<'v>(this: values::Value<'v>) -> anyhow::Result<Vec<String>> {
        let runs = this.downcast_ref_err::<Runs<'v>>().into_anyhow_result()?;
        Ok(build_of(runs.build).sink_invocation_ids())
    }

    /// The build's cancellation token: cancelling it interrupts Bazel.
    #[starlark(attribute)]
    fn cancellation<'v>(this: values::Value<'v>) -> anyhow::Result<cancellation::Token> {
        let runs = this.downcast_ref_err::<Runs<'v>>().into_anyhow_result()?;
        Ok(cancellation::Token::new(
            build_of(runs.build).cancellation_token().clone(),
            runs.signals.clone(),
        ))
    }
}

type StdioArg<'v> = Option<Either<values::StringValue<'v>, Writable>>;
use either::Either;

fn stdio_arg(arg: StdioArg<'_>, field: &str) -> anyhow::Result<Stdio> {
    match arg {
        None => {
            match field {
                "stdout" => axl_types::terminal::note_untracked_writer(1),
                "stderr" => axl_types::terminal::note_untracked_writer(2),
                _ => {}
            }
            Ok(Stdio::inherit())
        }
        Some(io) => stdio_from(io, field),
    }
}

#[starlark_module]
pub(crate) fn run_natives(registry: &mut MethodsBuilder) {
    /// Build one target and run it, the way `bazel run` does, without
    /// changing any build option.
    ///
    /// The build is a plain `bazel build` under `rc`, with `flags` after the
    /// rc's expansion. It injects command options only: the `runinfo` aspect
    /// that captures the executable, the `args` attribute and
    /// `RunEnvironmentInfo`, and `--remote_download_outputs=toplevel` when
    /// `rc` and `flags` resolve to `minimal`, the same download set Bazel's
    /// run command computes. The runfiles tree is built from the manifest
    /// afterwards, so `--build_runfile_links` is left as the rc and `flags`
    /// have it and the analysis cache survives. `--nobuild_runfile_manifests`
    /// is refused with `bazel.run.Error`, as `bazel run` refuses it: before
    /// the build when `rc` or `flags` show it, and at
    /// resolution otherwise, since the aspect reports whether Bazel wrote
    /// the manifest.
    ///
    /// The process starts the moment the target is built: argv is the
    /// target's `args` followed by `args`, the environment is
    /// `RunEnvironmentInfo` plus the `BUILD_*`, `ASPECT_*` and runfiles
    /// variables plus `env` (a `None` value removes a variable), and the
    /// working directory is `cwd`, else the runfiles workspace directory
    /// `bazel run` uses. `directory` moves only the build:
    /// `BUILD_WORKING_DIRECTORY` and `ASPECT_WORKING_DIRECTORY` stay the
    /// directory the task was invoked from, so a tool built from the
    /// workspace root still acts where the user ran it. The process runs in
    /// the CLI's process group, as `bazel run` runs its target, bound to
    /// `cancellation`: cancelling the token stops the process itself. To
    /// stop everything a long-lived process starts as well, build it with
    /// `run_all` and spawn `runnable.command(...).process_group(0)`.
    ///
    /// Returns a `Run`. `run.wait()` blocks through the build and the
    /// process and returns the process's exit status; `run.child` is the
    /// `std.process.Child` for callers that want to drive it; `run.runnable`
    /// describes what was built. A failed build surfaces on those as
    /// `bazel.run.BuildError`, a target the build never produced as
    /// `bazel.run.NotBuilt`, one with no executable as
    /// `bazel.run.NotRunnable`.
    ///
    /// The process starts while Bazel's console is still open, so Bazel's
    /// last lines and the console's recap can come between the process's
    /// own. `run.wait()` and `run.status()` end the console, running its
    /// hooks as `bazel.build.Build`'s `wait()` does; a task that uses only
    /// `run.child` or `run.runnable` calls `run.status()` for that.
    ///
    /// # Arguments
    ///
    /// * `target` - The label to run. A relative label resolves from
    ///   `directory`, else the directory the task was invoked from, as
    ///   Bazel's command line reads it.
    /// * `args` - Arguments appended after the target's own `args` attribute.
    /// * `env` - Variables set on the process after everything `bazel run`
    ///   sets; `None` removes one.
    /// * `cwd` - Working directory; the runfiles workspace directory when omitted.
    /// * `stdin`, `stdout`, `stderr` - `"inherit"` (the default), `"piped"`,
    ///   `"null"`, or a writable file stream from `ctx.std.fs.create(...)`.
    /// * `rc` - The `Bazelrc` the build runs under; the active one from
    ///   `use_rc` when omitted.
    /// * `flags`, `flag_origins` - Command flags after the rc's expansion,
    ///   and where each came from, as on `ctx.bazel.build`.
    /// * `directory`, `build_events`, `execution_log`, `announce_version`,
    ///   `announce_command` - As on `ctx.bazel.build`. The build's own
    ///   stdout and stderr are left to the CLI, so Bazel's console is shown
    ///   through the `BazelTrait` output stages as `ctx.bazel.build` shows
    ///   it; the stdio knobs here are the process's.
    /// * `cancellation` - The token the process and the build are bound to;
    ///   `ctx.cancellation.root` unless given.
    ///
    /// ```python
    /// run = ctx.bazel.run("//svc:api", args = ["--port", "8080"], rc = rc)
    /// err, status = catch(run.wait, types = [bazel.run.BuildError])
    /// if err:
    ///     return err.code
    /// return status.code
    /// ```
    fn run<'v>(
        this: values::Value<'v>,
        #[starlark(require = pos)] target: values::StringValue<'v>,
        #[starlark(require = named, default = UnpackList::default())] args: UnpackList<String>,
        #[starlark(require = named, default = UnpackDictEntries::default())] env: UnpackDictEntries<
            String,
            NoneOr<String>,
        >,
        #[starlark(require = named, default = NoneOr::None)] cwd: NoneOr<String>,
        #[starlark(require = named)] stdin: Option<Either<values::StringValue<'v>, Writable>>,
        #[starlark(require = named)] stdout: Option<Either<values::StringValue<'v>, Writable>>,
        #[starlark(require = named)] stderr: Option<Either<values::StringValue<'v>, Writable>>,
        #[starlark(require = named, default = Either::Left(false))] build_events: Either<
            bool,
            UnpackList<Either<super::build::BuildEventSink, BuildEventIter>>,
        >,
        #[starlark(require = named, default = Either::Left(false))] execution_log: Either<
            bool,
            UnpackList<Either<ExecLogSink, super::iter::ExecLogIter>>,
        >,
        #[starlark(require = named, default = NoneOr::None)] rc: NoneOr<&'v bazel::rc::Bazelrc>,
        #[starlark(require = named, default = UnpackList::default())] flags: UnpackList<
            Either<values::StringValue<'v>, (values::StringValue<'v>, values::StringValue<'v>)>,
        >,
        #[starlark(require = named, default = UnpackList::default())] flag_origins: UnpackList<
            String,
        >,
        #[starlark(require = named, default = NoneOr::None)] directory: NoneOr<String>,
        #[starlark(require = named, default = false)] announce_version: bool,
        #[starlark(require = named, default = false)] announce_command: bool,
        #[starlark(require = named, default = NoneOr::None)] cancellation: NoneOr<
            &'v cancellation::Token,
        >,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<Run<'v>> {
        let execution_log = super::partition_execution_log(execution_log)?;
        let env_: &Env = Env::from_eval(eval)?;
        let token = super::cancellation_token(&env_.signals, cancellation)?;
        let (child_tx, child_rx) = oneshot::channel();
        let spec = SpawnSpec {
            args: args.items,
            env: env
                .entries
                .into_iter()
                .map(|(k, v)| (k, v.into_option()))
                .collect(),
            cwd: cwd.into_option().map(PathBuf::from),
            stdin: stdio_arg(stdin, "stdin")?,
            stdout: stdio_arg(stdout, "stdout")?,
            stderr: stdio_arg(stderr, "stderr")?,
            token: token.clone(),
            signals: env_.signals.clone(),
            tx: child_tx,
        };
        let label = target.as_str().to_owned();
        let signals = env_.signals.clone();
        let mut resolved = resolve(
            this,
            env_,
            rc.into_option().cloned(),
            &flags.items,
            &flag_origins.items,
            &token,
        )?;
        let directory = directory.into_option();
        let console = console_config(&mut resolved.flags, true, true, directory.as_deref(), eval)?;
        let build_stdio = super::resolve_stdio(NoneOr::None, None, None, console.is_some())?;
        let started = start(
            Env::from_eval(eval)?,
            std::slice::from_ref(&label),
            super::partition_build_events(build_events),
            execution_log,
            resolved,
            directory,
            build_stdio,
            console,
            true,
            super::build::AnnounceSpawn {
                version: announce_version,
                command: announce_command,
            },
            &token,
            Some(spec),
            false,
        )?;
        let key = started.labels.normalize(&label);
        let runnable = started
            .shared
            .get(&key)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("no slot for {label}"))?;
        Ok(Run {
            label,
            build: eval.heap().alloc(started.build),
            runnable,
            child: RefCell::new(Some(child_rx)),
            status: RefCell::new(None),
            signals,
        })
    }

    /// Build many targets for running, in one build, and describe each as it
    /// finishes. Spawns nothing: each `Runnable` carries what `bazel run`
    /// would set up, and `runnable.command(...)` is the process to spawn.
    ///
    /// The build is the one `ctx.bazel.run` makes, over all of `targets`,
    /// under `rc` and `flags`. Pass `--keep_going` in the rc or `flags` when
    /// one target's failure should not stop the others. `runs.try_pop()` yields
    /// `(label, Future[Runnable])` in the order targets finish, so a target
    /// can be started while the rest of the build continues; `runs.get(label)`
    /// is the same future by name; `runs.wait()` is the build's status.
    ///
    /// # Arguments
    ///
    /// * `targets` - The labels to build; relative ones resolve as on
    ///   `ctx.bazel.run`.
    /// * `rc` - The `Bazelrc` the build runs under; the active one from
    ///   `use_rc` when omitted.
    /// * `flags`, `flag_origins` - Command flags after the rc's expansion,
    ///   and where each came from, as on `ctx.bazel.build`.
    /// * `stdout`, `stderr`, `stdio` - The build's streams, as on
    ///   `ctx.bazel.build`; nothing is spawned here, so these are Bazel's.
    ///   Left to the CLI, Bazel's console is shown through the `BazelTrait`
    ///   output stages, as `ctx.bazel.build` shows it.
    /// * `directory`, `build_events`, `execution_log`, `announce_version`,
    ///   `announce_command`, `profile` - As on `ctx.bazel.build`; the
    ///   summary is `runs.profile()`.
    /// * `cancellation` - The token the build is bound to;
    ///   `ctx.cancellation.root` unless given.
    ///
    /// ```python
    /// runs = ctx.bazel.run_all(labels, rc = rc)
    /// for _ in sleep_iter(50):
    ///     popped = runs.try_pop()
    ///     if popped:
    ///         label, fut = popped
    ///         err, r = fut.catch(bazel.run.BuildError).block()
    ///         children[label] = err or r.command().spawn()
    ///     if runs.done:
    ///         break
    /// status = runs.wait()
    /// ```
    fn run_all<'v>(
        this: values::Value<'v>,
        #[starlark(require = pos)] targets: UnpackList<String>,
        #[starlark(require = named, default = Either::Left(false))] build_events: Either<
            bool,
            UnpackList<Either<super::build::BuildEventSink, BuildEventIter>>,
        >,
        #[starlark(require = named, default = Either::Left(false))] execution_log: Either<
            bool,
            UnpackList<Either<ExecLogSink, super::iter::ExecLogIter>>,
        >,
        #[starlark(require = named, default = NoneOr::None)] rc: NoneOr<&'v bazel::rc::Bazelrc>,
        #[starlark(require = named, default = UnpackList::default())] flags: UnpackList<
            Either<values::StringValue<'v>, (values::StringValue<'v>, values::StringValue<'v>)>,
        >,
        #[starlark(require = named, default = UnpackList::default())] flag_origins: UnpackList<
            String,
        >,
        #[starlark(require = named)] stdout: Option<NoneOr<Writable>>,
        #[starlark(require = named)] stderr: Option<NoneOr<Writable>>,
        #[starlark(require = named, default = NoneOr::None)] stdio: NoneOr<
            crate::engine::std::io::Stdio,
        >,
        #[starlark(require = named, default = NoneOr::None)] directory: NoneOr<String>,
        #[starlark(require = named, default = false)] announce_version: bool,
        #[starlark(require = named, default = false)] announce_command: bool,
        #[starlark(require = named, default = NoneOr::None)] cancellation: NoneOr<
            &'v cancellation::Token,
        >,
        #[starlark(require = named, default = false)] profile: bool,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<Runs<'v>> {
        let execution_log = super::partition_execution_log(execution_log)?;
        let env: &Env = Env::from_eval(eval)?;
        let token = super::cancellation_token(&env.signals, cancellation)?;
        let mut resolved = resolve(
            this,
            env,
            rc.into_option().cloned(),
            &flags.items,
            &flag_origins.items,
            &token,
        )?;
        let directory = directory.into_option();
        let stdout_inherited = stdout.is_none() && stdio.is_none();
        let console = console_config(
            &mut resolved.flags,
            stderr.is_none() && stdio.is_none(),
            stdout_inherited,
            directory.as_deref(),
            eval,
        )?;
        let build_stdio = super::resolve_stdio(stdio, stdout, stderr, console.is_some())?;
        let env: &Env = Env::from_eval(eval)?;
        let started = start(
            env,
            &targets.items,
            super::partition_build_events(build_events),
            execution_log,
            resolved,
            directory,
            build_stdio,
            console,
            stdout_inherited,
            super::build::AnnounceSpawn {
                version: announce_version,
                command: announce_command,
            },
            &token,
            None,
            profile,
        )?;
        Ok(Runs {
            build: eval.heap().alloc(started.build),
            shared: started.shared,
            given: started.given,
            completed: Mutex::new(started.completed),
            queue: RefCell::new(VecDeque::new()),
            done: started.done,
            status: RefCell::new(None),
            labels: started.labels,
            signals: env.signals.clone(),
            popped: Cell::new(0),
        })
    }
}

#[starlark_module]
pub(crate) fn register_run_types(globals: &mut starlark::environment::GlobalsBuilder) {
    const Runnable: starlark::values::starlark_value_as_type::StarlarkValueAsType<Runnable> =
        starlark::values::starlark_value_as_type::StarlarkValueAsType::new();
    const Run: starlark::values::starlark_value_as_type::StarlarkValueAsType<Run<'static>> =
        starlark::values::starlark_value_as_type::StarlarkValueAsType::new();
    const Runs: starlark::values::starlark_value_as_type::StarlarkValueAsType<Runs<'static>> =
        starlark::values::starlark_value_as_type::StarlarkValueAsType::new();
}

pub(crate) fn register_run_errors(globals: &mut starlark::environment::GlobalsBuilder) {
    use crate::engine::error::NativeError;
    globals.set("Error", RunError::native_type().error_type());
    globals.set("BuildError", BuildError::native_type().error_type());
    globals.set("NotBuilt", NotBuilt::native_type().error_type());
    globals.set("NotRunnable", NotRunnable::native_type().error_type());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_crosses_threads_is_send() {
        fn is_send<T: Send>() {}
        is_send::<Runnable>();
        is_send::<Child>();
        is_send::<SpawnSpec>();
    }

    /// `ctx.bazel.run`'s process runs in the CLI's process group, as
    /// `bazel run` runs its target, and cancelling its token stops it.
    #[cfg(unix)]
    #[test]
    fn a_run_process_runs_in_the_cli_group_and_stops_on_cancel() {
        use std::os::unix::fs::PermissionsExt;
        use std::time::{Duration, Instant};

        crate::test::default_sigint();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let _g = rt.enter();
        let signals = Signals::with_ci(false);
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("server");
        std::fs::write(
            &script,
            "#!/bin/sh\necho $$ > \"$PID_FILE.tmp\"\nmv \"$PID_FILE.tmp\" \"$PID_FILE\"\nexec sleep 30\n",
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let pid_file = dir.path().join("pids");
        let runnable = bazel::command::run::Runnable {
            label: "//:server".into(),
            workspace_name: "_main".into(),
            exec_path: "server".into(),
            runfiles_exec_path: "server.runfiles".into(),
            path: script,
            runfiles_manifest: None,
            runfiles_dir: None,
            workspace_dir: None,
            args: vec![],
            env: vec![],
            inherited_env: vec![],
            tags: vec![],
            default_outputs: vec![],
        };
        let dirs = Dirs {
            bazel_root: dir.path().to_path_buf(),
            aspect_root: dir.path().to_path_buf(),
            git_root: None,
            cwd: dir.path().to_path_buf(),
        };
        let token = CancellationToken::new();
        let (tx, mut rx) = oneshot::channel();
        spawn_child(
            &runnable,
            &dirs,
            SpawnSpec {
                args: vec![],
                env: vec![("PID_FILE".into(), Some(pid_file.display().to_string()))],
                cwd: None,
                stdin: Stdio::null(),
                stdout: Stdio::null(),
                stderr: Stdio::null(),
                token: token.clone(),
                signals,
                tx,
            },
        );
        let _child = rx.try_recv().unwrap().expect("spawned");
        let deadline = Instant::now() + Duration::from_secs(10);
        while !pid_file.exists() {
            assert!(Instant::now() < deadline, "the script never started");
            std::thread::sleep(Duration::from_millis(10));
        }
        let pid: libc::pid_t = std::fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert_eq!(
            unsafe { libc::getpgid(pid) },
            unsafe { libc::getpgrp() },
            "runs in the CLI's group"
        );
        token.cancel();
        // Reaped here, so a zombie does not read as still running.
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut reaped = false;
        while !reaped && Instant::now() < deadline {
            reaped = unsafe { libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG) } == pid;
            std::thread::sleep(Duration::from_millis(20));
        }
        if !reaped {
            unsafe { libc::kill(pid, libc::SIGKILL) };
        }
        assert!(reaped, "the process outlived the cancel");
    }
}
