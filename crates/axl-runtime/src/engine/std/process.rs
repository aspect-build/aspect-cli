use std::cell::{Cell, RefCell};
use std::process;
use std::process::Stdio;
use std::time::Duration;

#[cfg(unix)]
use std::os::unix::process::CommandExt;

use allocative::Allocative;
use anyhow::anyhow;
use derive_more::Display;
use either::Either;

use starlark::environment::Methods;
use starlark::environment::MethodsBuilder;
use starlark::environment::MethodsStatic;

use starlark::starlark_module;
use starlark::starlark_simple_value;
use starlark::values;
use starlark::values::AllocValue;
use starlark::values::Heap;
use starlark::values::NoSerialize;
use starlark::values::ProvidesStaticType;
use starlark::values::Trace;
use starlark::values::ValueLike;

use starlark::StarlarkResultExt;
use starlark::values::list::UnpackList;
use starlark::values::none::NoneOr;
use starlark::values::none::NoneType;
use starlark::values::starlark_value;
use starlark::values::typing::StarlarkNever;

use super::stream;
use crate::engine::cancellation::{Signals, Token};
use crate::engine::children::{self, Bound};
use crate::engine::store::Env;
use crate::eval::TaskExit;
use bazel::process::signal::{self, Target};
use starlark::eval::Evaluator;
use std::sync::Arc;

#[derive(Debug, Display, ProvidesStaticType, NoSerialize, Allocative)]
#[display("<std.process.Process>")]
pub struct Process {}

impl Process {
    pub fn new() -> Self {
        Self {}
    }
}

#[starlark_value(type = "std.process.Process")]
impl<'v> values::StarlarkValue<'v> for Process {
    fn get_methods() -> Option<&'static Methods> {
        static RES: MethodsStatic = MethodsStatic::new("process_methods", process_methods);
        Some(RES.methods())
    }
}

starlark_simple_value!(Process);

#[starlark_module]
pub(crate) fn process_methods(registry: &mut MethodsBuilder) {
    fn command<'v>(
        #[allow(unused)] this: values::Value<'v>,
        #[starlark(require = pos)] program: values::StringValue,
    ) -> anyhow::Result<Command> {
        Ok(Command {
            inner: RefCell::new(process::Command::new(program.as_str())),
            process_group: Cell::new(None),
        })
    }

    /// Return the current (aspect-cli) process's ID. Stable for the
    /// lifetime of this AXL evaluator and unique within the host OS
    /// at any given moment, so it's a useful per-task identifier for
    /// state files under the shared job tmpdir: each task invocation
    /// gets its own aspect-cli process and therefore its own id.
    /// Available from any ctx flavor (FeatureContext / TaskContext)
    /// — `ctx.std` is on both, and `id()` doesn't depend on a task
    /// being in scope.
    fn id<'v>(#[allow(unused)] this: values::Value<'v>) -> anyhow::Result<i32> {
        Ok(process::id() as i32)
    }

    /// End the task with exit `code` (0..=255, no default, as in Rust's
    /// `std::process::exit`) and, optionally, a `message`, with no traceback.
    /// The message prints as an `ERROR:` line for a non-zero code and `INFO:`
    /// for 0. Use it for an expected refusal, or an early "nothing to do",
    /// from however deep in the call stack it is discovered; keep `fail()` for
    /// bugs, where the traceback helps. `ASPECT_DEBUG=1` prints the traceback
    /// after the message anyway.
    ///
    /// The exit unwinds through every caller like an error: `ctx.defer`
    /// callbacks still run, but whatever the task body had yet to run does
    /// not, including a status surface's final update. A task that reports to
    /// a surface ends through its final `phases.update` instead.
    fn exit<'v>(
        #[allow(unused)] this: values::Value<'v>,
        #[starlark(require = pos)] code: i32,
        #[starlark(default = NoneOr::None)] message: NoneOr<&'v str>,
    ) -> anyhow::Result<StarlarkNever> {
        let code =
            u8::try_from(code).map_err(|_| anyhow!("exit code must be 0..=255, got {code}"))?;
        Err(TaskExit::new(code, message.into_option().map(str::to_owned)).into())
    }

    /// The absolute path `command(name)` would run, or `None` when no `PATH`
    /// entry holds an executable of that name — `which` / `command -v`.
    ///
    /// A bare name is looked up along `PATH`; a name containing a path
    /// separator is checked as given. On Unix the file must carry an execute
    /// bit; on Windows the `PATHEXT` extensions are tried.
    ///
    /// **Examples**
    ///
    /// ```python
    /// helper = "aspect" if ctx.std.process.which("aspect") else ctx.std.env.current_exe()
    /// ```
    fn which<'v>(
        #[allow(unused)] this: values::Value<'v>,
        #[starlark(require = pos)] name: &str,
        heap: Heap<'v>,
    ) -> anyhow::Result<NoneOr<values::StringValue<'v>>> {
        Ok(
            match find_executable(name, std::env::var_os("PATH").as_deref()) {
                Some(path) => NoneOr::Other(
                    heap.alloc_str(
                        path.to_str()
                            .ok_or_else(|| anyhow::anyhow!("path of `{name}` is non utf-8"))?,
                    ),
                ),
                None => NoneOr::None,
            },
        )
    }
}

#[derive(Debug, Display, Trace, ProvidesStaticType, NoSerialize, Allocative)]
#[display("<std.process.Command>")]
pub struct Command {
    #[allocative(skip)]
    inner: RefCell<process::Command>,
    #[allocative(skip)]
    process_group: Cell<Option<i32>>,
}

impl Command {
    /// Wrap a command the runtime assembled. With `own_group` the child is
    /// spawned as the leader of a new process group, so stopping it stops
    /// everything it started.
    pub(crate) fn from_std(inner: process::Command, own_group: bool) -> Self {
        Self {
            inner: RefCell::new(inner),
            process_group: Cell::new(own_group.then_some(0)),
        }
    }

    /// Only the executable is safe to include in errors: arguments and
    /// environment variables may carry credentials (for example curl --user).
    fn describe(&self) -> String {
        self.inner
            .borrow()
            .get_program()
            .to_string_lossy()
            .into_owned()
    }

    /// Spawn, bound to `cancellation` (the root unless given): cancelling
    /// that token terminates the child, and kills it after the grace.
    fn try_spawn(
        &self,
        signals: &Arc<Signals>,
        cancellation: NoneOr<&Token>,
    ) -> anyhow::Result<Child> {
        let parent = match cancellation.into_option() {
            Some(token) => token.inner().clone(),
            None => signals.default_binding(),
        };
        // The spawn's borrow of `inner` ends with this statement, before
        // `describe` borrows it again for the error.
        let spawned = children::spawn(
            &mut self.inner.borrow_mut(),
            signals,
            &parent,
            self.process_group.get(),
            children::Kind::Process,
        );
        let (child, bound) =
            spawned.map_err(|e| anyhow!("failed to spawn command {}: {}", self.describe(), e))?;
        Ok(Child {
            inner: RefCell::new(Some(child)),
            bound,
        })
    }

    fn try_status(
        &self,
        signals: &Arc<Signals>,
        cancellation: NoneOr<&Token>,
    ) -> anyhow::Result<process::ExitStatus> {
        let child = self.try_spawn(signals, cancellation)?;
        child
            .wait(None)
            .map_err(|e| anyhow!("failed to execute command {}: {}", self.describe(), e))?
            .ok_or_else(|| anyhow!("a wait without a timeout reports a status"))
    }
}

impl<'v> AllocValue<'v> for Command {
    fn alloc_value(self, heap: Heap<'v>) -> values::Value<'v> {
        heap.alloc_complex_no_freeze(self)
    }
}

#[starlark_value(type = "std.process.Command")]
impl<'v> values::StarlarkValue<'v> for Command {
    fn get_methods() -> Option<&'static Methods> {
        static RES: MethodsStatic = MethodsStatic::new("command_methods", command_methods);
        Some(RES.methods())
    }
}

/// Resolve a `stdout`/`stderr` argument to a [`Stdio`]. Accepts the mode
/// strings `"null"`/`"piped"`/`"inherit"`, or a writable file stream from
/// `fs.create(...)` — whose owned file is taken and handed to the child so its
/// output lands directly on disk. `field` names the caller for error messages.
pub(crate) fn stdio_from<'v>(
    io: Either<values::StringValue<'v>, stream::Writable>,
    field: &str,
) -> anyhow::Result<Stdio> {
    match io {
        Either::Left(mode) => match mode.as_str() {
            "null" => Ok(Stdio::null()),
            "piped" => Ok(Stdio::piped()),
            "inherit" => Ok(Stdio::inherit()),
            other => Err(anyhow!("invalid {field} type {other}")),
        },
        Either::Right(stream::Writable::File(file)) => {
            let file = file
                .lock()
                .unwrap()
                .take()
                .ok_or_else(|| anyhow!("{field} file stream has already been consumed"))?;
            Ok(Stdio::from(file))
        }
        Either::Right(_) => Err(anyhow!(
            "{field} redirect requires a file stream from fs.create(...)"
        )),
    }
}

#[starlark_module]
pub(crate) fn command_methods(registry: &mut MethodsBuilder) {
    fn arg<'v>(
        this: values::Value<'v>,
        #[starlark(require = pos)] arg: values::StringValue,
    ) -> anyhow::Result<values::Value<'v>> {
        let cmd = this.downcast_ref_err::<Command>().into_anyhow_result()?;
        cmd.inner.borrow_mut().arg(arg.as_str());
        Ok(this)
    }
    fn args<'v>(
        this: values::Value<'v>,
        #[starlark(require = pos)] args: UnpackList<values::StringValue>,
    ) -> anyhow::Result<values::Value<'v>> {
        let cmd = this.downcast_ref_err::<Command>().into_anyhow_result()?;
        cmd.inner
            .borrow_mut()
            .args(args.items.iter().map(|f| f.as_str()));
        Ok(this)
    }

    fn env<'v>(
        this: values::Value<'v>,
        #[starlark(require = pos)] key: values::StringValue,
        #[starlark(require = pos)] value: NoneOr<values::StringValue>,
    ) -> anyhow::Result<values::Value<'v>> {
        let cmd = this.downcast_ref_err::<Command>().into_anyhow_result()?;
        match value {
            NoneOr::None => cmd.inner.borrow_mut().env_remove(key.as_str()),
            NoneOr::Other(v) => cmd.inner.borrow_mut().env(key.as_str(), v.as_str()),
        };
        Ok(this)
    }

    fn current_dir<'v>(
        this: values::Value<'v>,
        #[starlark(require = pos)] dir: values::StringValue,
    ) -> anyhow::Result<values::Value<'v>> {
        let cmd = this.downcast_ref_err::<Command>().into_anyhow_result()?;
        cmd.inner.borrow_mut().current_dir(dir.as_str());
        Ok(this)
    }

    /// Assign the command to process group `group`.
    ///
    /// On Unix, `0` starts the command as the leader of a new process group.
    /// Cancelling a grouped child's token, or calling [`Child.kill`],
    /// reaches every process in the group, not just the child. This setting
    /// has no effect on Windows.
    fn process_group<'v>(
        this: values::Value<'v>,
        #[starlark(require = pos)] group: i32,
    ) -> anyhow::Result<values::Value<'v>> {
        let cmd = this.downcast_ref_err::<Command>().into_anyhow_result()?;
        if group < 0 {
            return Err(anyhow!("process group must be non-negative, got {group}"));
        }
        #[cfg(unix)]
        cmd.inner.borrow_mut().process_group(group);
        cmd.process_group.set(Some(group));
        Ok(this)
    }

    /// Configuration for the child process's standard input (stdin) handle.
    ///
    /// Defaults to [`inherit`] when used with [`spawn`] or [`status`], and
    /// defaults to [`piped`] when used with [`output`].
    fn stdin<'v>(
        this: values::Value<'v>,
        #[starlark(require = pos)] io: values::StringValue,
    ) -> anyhow::Result<values::Value<'v>> {
        let cmd = this.downcast_ref_err::<Command>().into_anyhow_result()?;
        match io.as_str() {
            "null" => cmd.inner.borrow_mut().stdin(Stdio::null()),
            "piped" => cmd.inner.borrow_mut().stdin(Stdio::piped()),
            "inherit" => cmd.inner.borrow_mut().stdin(Stdio::inherit()),
            v => return Err(anyhow::anyhow!("invalid stdin type {v}")),
        };
        Ok(this)
    }

    /// Configuration for the child process's standard output (stdout) handle.
    ///
    /// Defaults to [`inherit`] when used with [`spawn`] or [`status`], and
    /// defaults to [`piped`] when used with [`output`].
    ///
    /// Accepts the strings `"null"`, `"piped"`, `"inherit"`, or a writable file
    /// stream from `fs.create(...)` to redirect output straight to that file —
    /// letting a caller poll the child's liveness with `try_wait` and read the
    /// file afterwards instead of draining a pipe with `wait_with_output`.
    fn stdout<'v>(
        this: values::Value<'v>,
        #[starlark(require = pos)] io: Either<values::StringValue<'v>, stream::Writable>,
    ) -> anyhow::Result<values::Value<'v>> {
        let cmd = this.downcast_ref_err::<Command>().into_anyhow_result()?;
        cmd.inner.borrow_mut().stdout(stdio_from(io, "stdout")?);
        Ok(this)
    }

    /// Configuration for the child process's standard error (stderr) handle.
    ///
    /// Defaults to [`inherit`] when used with [`spawn`] or [`status`], and
    /// defaults to [`piped`] when used with [`output`].
    ///
    /// Accepts the same values as [`stdout`].
    fn stderr<'v>(
        this: values::Value<'v>,
        #[starlark(require = pos)] io: Either<values::StringValue<'v>, stream::Writable>,
    ) -> anyhow::Result<values::Value<'v>> {
        let cmd = this.downcast_ref_err::<Command>().into_anyhow_result()?;
        cmd.inner.borrow_mut().stderr(stdio_from(io, "stderr")?);
        Ok(this)
    }

    /// Executes the command as a child process, returning a handle to it.
    ///
    /// By default, stdin, stdout and stderr are inherited from the parent.
    ///
    /// The child is bound to `cancellation`, `ctx.cancellation.root` unless
    /// given: when that token is cancelled (Ctrl+C for the root) the child is
    /// sent a terminate signal, to its whole process group if it leads one,
    /// and killed three seconds later if it is still running. Bind to
    /// `ctx.cancellation.new()` to keep a child out of that and stop it
    /// yourself. A child spawned from a post-task hook or `ctx.defer` after
    /// a cancel is cleanup, not part of what was cancelled: without an
    /// explicit token it gets one of its own and runs to completion.
    fn spawn<'v>(
        this: values::Value<'v>,
        #[starlark(require = named, default = NoneOr::None)] cancellation: NoneOr<&'v Token>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<Child> {
        let cmd = this.downcast_ref_err::<Command>().into_anyhow_result()?;
        cmd.try_spawn(&Env::from_eval(eval)?.signals, cancellation)
    }

    /// Executes a command as a child process, waiting for it to finish and collecting its status.
    ///
    /// By default, stdin, stdout and stderr are inherited from the parent.
    /// The child is bound to `cancellation` as in [`spawn`], and the wait
    /// ends the task if the root is cancelled meanwhile.
    fn status<'v>(
        this: values::Value<'v>,
        #[starlark(require = named, default = NoneOr::None)] cancellation: NoneOr<&'v Token>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<ExitStatus> {
        let cmd = this.downcast_ref_err::<Command>().into_anyhow_result()?;
        if crate::engine::task_hooks::has_idle(eval) {
            let child = cmd.try_spawn(&Env::from_eval(eval)?.signals, cancellation)?;
            let status = child
                .wait_idle(None, eval)?
                .ok_or_else(|| anyhow!("a wait without a timeout reports a status"))?;
            return Ok(ExitStatus(status));
        }
        let status = cmd.try_status(&Env::from_eval(eval)?.signals, cancellation)?;
        Ok(ExitStatus(status))
    }
}

#[derive(Debug, Display, Trace, ProvidesStaticType, NoSerialize, Allocative)]
#[display("<std.process.Child>")]
pub struct Child {
    #[allocative(skip)]
    inner: RefCell<Option<process::Child>>,
    /// The child's binding to its cancellation token; `child.cancellation`.
    #[allocative(skip)]
    bound: Bound,
}

impl Child {
    /// A child the runtime spawned through `children::spawn`, as the value
    /// AXL handles it by.
    pub(crate) fn from_parts(child: process::Child, bound: Bound) -> Self {
        Self {
            inner: RefCell::new(Some(child)),
            bound,
        }
    }

    /// Wait for the child to exit, a safe point: once the root is cancelled
    /// the task's exit comes back instead. `Ok(None)` when `timeout` passes
    /// first.
    fn wait(&self, timeout: Option<Duration>) -> std::io::Result<Option<process::ExitStatus>> {
        children::wait(&self.inner, &self.bound, timeout)
    }

    /// [`Child::wait`], running the task's idle hooks every
    /// [`IDLE_EVERY`](crate::engine::task_hooks::IDLE_EVERY) meanwhile when
    /// it has any.
    fn wait_idle<'v>(
        &self,
        timeout: Option<Duration>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> std::io::Result<Option<process::ExitStatus>> {
        use crate::engine::task_hooks::{IDLE_EVERY, has_idle, idle};
        if !has_idle(eval) {
            return self.wait(timeout);
        }
        let deadline = timeout.map(|t| std::time::Instant::now() + t);
        loop {
            let slice = deadline.map_or(IDLE_EVERY, |d| {
                d.saturating_duration_since(std::time::Instant::now())
                    .min(IDLE_EVERY)
            });
            if let Some(status) = self.wait(Some(slice))? {
                return Ok(Some(status));
            }
            if deadline.is_some_and(|d| std::time::Instant::now() >= d) {
                return Ok(None);
            }
            idle(eval);
        }
    }

    /// [`Child::wait`], for runtime code outside this module.
    pub(crate) fn wait_status(
        &self,
        timeout: Option<Duration>,
    ) -> std::io::Result<Option<process::ExitStatus>> {
        self.wait(timeout)
    }
}

impl crate::engine::r#async::future::FutureAlloc for Child {
    fn alloc_value_fut<'v>(self: Box<Self>, heap: Heap<'v>) -> values::Value<'v> {
        self.alloc_value(heap)
    }
}

impl Child {
    /// The child's pid, or the group it leads, for a signal sent now. `None`
    /// once the child was reaped: its pid may be someone else's by then, so a
    /// signal after `wait()` goes nowhere.
    fn target(&self) -> anyhow::Result<Option<Target>> {
        if self.inner.borrow().is_none() {
            return Err(anyhow::anyhow!("child is no longer active"));
        }
        Ok((!self.bound.exited()).then(|| self.bound.target()))
    }
}

impl<'v> AllocValue<'v> for Child {
    fn alloc_value(self, heap: Heap<'v>) -> values::Value<'v> {
        heap.alloc_complex_no_freeze(self)
    }
}

#[starlark_value(type = "std.process.Child")]
impl<'v> values::StarlarkValue<'v> for Child {
    fn get_methods() -> Option<&'static Methods> {
        static RES: MethodsStatic = MethodsStatic::new("child_methods", child_methods);
        Some(RES.methods())
    }
}

#[starlark_module]
pub(crate) fn child_methods(registry: &mut MethodsBuilder) {
    /// The handle for reading from the child’s standard output (stdout), if it has been captured.
    /// Calling this function more than once will yield error.
    fn stdout<'v>(this: values::Value<'v>) -> anyhow::Result<stream::Readable> {
        let child = this.downcast_ref_err::<Child>().into_anyhow_result()?;

        let mut inner = child.inner.borrow_mut();

        let inner = inner
            .as_mut()
            .ok_or(anyhow::anyhow!("child is no longer active"))?;

        let child_stdout = inner.stdout.take().ok_or(anyhow!(
            r#"stdout is not available. spawn the process with stdout("piped")."#
        ))?;

        Ok(stream::Readable::from(child_stdout))
    }

    /// The handle for reading from the child’s standard error (stderr), if it has been captured.
    /// Calling this function more than once will yield error.
    fn stderr<'v>(this: values::Value<'v>) -> anyhow::Result<stream::Readable> {
        let child = this.downcast_ref_err::<Child>().into_anyhow_result()?;

        let mut inner = child.inner.borrow_mut();

        let inner = inner
            .as_mut()
            .ok_or(anyhow::anyhow!("child is no longer active"))?;

        let child_stderr = inner.stderr.take().ok_or(anyhow!(
            r#"stderr is not available. spawn the process with stderr("piped")."#
        ))?;

        Ok(stream::Readable::from(child_stderr))
    }

    /// The handle for writing to the child’s standard input (stdin), if it has been captured.
    /// Calling this function more than once will yield error.
    fn stdin<'v>(this: values::Value<'v>) -> anyhow::Result<stream::Writable> {
        let child = this.downcast_ref_err::<Child>().into_anyhow_result()?;

        let mut inner = child.inner.borrow_mut();

        let inner = inner
            .as_mut()
            .ok_or(anyhow::anyhow!("child is no longer active"))?;

        let child_stdin = inner.stdin.take().ok_or(anyhow!(
            r#"stdin is not available. spawn the process with stdin("piped")."#
        ))?;

        Ok(stream::Writable::from(child_stdin))
    }

    /// Returns the OS-assigned process identifier associated with this child.
    #[starlark(attribute)]
    fn id<'v>(this: values::Value<'v>) -> anyhow::Result<u32> {
        let child = this.downcast_ref_err::<Child>().into_anyhow_result()?;
        Ok(child
            .inner
            .borrow()
            .as_ref()
            .ok_or(anyhow::anyhow!("child is no longer active"))?
            .id())
    }

    /// The child's cancellation token, a `child()` of the one passed as
    /// `cancellation =` at the spawn (`ctx.cancellation.root` by default).
    /// `child.cancellation.cancel()` stops this one child the way
    /// cancellation does: a terminate signal (to its whole process group when
    /// it leads one), then a kill three seconds later if needed.
    #[starlark(attribute)]
    fn cancellation<'v>(this: values::Value<'v>) -> anyhow::Result<Token> {
        let child = this.downcast_ref_err::<Child>().into_anyhow_result()?;
        Ok(Token::new(
            child.bound.token().clone(),
            child.bound.signals().clone(),
        ))
    }

    /// Send the child an interrupt now, what Ctrl+C at a terminal delivers
    /// (SIGINT; a console break on Windows), to its whole process group when
    /// it leads one. One signal, no escalation; `wait()` to see the result.
    fn interrupt<'v>(this: values::Value<'v>) -> anyhow::Result<NoneType> {
        let child = this.downcast_ref_err::<Child>().into_anyhow_result()?;
        if let Some(target) = child.target()? {
            signal::interrupt(target);
        }
        Ok(NoneType)
    }

    /// Ask the child to exit now (SIGTERM; a console break on Windows), to
    /// its whole process group when it leads one. One signal, no escalation;
    /// `wait()` to see the result.
    fn terminate<'v>(this: values::Value<'v>) -> anyhow::Result<NoneType> {
        let child = this.downcast_ref_err::<Child>().into_anyhow_result()?;
        if let Some(target) = child.target()? {
            signal::terminate(target);
        }
        Ok(NoneType)
    }

    /// Forces the child process to exit (SIGKILL), and with it every process
    /// in its process group when it leads one. If the child has already
    /// exited, it is a no-op.
    fn kill<'v>(this: values::Value<'v>) -> anyhow::Result<NoneType> {
        let child = this.downcast_ref_err::<Child>().into_anyhow_result()?;
        if let Some(target) = child.target()? {
            signal::kill(target);
        }
        Ok(NoneType)
    }

    /// Waits for the child to exit completely, returning the status that it
    /// exited with. This function will continue to have the same return value
    /// after it has been called at least once.
    ///
    /// The stdin handle to the child process, if any, will be closed
    /// before waiting. This helps avoid deadlock: it ensures that the
    /// child does not block waiting for input from the parent, while
    /// the parent waits for the child to exit.
    ///
    /// The wait ends the task instead if `ctx.cancellation.root` is
    /// cancelled meanwhile and no `intercept()` is in effect; the child is
    /// already stopping by then. The task's idle hooks (`ctx.hooks.idle`)
    /// run meanwhile, as in every wait on a child.
    fn wait<'v>(
        this: values::Value<'v>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<ExitStatus> {
        let child = this.downcast_ref_err::<Child>().into_anyhow_result()?;
        child
            .wait_idle(None, eval)?
            .map(ExitStatus)
            .ok_or_else(|| anyhow!("a wait without a timeout reports a status"))
    }

    /// Check for child exit. Returns None if the child is still running,
    /// or ExitStatus if it has exited. Does not consume the child — stdout/stderr
    /// stream accessors remain callable after this returns a status, allowing pipe
    /// contents to be drained via child.stdout().read_to_string() etc.
    ///
    /// Non-blocking by default; with `timeout_ms` it waits up to that long
    /// for the child to exit before returning `None`, a bounded wait for a
    /// loop that also watches a cancellation token.
    fn try_wait<'v>(
        this: values::Value<'v>,
        #[starlark(require = named, default = 0)] timeout_ms: i32,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<values::Value<'v>> {
        let heap = eval.heap();
        let child = this.downcast_ref_err::<Child>().into_anyhow_result()?;
        if timeout_ms < 0 {
            anyhow::bail!("timeout_ms must not be negative: {timeout_ms}");
        }
        let status = if timeout_ms == 0 {
            let mut inner = child.inner.borrow_mut();
            let inner = inner
                .as_mut()
                .ok_or(anyhow::anyhow!("child is no longer active"))?;
            children::try_wait(inner, &child.bound)?
        } else {
            child.wait_idle(Some(Duration::from_millis(timeout_ms as u64)), eval)?
        };
        Ok(match status {
            None => values::Value::new_none(),
            Some(s) => heap.alloc(ExitStatus(s)),
        })
    }

    /// WARNING: Calling `wait_with_output` consumes the child instance,
    /// causing errors on subsequent calls to other methods.
    ///
    /// Simultaneously waits for the child to exit and collect all remaining
    /// output on the stdout/stderr handles, returning an `Output`
    /// instance.
    ///
    /// The stdin handle to the child process, if any, will be closed
    /// before waiting. This helps avoid deadlock: it ensures that the
    /// child does not block waiting for input from the parent, while
    /// the parent waits for the child to exit.
    ///
    /// By default, stdin, stdout and stderr are inherited from the parent.
    /// In order to capture the output into this `Result<Output>` it is
    /// necessary to create new pipes between parent and child. Use
    /// `stdout('piped')` or `stderr('piped')`, respectively.
    fn wait_with_output<'v>(
        this: values::Value<'v>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<Output> {
        use crate::engine::task_hooks::{IDLE_EVERY, has_idle, idle};
        let child = this.downcast_ref_err::<Child>().into_anyhow_result()?;
        let inner = child
            .inner
            .replace(None)
            .ok_or(anyhow::anyhow!("child is no longer active"))?;
        if has_idle(eval) {
            return Ok(Output(children::wait_with_output_while(
                inner,
                &child.bound,
                IDLE_EVERY,
                || idle(eval),
            )?));
        }
        Ok(Output(children::wait_with_output(inner, &child.bound)?))
    }
}

#[derive(Debug, Display, ProvidesStaticType, NoSerialize, Allocative)]
#[display("<std.process.ExitStatus>")]
pub struct ExitStatus(#[allocative(skip)] pub process::ExitStatus);

#[starlark_value(type = "std.process.ExitStatus")]
impl<'v> values::StarlarkValue<'v> for ExitStatus {
    fn get_methods() -> Option<&'static Methods> {
        static RES: MethodsStatic = MethodsStatic::new("exit_status_methods", exit_status_methods);
        Some(RES.methods())
    }
}
starlark_simple_value!(ExitStatus);

#[starlark_module]
pub(crate) fn exit_status_methods(registry: &mut MethodsBuilder) {
    /// Was termination successful? Signal termination is not considered a
    /// success, and success is defined as a zero exit status.
    #[starlark(attribute)]
    fn success<'v>(this: values::Value<'v>) -> anyhow::Result<bool> {
        let out = this.downcast_ref_err::<ExitStatus>().into_anyhow_result()?;
        Ok(out.0.success())
    }

    /// Returns the exit code of the process, if any.
    ///
    /// In Unix terms the return value is the **exit status**: the value passed to `exit`, if the
    /// process finished by calling `exit`.  Note that on Unix the exit status is truncated to 8
    /// bits, and that values that didn't come from a program's call to `exit` may be invented by the
    /// runtime system (often, for example, 255, 254, 127 or 126).
    ///
    /// On Unix, this will return `None` if the process was terminated by a signal.
    #[starlark(attribute)]
    fn code<'v>(this: values::Value<'v>) -> anyhow::Result<NoneOr<i32>> {
        let out = this.downcast_ref_err::<ExitStatus>().into_anyhow_result()?;
        Ok(NoneOr::from_option(out.0.code()))
    }

    /// If the process was terminated by a signal, returns that signal.
    ///
    /// In other words, if `WIFSIGNALED`, this returns `WTERMSIG`.
    ///
    /// Avability: UNIX
    #[starlark(attribute)]
    fn signal<'v>(this: values::Value<'v>) -> anyhow::Result<NoneOr<i32>> {
        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt;
            let out = this.downcast_ref_err::<ExitStatus>().into_anyhow_result()?;
            Ok(NoneOr::from_option(out.0.signal()))
        }
        #[cfg(not(unix))]
        {
            Ok(NoneOr::None)
        }
    }

    /// If the process was stopped by a signal, returns that signal.
    ///
    /// In other words, if `WIFSTOPPED`, this returns `WSTOPSIG`.  This is only possible if the status came from
    /// a `wait` system call which was passed `WUNTRACED`, and was then converted into an `ExitStatus`.
    ///
    /// Avability: UNIX
    #[starlark(attribute)]
    fn stopped_signal<'v>(this: values::Value<'v>) -> anyhow::Result<NoneOr<i32>> {
        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt;
            let out = this.downcast_ref_err::<ExitStatus>().into_anyhow_result()?;
            Ok(NoneOr::from_option(out.0.stopped_signal()))
        }
        #[cfg(not(unix))]
        {
            Ok(NoneOr::None)
        }
    }
}

#[derive(Debug, Display, ProvidesStaticType, NoSerialize, Allocative)]
#[display("<std.process.Output>")]
pub struct Output(#[allocative(skip)] pub process::Output);

#[starlark_value(type = "std.process.Output")]
impl<'v> values::StarlarkValue<'v> for Output {
    fn get_methods() -> Option<&'static Methods> {
        static RES: MethodsStatic = MethodsStatic::new("output_methods", output_methods);
        Some(RES.methods())
    }
}
starlark_simple_value!(Output);

#[starlark_module]
pub(crate) fn output_methods(registry: &mut MethodsBuilder) {
    /// The status (exit code) of the process.
    #[starlark(attribute)]
    fn status<'v>(this: values::Value<'v>) -> anyhow::Result<ExitStatus> {
        let out = this.downcast_ref_err::<Output>().into_anyhow_result()?;
        Ok(ExitStatus(out.0.status))
    }

    /// The text that the process wrote to stderr. Bytes that aren't UTF-8
    /// are replaced with U+FFFD, so a child's output never fails the read.
    #[starlark(attribute)]
    fn stderr<'v>(this: values::Value<'v>) -> anyhow::Result<String> {
        let out = this.downcast_ref_err::<Output>().into_anyhow_result()?;
        Ok(String::from_utf8_lossy(&out.0.stderr).into_owned())
    }

    /// The text that the process wrote to stdout. Bytes that aren't UTF-8
    /// are replaced with U+FFFD, so a child's output never fails the read.
    #[starlark(attribute)]
    fn stdout<'v>(this: values::Value<'v>) -> anyhow::Result<String> {
        let out = this.downcast_ref_err::<Output>().into_anyhow_result()?;
        Ok(String::from_utf8_lossy(&out.0.stdout).into_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A child's output that isn't UTF-8 reads with its bad bytes replaced.
    #[cfg(unix)]
    #[test]
    fn output_that_is_not_utf8_reads_lossily() {
        let exit = crate::test::eval(
            r#"
def _impl(ctx):
    out = ctx.std.process.command("sh").args(["-c", "printf 'caf\\351\\n'; printf 'x\\377' >&2"]) \
        .stdout("piped").stderr("piped").spawn().wait_with_output()
    if (out.stdout, out.stderr) != ("caf\ufffd\n", "x\ufffd"):
        fail("got %r and %r" % (out.stdout, out.stderr))
    return 0

Test = task(implementation = _impl)
"#,
        )
        .run_task(0)
        .expect("run_task");
        assert_eq!(exit, Some(0));
    }

    #[test]
    fn spawn_error_excludes_sensitive_args() {
        let program = "/nonexistent/program___axl_test";
        let cmd = Command {
            inner: RefCell::new(process::Command::new(program)),
            process_group: Cell::new(None),
        };
        cmd.inner.borrow_mut().args([
            "--aws-sigv4",
            "aws:amz:us-gov-west-1:s3",
            "--user",
            "ASIAFAKE:fake-secret-key",
            "-H",
            "x-amz-security-token: fake-session-token",
        ]);
        let err_msg = cmd
            .try_spawn(&Signals::new(), NoneOr::None)
            .unwrap_err()
            .to_string();
        assert!(err_msg.contains(program));
        assert!(!err_msg.contains("ASIAFAKE"));
        assert!(!err_msg.contains("fake-secret-key"));
        assert!(!err_msg.contains("fake-session-token"));
        assert!(!err_msg.contains("--user"));
    }

    #[test]
    fn status_error_excludes_sensitive_args() {
        let program = "/nonexistent/program___axl_test";
        let cmd = Command {
            inner: RefCell::new(process::Command::new(program)),
            process_group: Cell::new(None),
        };
        cmd.inner
            .borrow_mut()
            .args(["--user", "ASIAFAKE:fake-secret-key"]);
        let err_msg = cmd
            .try_status(&Signals::new(), NoneOr::None)
            .unwrap_err()
            .to_string();
        assert!(err_msg.contains(program));
        assert!(!err_msg.contains("--user"));
        assert!(!err_msg.contains("fake-secret-key"));
    }

    #[test]
    fn describe_excludes_args_and_env_vars() {
        let cmd = Command {
            inner: RefCell::new(process::Command::new("program")),
            process_group: Cell::new(None),
        };
        cmd.inner
            .borrow_mut()
            .args(["--flag1", "--flag2", "with spaces"])
            .env("SECRET_TOKEN", "super_secret");
        let description = cmd.describe();
        assert_eq!(description, "program");
    }
}

/// Resolve `name` the way a shell does against `path` (the `PATH` value): a
/// bare name against each entry in order, a name with a separator as given.
/// The first existing executable wins. Behind `which` above.
fn find_executable(name: &str, path: Option<&std::ffi::OsStr>) -> Option<std::path::PathBuf> {
    let candidate = std::path::Path::new(name);
    if candidate.components().count() > 1 {
        return executable_variants(candidate)
            .into_iter()
            .find(|p| is_executable(p));
    }
    std::env::split_paths(path?)
        .filter(|dir| !dir.as_os_str().is_empty())
        .flat_map(|dir| executable_variants(&dir.join(name)))
        .find(|p| is_executable(p))
}

#[cfg(unix)]
fn executable_variants(base: &std::path::Path) -> Vec<std::path::PathBuf> {
    vec![base.to_path_buf()]
}

#[cfg(windows)]
fn executable_variants(base: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut variants = vec![base.to_path_buf()];
    if let Some(exts) = std::env::var_os("PATHEXT") {
        for ext in std::env::split_paths(&exts) {
            let mut with_ext = base.as_os_str().to_owned();
            with_ext.push(ext.as_os_str());
            variants.push(std::path::PathBuf::from(with_ext));
        }
    }
    variants
}

#[cfg(unix)]
fn is_executable(path: &std::path::Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    path.metadata()
        .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

#[cfg(windows)]
fn is_executable(path: &std::path::Path) -> bool {
    path.is_file()
}

#[cfg(all(test, unix))]
mod which_tests {
    use super::find_executable;
    use std::os::unix::fs::PermissionsExt;

    fn file(dir: &std::path::Path, name: &str, mode: u32) -> std::path::PathBuf {
        let p = dir.join(name);
        std::fs::write(&p, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(mode)).unwrap();
        p
    }

    #[test]
    fn which_walks_path_in_order_and_requires_an_execute_bit() {
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        file(first.path(), "aspect", 0o644);
        let runnable = file(second.path(), "aspect", 0o755);
        let path = std::env::join_paths([first.path(), second.path()]).unwrap();

        // The non-executable file in the first entry is skipped; the second wins.
        assert_eq!(
            find_executable("aspect", Some(&path)),
            Some(runnable.clone())
        );
        assert_eq!(find_executable("bazel", Some(&path)), None);
        assert_eq!(find_executable("aspect", None), None);

        // A name with a separator is checked as given, not along PATH.
        assert_eq!(
            find_executable(runnable.to_str().unwrap(), Some(&path)),
            Some(runnable)
        );
        assert_eq!(
            find_executable(first.path().join("aspect").to_str().unwrap(), Some(&path)),
            None
        );
    }
}
