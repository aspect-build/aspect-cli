//! `ctx.std.process`: the child processes a task spawns.
//!
//! A stream the task does not set is the runtime's. An unmarked child reads
//! `/dev/null` and has its stdout and stderr piped through the CLI, flushed
//! as they come and copied to the task's output a line at a time; while a
//! full screen holds the terminal it has no controlling terminal either. One
//! marked `interactive(True)` gets the terminal, when there is one, and a
//! line before and after it in the task's output. A process that should
//! outlive the CLI sets its own stdout and stderr and leads its own group
//! (`process_group(0)`); one backgrounded by an unmarked child keeps its pipe,
//! and dies when it writes once the CLI, after a bounded wait, has gone.
//!
//! A child aspect-cli spawned with `bridge()` reports to this process on a
//! pipe of its own (see [`crate::engine::std::bridge`]), read through
//! `Child.bridge()`, and leads a process group of its own. One the CLI
//! started ahead of need for the TUI ([`prespawn_bridged`]) is taken with
//! `prespawned()`, or ended unseen ([`discard_prespawned`]). `exec()`
//! replaces this process with the command, the terminal given back to it
//! and the task's record ended first.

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

use super::bridge;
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
            interactive: Cell::new(false),
            chosen: Cell::new(Chosen::default()),
            added_env: RefCell::new(vec![]),
            no_tty: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            bridge: Cell::new(None),
            bridge_fd: Arc::new(std::sync::atomic::AtomicI32::new(-1)),
            bridge_env: Cell::new(false),
            bridge_dir: RefCell::new(None),
            exec_reset: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            pre_exec_set: Cell::new(false),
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

    /// The bridged child aspect-cli the CLI started ahead of need for the
    /// command the TUI was opened for (`--tui`, or `"tui":
    /// "always"`), as a `std.process.Child`, once; None when there is none,
    /// after the first call, or when `cancellation` (`ctx.cancellation.root`
    /// by default) is already cancelled, which ends the child unseen.
    ///
    /// It runs the command line typed, `--tui` taken out, as
    /// `Command.bridge(cols, rows)` with `process_group(0)` would start it
    /// while a screen is held: in the directory the CLI started in, stdin
    /// from `/dev/null`, stdout and stderr piped, leading a process group of
    /// its own with no controlling terminal. `bridge()`, `stdout()`,
    /// `stderr()`, `interrupt()`, `wait()`, `try_wait()` and the rest work
    /// as for a spawned child.
    ///
    /// Until this call it waits, having run no task and written no record.
    /// This call tells it to go on at once and binds it to `cancellation` as
    /// `spawn()` binds a child. Stopped before its own signal handlers are
    /// in place (an `interrupt()` right after this call), it ends by that
    /// signal with no record and no bridge message; later, it stops as any
    /// run does.
    fn prespawned<'v>(
        #[allow(unused)] this: values::Value<'v>,
        #[starlark(require = named, default = NoneOr::None)] cancellation: NoneOr<&'v Token>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<NoneOr<Child>> {
        let signals = Env::from_eval(eval)?.signals.clone();
        Ok(NoneOr::from_option(adopt_prespawned(
            &signals,
            cancellation.into_option(),
        )))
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

/// Force colour on (`FORCE_COLOR`, `CLICOLOR_FORCE`) for one spawn of
/// `cmd`, or take back what an earlier one forced. `added` lists the
/// variables the runtime owns on `cmd`: set or removed by it, never by the
/// task since (the task's `.env()` drops a variable from it), so a removal of
/// the runtime's own is no task's choice and a later spawn forces it again.
/// The task's values, and what the CLI inherited, are kept.
fn set_colour(cmd: &mut process::Command, added: &mut Vec<String>, colour: bool) {
    for var in ["FORCE_COLOR", "CLICOLOR_FORCE"] {
        let ours = added.iter().any(|a| a == var);
        let theirs = !ours
            && (cmd.get_envs().any(|(k, _)| k.to_string_lossy() == var)
                || std::env::var_os(var).is_some());
        if theirs {
            continue;
        }
        if colour {
            cmd.env(var, "1");
            if !ours {
                added.push(var.to_string());
            }
        } else if ours {
            cmd.env_remove(var);
        }
    }
}

#[derive(Debug, Display, Trace, ProvidesStaticType, NoSerialize, Allocative)]
#[display("<std.process.Command>")]
pub struct Command {
    #[allocative(skip)]
    inner: RefCell<process::Command>,
    #[allocative(skip)]
    process_group: Cell<Option<i32>>,
    /// Marked `interactive(True)`: given the real terminal (see [`Command::try_spawn`]).
    #[allocative(skip)]
    interactive: Cell<bool>,
    /// Which of its streams the task chose itself.
    #[allocative(skip)]
    chosen: Cell<Chosen>,
    /// The colour variables a spawn added, for the next to take back.
    #[allocative(skip)]
    added_env: RefCell<Vec<String>>,
    /// Whether this spawn drops the controlling terminal, read by the one
    /// `pre_exec` closure the command gets ([`Command::install_pre_exec`]).
    #[allocative(skip)]
    no_tty: Arc<std::sync::atomic::AtomicBool>,
    /// The screen size a bridged child is told (`bridge()`), as columns
    /// and rows.
    #[allocative(skip)]
    bridge: Cell<Option<(u16, u16)>>,
    /// The bridge's write end for this spawn, -1 for none, which the same
    /// closure puts on the child's [`bridge::FD`].
    #[allocative(skip)]
    bridge_fd: Arc<std::sync::atomic::AtomicI32>,
    /// Whether a spawn set [`bridge::VAR`] on the command, for the next
    /// to take back.
    #[allocative(skip)]
    bridge_env: Cell<bool>,
    /// The run folder the last bridged spawn made for its child
    /// ([`bridge::make_run_dir`]), for the [`Child`] it gives.
    #[allocative(skip)]
    bridge_dir: RefCell<Option<std::path::PathBuf>>,
    /// Whether the closure is for `exec()`: the signal mask emptied and
    /// [`EXEC_RESET`]'s signals at their default.
    #[allocative(skip)]
    exec_reset: Arc<std::sync::atomic::AtomicBool>,
    /// Whether the command has its `pre_exec` closure
    /// ([`Command::install_pre_exec`]).
    #[allocative(skip)]
    pre_exec_set: Cell<bool>,
}

/// The signals `exec()` puts back to their default in the command it
/// becomes.
#[cfg(unix)]
const EXEC_RESET: [libc::c_int; 6] = [
    libc::SIGINT,
    libc::SIGTERM,
    libc::SIGHUP,
    libc::SIGTSTP,
    libc::SIGQUIT,
    libc::SIGPIPE,
];

/// How an unmarked child's output reaches the CLI ([`forward`]).
enum Forward {
    /// Its stdout and stderr in one pipe, the CLI's two being one file.
    Merged(std::io::PipeReader),
    /// Whether its stdout, and its stderr, are piped apart.
    Each(bool, bool),
}

/// Which of a command's streams the task set (`stdin()`, `stdout()`,
/// `stderr()`); the others are the runtime's to choose.
#[derive(Debug, Clone, Copy, Default)]
struct Chosen {
    stdin: bool,
    stdout: bool,
    stderr: bool,
}

impl Command {
    /// Wrap a command the runtime assembled (a runnable's), spawned by the
    /// same rules as any other. With `own_group` the child is spawned as the
    /// leader of a new process group, so stopping it stops everything it
    /// started.
    pub(crate) fn from_std(inner: process::Command, own_group: bool) -> Self {
        Self {
            inner: RefCell::new(inner),
            process_group: Cell::new(own_group.then_some(0)),
            interactive: Cell::new(false),
            chosen: Cell::new(Chosen::default()),
            added_env: RefCell::new(vec![]),
            no_tty: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            bridge: Cell::new(None),
            bridge_fd: Arc::new(std::sync::atomic::AtomicI32::new(-1)),
            bridge_env: Cell::new(false),
            bridge_dir: RefCell::new(None),
            exec_reset: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            pre_exec_set: Cell::new(false),
        }
    }

    /// Set, for this spawn, what the task left to the runtime: every stream
    /// it did not choose, the colour variables and whether the child drops
    /// the controlling terminal, so a reused command keeps nothing of the
    /// last spawn. An interactive child inherits the CLI's stdin, stdout and
    /// stderr. An unmarked one reads `/dev/null`, has its stdout and stderr
    /// piped (one pipe for both when the CLI's are one file, their order
    /// kept), colour forced on (`FORCE_COLOR`, `CLICOLOR_FORCE`) when its
    /// stdout reaches a colour terminal through the CLI unless the task set
    /// them or the CLI inherited them, and while a full screen holds the
    /// terminal, no controlling terminal.
    fn streams(&self, interactive: bool) -> anyhow::Result<Forward> {
        let chosen = self.chosen.get();
        let mut cmd = self.inner.borrow_mut();
        let forward = if interactive {
            for (set, which) in [(chosen.stdin, 0), (chosen.stdout, 1), (chosen.stderr, 2)] {
                if !set {
                    match which {
                        0 => cmd.stdin(Stdio::inherit()),
                        1 => cmd.stdout(Stdio::inherit()),
                        _ => cmd.stderr(Stdio::inherit()),
                    };
                }
            }
            Forward::Each(false, false)
        } else {
            if !chosen.stdin {
                cmd.stdin(Stdio::null());
            }
            let merged = !chosen.stdout
                && !chosen.stderr
                && bazel::console::capture::stdout_is_stderrs_file();
            if merged {
                let (read, write) = std::io::pipe()?;
                cmd.stdout(write.try_clone()?);
                cmd.stderr(write);
                Forward::Merged(read)
            } else {
                if !chosen.stdout {
                    cmd.stdout(Stdio::piped());
                }
                if !chosen.stderr {
                    cmd.stderr(Stdio::piped());
                }
                Forward::Each(!chosen.stdout, !chosen.stderr)
            }
        };

        // Colour as the stream the child's stdout reaches through the CLI
        // shows it; the task's own values, and what the CLI inherited, kept.
        let colour = !interactive && !chosen.stdout && crate::color::stdout_supports_color();
        set_colour(&mut cmd, &mut self.added_env.borrow_mut(), colour);

        #[cfg(unix)]
        {
            self.no_tty.store(
                !interactive && crate::engine::std::term::screen_holds_terminal(),
                std::sync::atomic::Ordering::SeqCst,
            );
            self.install_pre_exec(&mut cmd);
        }
        Ok(forward)
    }

    /// Give the command its one `pre_exec` closure, once for its life, which
    /// reads at each fork what this spawn or exec asks: whether the child
    /// drops the controlling terminal ([`Command::no_tty`]), the bridge's
    /// write end to put on [`bridge::FD`] ([`Command::bridge_fd`]), and, for
    /// `exec()`, the signal mask emptied and [`EXEC_RESET`]'s signals at
    /// their default ([`Command::exec_reset`]).
    #[cfg(unix)]
    fn install_pre_exec(&self, cmd: &mut process::Command) {
        if self.pre_exec_set.replace(true) {
            return;
        }
        let no_tty = self.no_tty.clone();
        let bridge_fd = self.bridge_fd.clone();
        let exec_reset = self.exec_reset.clone();
        // SAFETY: only async-signal-safe calls between fork (or the exec's
        // last moment) and exec. Dropping the controlling terminal leaves the
        // process groups as they are, so cancellation reaches the child as
        // before.
        unsafe {
            cmd.pre_exec(move || {
                if exec_reset.load(std::sync::atomic::Ordering::SeqCst) {
                    let mut empty: libc::sigset_t = std::mem::zeroed();
                    libc::sigemptyset(&mut empty);
                    libc::pthread_sigmask(libc::SIG_SETMASK, &empty, std::ptr::null_mut());
                    for signo in EXEC_RESET {
                        libc::signal(signo, libc::SIG_DFL);
                    }
                }
                if no_tty.load(std::sync::atomic::Ordering::SeqCst) {
                    let fd = libc::open(c"/dev/tty".as_ptr(), libc::O_RDWR | libc::O_NOCTTY);
                    if fd >= 0 {
                        libc::ioctl(fd, libc::TIOCNOTTY as _);
                        libc::close(fd);
                    }
                }
                // The bridge's write end on its descriptor, left open
                // across the exec: `dup2` onto itself would keep its
                // close-on-exec flag, so that case clears it instead.
                let fd = bridge_fd.load(std::sync::atomic::Ordering::SeqCst);
                if fd >= 0 {
                    let placed = if fd == bridge::FD {
                        libc::fcntl(fd, libc::F_SETFD, 0)
                    } else {
                        libc::dup2(fd, bridge::FD)
                    };
                    if placed < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                }
                Ok(())
            });
        }
    }

    /// The command for a marker line: its executable's name only, as an
    /// error names it ([`Command::describe`]); its arguments may hold a
    /// credential any tool takes its own way.
    fn summary(&self) -> String {
        let cmd = self.inner.borrow();
        let program = std::path::Path::new(cmd.get_program());
        program
            .file_name()
            .unwrap_or(program.as_os_str())
            .to_string_lossy()
            .into_owned()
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
        // An interactive child is the terminal's while it runs, in the CLI's
        // own group, which the shell has in the foreground: Ctrl+Z, `fg` and
        // `bg` are the shell's as for the CLI. One leading its own group is
        // not in the foreground; a process meant to outlive the CLI is not
        // interactive.
        if self.interactive.get() && self.bridge.get().is_some() {
            return Err(anyhow!(
                "command {}: a bridged child leads its own process group, so it cannot be `interactive(True)`",
                self.describe()
            ));
        }
        if self.interactive.get() && self.process_group.get().is_some() {
            return Err(anyhow!(
                "command {}: `interactive(True)` runs the child in the CLI's own process group, so it cannot take `process_group(...)`; a process meant to outlive the CLI sets its own stdout and stderr instead",
                self.describe()
            ));
        }
        // Interactive only where there is a terminal to give it: without one
        // (CI) it runs as any other child, piped and copied.
        let interactive = self.interactive.get() && has_terminal();
        let bridge_pipe = self.bridge_pipe()?;
        let plan = self.streams(interactive)?;
        let marked = interactive.then(|| {
            let summary = self.summary();
            crate::errln!(
                "{}",
                marker_line(&format!("{summary} runs interactively"), false)
            );
            (
                summary,
                std::time::Instant::now(),
                crate::engine::std::term::suspend(),
            )
        });
        // The spawn's borrow of `inner` ends with this statement, before
        // `describe` borrows it again for the error.
        let spawned = children::spawn(
            &mut self.inner.borrow_mut(),
            signals,
            &parent,
            self.process_group.get(),
            children::Kind::Process,
        );
        if let Forward::Merged(_) = plan {
            // The command's own copies of the pipe's write end, closed so its
            // reader ends with the child's.
            let mut cmd = self.inner.borrow_mut();
            cmd.stdout(Stdio::null());
            cmd.stderr(Stdio::null());
        }
        // The child has its copy of the bridge's write end; this process's
        // goes, so the read end ends with the child.
        let bridge_read = bridge_pipe.map(|(read, _write)| read);
        self.bridge_fd
            .store(-1, std::sync::atomic::Ordering::SeqCst);
        let (mut child, bound) = match spawned {
            Ok((child, bound)) if bridge_read.is_some() => {
                bound.mark_bridged();
                (child, bound)
            }
            Ok(spawned) => spawned,
            Err(e) => {
                if let Some(dir) = self.bridge_dir.borrow_mut().take() {
                    let _ = std::fs::remove_dir_all(dir);
                }
                if marked.as_ref().is_some_and(|(_, _, suspended)| *suspended) {
                    crate::engine::std::term::resume();
                }
                return Err(anyhow!(
                    "failed to spawn command {}: {}",
                    self.describe(),
                    e
                ));
            }
        };
        let mut forwarders = vec![];
        match plan {
            Forward::Merged(read) => forwarders.push(forward(read, true)),
            Forward::Each(out, err) => {
                if out && let Some(pipe) = child.stdout.take() {
                    forwarders.push(forward(pipe, false));
                }
                if err && let Some(pipe) = child.stderr.take() {
                    forwarders.push(forward(pipe, true));
                }
            }
        }
        Ok(Child {
            inner: RefCell::new(Some(child)),
            bound,
            forwarders: RefCell::new(forwarders),
            interactive: RefCell::new(marked),
            bridged: bridge_read.is_some(),
            bridge_dir: if bridge_read.is_some() {
                self.bridge_dir.borrow_mut().take()
            } else {
                None
            },
            bridge: RefCell::new(bridge_read),
        })
    }

    /// For a spawn with `bridge()`: a pipe whose write end the child gets on
    /// [`bridge::FD`] ([`Command::streams`]' closure), both ends closed on
    /// exec here, and [`bridge::VAR`] naming this process, the descriptor
    /// and the screen size. Without, the variable a spawn of this command
    /// set taken back, and no descriptor passed.
    fn bridge_pipe(&self) -> anyhow::Result<Option<(std::io::PipeReader, std::io::PipeWriter)>> {
        let mut cmd = self.inner.borrow_mut();
        let Some((cols, rows)) = self.bridge.get() else {
            if self.bridge_env.replace(false) {
                cmd.env_remove(bridge::VAR);
            }
            self.bridge_fd
                .store(-1, std::sync::atomic::Ordering::SeqCst);
            return Ok(None);
        };
        #[cfg(not(unix))]
        {
            let _ = (cols, rows, &mut cmd);
            return Err(anyhow!(
                "command {}: `bridge()` needs a Unix system",
                self.describe()
            ));
        }
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;
            let (read, write) = std::io::pipe()?;
            let dir = bridge::make_run_dir();
            cmd.env(
                bridge::VAR,
                bridge::offer_value(process::id(), cols, rows, false, dir.as_deref()),
            );
            *self.bridge_dir.borrow_mut() = dir;
            self.bridge_env.set(true);
            self.bridge_fd
                .store(write.as_raw_fd(), std::sync::atomic::Ordering::SeqCst);
            Ok(Some((read, write)))
        }
    }

    /// `exec()`: the terminal given back (a held screen released), what
    /// stdout and stderr buffer written, and this process replaced by the
    /// command with the CLI's own stdin, stdout and stderr, an empty signal
    /// mask, and SIGINT, SIGTERM, SIGHUP, SIGTSTP, SIGQUIT and SIGPIPE at
    /// their default. Returns only when the exec fails, with this process's
    /// signal dispositions and mask as they were.
    #[cfg(unix)]
    fn exec_replacing(&self) -> anyhow::Error {
        use std::io::Write;
        if self.bridge.get().is_some() {
            return anyhow!(
                "command {}: `exec()` replaces this process, so it takes no `bridge()`",
                self.describe()
            );
        }
        crate::engine::std::term::release_all();
        let _ = std::io::stdout().flush();
        let _ = std::io::stderr().flush();
        self.no_tty
            .store(false, std::sync::atomic::Ordering::SeqCst);
        self.bridge_fd
            .store(-1, std::sync::atomic::Ordering::SeqCst);
        let mut cmd = self.inner.borrow_mut();
        if self.bridge_env.replace(false) {
            cmd.env_remove(bridge::VAR);
        }
        cmd.stdin(Stdio::inherit());
        cmd.stdout(Stdio::inherit());
        cmd.stderr(Stdio::inherit());
        // SAFETY: reading the current dispositions and this thread's mask
        // into zeroed values of their types.
        let (saved, mask) = unsafe {
            let mut saved: [libc::sigaction; EXEC_RESET.len()] = std::mem::zeroed();
            for (signo, old) in EXEC_RESET.iter().zip(saved.iter_mut()) {
                libc::sigaction(*signo, std::ptr::null(), old);
            }
            let mut mask: libc::sigset_t = std::mem::zeroed();
            libc::pthread_sigmask(libc::SIG_SETMASK, std::ptr::null(), &mut mask);
            (saved, mask)
        };
        self.install_pre_exec(&mut cmd);
        self.exec_reset
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let err = cmd.exec();
        self.exec_reset
            .store(false, std::sync::atomic::Ordering::SeqCst);
        drop(cmd);
        // SAFETY: putting back exactly what was read above.
        unsafe {
            for (signo, old) in EXEC_RESET.iter().zip(saved.iter()) {
                libc::sigaction(*signo, old, std::ptr::null_mut());
            }
            libc::pthread_sigmask(libc::SIG_SETMASK, &mask, std::ptr::null_mut());
        }
        anyhow!("failed to exec command {}: {err}", self.describe())
    }

    /// `exec()` in a run the TUI shows: the program run as this process's
    /// child in its process group, with its streams and signal
    /// dispositions as an exec would leave them, `started` once it runs
    /// (the record ended, the TUI told), then waited for, and this process
    /// ended as it ended: its exit code, or the signal that killed it
    /// raised again. Returns only when the program cannot start, having
    /// called nothing.
    #[cfg(unix)]
    fn hand_over_bridged(&self, started: impl FnOnce()) -> anyhow::Error {
        use std::io::Write;
        use std::os::unix::process::ExitStatusExt;
        if self.bridge.get().is_some() {
            return anyhow!(
                "command {}: `exec()` replaces this process, so it takes no `bridge()`",
                self.describe()
            );
        }
        let _ = std::io::stdout().flush();
        let _ = std::io::stderr().flush();
        self.no_tty
            .store(false, std::sync::atomic::Ordering::SeqCst);
        self.bridge_fd
            .store(-1, std::sync::atomic::Ordering::SeqCst);
        let mut cmd = self.inner.borrow_mut();
        if self.bridge_env.replace(false) {
            cmd.env_remove(bridge::VAR);
        }
        cmd.stdin(Stdio::inherit());
        cmd.stdout(Stdio::inherit());
        cmd.stderr(Stdio::inherit());
        self.install_pre_exec(&mut cmd);
        self.exec_reset
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let spawned = cmd.spawn();
        self.exec_reset
            .store(false, std::sync::atomic::Ordering::SeqCst);
        drop(cmd);
        let mut child = match spawned {
            Ok(child) => child,
            Err(err) => return anyhow!("failed to exec command {}: {err}", self.describe()),
        };
        bridge::set_handed_over(child.id() as i32);
        started();

        // Its end seen but not reaped (`WNOWAIT`), so its pid stays its own
        // while the run decides who ends it: the program, or a stop that
        // is ending it (and the process) already.
        loop {
            // SAFETY: waitid fills `info`, zeroed, for this process's child.
            let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
            let rc = unsafe {
                libc::waitid(
                    libc::P_PID,
                    child.id() as libc::id_t,
                    &mut info,
                    libc::WEXITED | libc::WNOWAIT,
                )
            };
            if rc == 0 || std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted
            {
                break;
            }
        }
        if !bridge::handed_over_ended() {
            loop {
                std::thread::park();
            }
        }
        let status = loop {
            match child.wait() {
                Ok(status) => break status,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => std::process::exit(1),
            }
        };
        // Reaped: its pid is free for another process, which nothing may
        // signal now.
        bridge::set_handed_over(0);
        // The run ends here: what was left of its temp console folders for
        // its end (builds still running at the hand-over) goes as it would.
        crate::engine::temp_console::end();
        if let Some(signal) = status.signal() {
            // SAFETY: this process ends here by the program's own signal.
            unsafe {
                libc::signal(signal, libc::SIG_DFL);
                libc::raise(signal);
            }
            std::process::exit(128 + signal);
        }
        std::process::exit(status.code().unwrap_or(1));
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

/// A muted `▹ text` line, as the console's updates are, in `error` for one
/// saying something failed; plain without colour.
fn marker_line(text: &str, failed: bool) -> String {
    let palette = crate::color::console_supports_color().then(crate::theme::of_process);
    let sgr = palette
        .map(|p| p.sgr(if failed { "error" } else { "muted" }))
        .unwrap_or_default();
    if sgr.is_empty() {
        format!("▹ {text}")
    } else {
        format!("{sgr}▹ {text}{}", aspect_theme::RESET)
    }
}

/// Whether the CLI has a terminal to give an interactive child: stdin and
/// stdout both one (through a full screen's capture, the screen's).
fn has_terminal() -> bool {
    use std::io::IsTerminal;
    std::io::stdin().is_terminal() && crate::engine::stdout_is_terminal()
}

/// A thread passing a child's output on ([`forward`]).
struct Forwarder {
    handle: std::thread::JoinHandle<()>,
    activity: Arc<Activity>,
}

/// What a [`forward`] thread is doing, for a wait deciding whether the
/// child's output has all been passed on.
#[derive(Default)]
struct Activity {
    /// Writing what it read: a slow reader is progress.
    busy: std::sync::atomic::AtomicBool,
    /// When it last read, in ms of [`Activity::now`].
    read_ms: std::sync::atomic::AtomicU64,
}

impl Activity {
    fn now() -> u64 {
        static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
        START
            .get_or_init(std::time::Instant::now)
            .elapsed()
            .as_millis() as u64
    }

    /// Neither writing nor having read for `grace`, counted from `since`
    /// (the reap) at the earliest: what the child wrote before it exited is
    /// in the pipe by then, so a quiet pipe after it is a grandchild's.
    fn quiet_since(&self, since: u64, grace: Duration) -> bool {
        use std::sync::atomic::Ordering::SeqCst;
        let last = self.read_ms.load(SeqCst).max(since);
        !self.busy.load(SeqCst) && Self::now().saturating_sub(last) >= grace.as_millis() as u64
    }
}

/// How long a pipe stays quiet, after its child is reaped, before its wait
/// stops waiting on it: a grandchild holding it, writing nothing.
const FORWARD_GRACE: Duration = Duration::from_millis(250);

impl std::fmt::Debug for Forwarder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Forwarder")
    }
}

/// Forwarders a wait left running, a grandchild holding the pipe: finished
/// at the CLI's exit ([`finish_forwarders`]).
static LEFT: std::sync::Mutex<Vec<std::thread::JoinHandle<()>>> = std::sync::Mutex::new(Vec::new());

/// How long the output of a child that has exited is passed on before what
/// is left is let go: after its wait (a backgrounded grandchild holding the
/// pipe, writing or not), and again at the CLI's exit.
pub const FORWARD_BOUND: Duration = Duration::from_secs(2);

/// Let the forwarders a wait left running finish, for [`FORWARD_BOUND`] at
/// most: at the CLI's exit, so what they read reaches the terminal and
/// output.log.
pub fn finish_forwarders() {
    let deadline = std::time::Instant::now() + FORWARD_BOUND;
    let left = std::mem::take(&mut *LEFT.lock().unwrap());
    for f in left {
        while !f.is_finished() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

/// The longest unended line a forwarder holds back from the output files.
const MAX_FORWARD_LINE: usize = 64 * 1024;

/// Pass what a child writes to `pipe` on to the CLI's stderr (or stdout),
/// flushed as it comes, a partial line (a progress line) as soon as nothing
/// more is waiting in the pipe,
/// and copied to the task's output a whole line at a time (an unended one
/// held back, up to [`MAX_FORWARD_LINE`], ended at the pipe's end), so it
/// never lands inside the CLI's own line. While a full screen holds the
/// terminal it goes into the screen's capture instead, whole lines too, so
/// neither its console nor the output files splice it with the CLI's. A
/// stream that takes no more (a closed pipe, `| head -1`) ends it and closes
/// `pipe`, so the child's next write fails, as it would have written there
/// itself.
///
/// - A screen takes whole lines (a line begun before it was taken, from its
///   start); without one, what comes is shown as it comes, never while a
///   screen is being released.
/// - The route is decided, and a screen fed, under the order lock, which a
///   release holds while it replays; a write to the terminal is made after,
///   without it, so a stream nobody reads holds up only this child's
///   output. A line fed to the screen is copied to the output under the
///   same lock, so a release, which holds it for its dump, has it.
/// - An unended tail waits while more is already there to read: it is shown
///   once the child goes quiet (a progress line), so a flood leaves its
///   stream at a line's end.
fn forward(
    mut pipe: impl std::io::Read + std::os::fd::AsRawFd + Send + 'static,
    stderr: bool,
) -> Forwarder {
    use std::sync::atomic::Ordering::SeqCst;
    let activity = Arc::new(Activity::default());
    let mine = activity.clone();
    let handle = std::thread::spawn(move || {
        let mut buf = [0u8; 8192];
        // Not yet copied; its first `shown` bytes written out already.
        let mut line = Vec::new();
        let mut shown = 0;
        // Whether a show of the line being gathered went into a screen's
        // capture, which copies it: then this forwarder does not.
        let mut captured = false;
        let show = |bytes: &[u8]| crate::engine::std::term::write_std_unit(stderr, bytes);
        let fd = if stderr { 2 } else { 1 };
        loop {
            match pipe.read(&mut buf) {
                Ok(0) => break,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
                Ok(n) => {
                    mine.busy.store(true, SeqCst);
                    mine.read_ms.store(Activity::now(), SeqCst);
                    line.extend_from_slice(&buf[..n]);
                    let whole = line
                        .iter()
                        .rposition(|&b| b == b'\n')
                        .map(|end| end + 1)
                        .or((line.len() > MAX_FORWARD_LINE).then_some(line.len()));
                    let mut copied = false;
                    let fed = crate::engine::std::term::forwarding(stderr, || {
                        let fed = crate::engine::std::term::feed_screen(
                            stderr,
                            &line[..whole.unwrap_or(0)],
                            shown,
                        );
                        if fed
                            && let Some(end) = whole
                            && !captured
                        {
                            crate::out::copy_std(fd, &line[..end]);
                            copied = true;
                        }
                        fed
                    });
                    let upto = if crate::engine::std::term::pipe_readable(
                        pipe.as_raw_fd(),
                        Duration::ZERO,
                    ) {
                        whole.unwrap_or(0).max(shown)
                    } else {
                        line.len()
                    };
                    let written = if fed || upto == shown {
                        Ok(())
                    } else {
                        let r = show(&line[shown..upto]);
                        shown = upto;
                        r.map(|into_capture| captured |= into_capture)
                    };
                    if let Some(end) = whole {
                        if !captured && !copied {
                            crate::out::copy_std(fd, &line[..end]);
                        }
                        captured = false;
                        line.drain(..end);
                        shown = shown.saturating_sub(end);
                    }
                    mine.busy.store(false, SeqCst);
                    if written.is_err() {
                        break;
                    }
                }
            }
        }
        if !line.is_empty() {
            let mut ended = line.clone();
            ended.push(b'\n');
            let fed = crate::engine::std::term::forwarding(stderr, || {
                let fed = crate::engine::std::term::feed_screen(stderr, &ended, shown);
                if fed && !captured {
                    crate::out::copy_std(fd, &ended);
                }
                fed
            });
            if !fed && let Ok(into_capture) = show(&line[shown..]) {
                captured |= into_capture;
            }
            if !fed && !captured {
                crate::out::copy_std(fd, &ended);
            }
        }
    });
    Forwarder { handle, activity }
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
        cmd.added_env.borrow_mut().retain(|a| a != key.as_str());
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

    /// Mark the child interactive: it may prompt, so it gets the real
    /// terminal on stdin, stdout and stderr. While a full screen the task
    /// took (`ctx.std.term.take()`) holds the terminal, it is given back for it as
    /// it starts and taken again as its wait ends. Its output is then the
    /// terminal's alone: a muted `▹ <program> runs interactively` line and
    /// `▹ … ran interactively (exit N, 1.2s); its output is in the
    /// terminal` after it are what the task's output keeps. An unmarked
    /// child has no terminal: stdin from `/dev/null`, stdout and stderr
    /// piped through the CLI (copied to the task's output, then passed on),
    /// and while a full screen holds the terminal, no controlling terminal
    /// either, so a surprise prompt fails rather than hangs. Mark a spawn
    /// interactive if it may prompt. It runs in the CLI's own process group,
    /// which the shell has in the foreground, so it cannot also take
    /// `process_group(...)`: spawning both fails.
    fn interactive<'v>(
        this: values::Value<'v>,
        #[starlark(require = pos)] on: bool,
    ) -> anyhow::Result<values::Value<'v>> {
        let cmd = this.downcast_ref_err::<Command>().into_anyhow_result()?;
        cmd.interactive.set(on);
        Ok(this)
    }

    /// Spawn the child, an aspect-cli, as a bridged child of this process:
    /// it reports to it on a pipe of its own (its fd 3, named in
    /// `ASPECT_BRIDGE` with this process's pid and the screen size `cols` by
    /// `rows` it shows the run in), which `Child.bridge()` reads, one JSON
    /// message a line. The child heeds it only as this process's child. It
    /// leads a process group of its own (`process_group(0)`, unless one was
    /// given), so a SIGINT to it as a terminal's reaches its run alone; so it
    /// cannot be `interactive(True)`. Unix only: spawning so elsewhere fails.
    fn bridge<'v>(
        this: values::Value<'v>,
        #[starlark(require = pos)] cols: i32,
        #[starlark(require = pos)] rows: i32,
    ) -> anyhow::Result<values::Value<'v>> {
        let cmd = this.downcast_ref_err::<Command>().into_anyhow_result()?;
        let size = |n: i32, what: &str| {
            u16::try_from(n)
                .ok()
                .filter(|&n| n > 0)
                .ok_or_else(|| anyhow!("bridge(): {what} must be 1 to 65535, got {n}"))
        };
        cmd.bridge
            .set(Some((size(cols, "cols")?, size(rows, "rows")?)));
        if cmd.process_group.get().is_none() {
            #[cfg(unix)]
            cmd.inner.borrow_mut().process_group(0);
            cmd.process_group.set(Some(0));
        }
        Ok(this)
    }

    /// Replace this process with the command, as a shell's `exec` does (or
    /// fzf's `become`): a held screen released first, so the terminal is as
    /// the user's shell left it, what stdout and stderr buffer written, then
    /// the command run in this process's place with the CLI's own stdin,
    /// stdout and stderr (the terminal), its arguments, environment and
    /// directory, no signal blocked and SIGINT, SIGTERM, SIGHUP, SIGTSTP,
    /// SIGQUIT and SIGPIPE at their default. Nothing after it runs: no
    /// defer, hook or closing line. A task that keeps history has its
    /// output files written out and its record ended first, as a run that
    /// handed over: no exit code, its outcome `replaced` and its closing
    /// line `replaced by <program> (exec)`. Returns only by failing, when
    /// the exec does (no such program; the record then running again), or
    /// for a command with `bridge()`. Unix only.
    ///
    /// In a run the TUI shows (a bridged child), the program does not take
    /// this process's place: it runs as this process's child, in its
    /// process group, with the same streams and signal dispositions, and
    /// this process waits for it and exits with its code (or by its
    /// signal). The TUI's Ctrl+C reaches it as the group's, a SIGTERM to
    /// this process is passed on to it, and one still running after the
    /// stop's grace (or a second signal) is killed with what is left in the
    /// run's process group, the run ending with the signal's code; the
    /// watch that stops a run once the TUI is gone stops it too (a SIGINT,
    /// then the same after three seconds).
    /// Once the program started, the TUI gets the CLI's lines left and
    /// `replaced` (`bridge::before_exec`); one that fails to start sends
    /// neither, and the task goes on.
    fn exec<'v>(
        this: values::Value<'v>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<NoneType> {
        let cmd = this.downcast_ref_err::<Command>().into_anyhow_result()?;
        #[cfg(unix)]
        {
            let history = Env::from_eval(eval)?.history.clone();
            // `exec_replacing` refuses a bridged command before anything.
            let ending = cmd.bridge.get().is_none();
            if bridge::accepted().is_some() {
                let summary = cmd.summary();
                return Err(cmd.hand_over_bridged(|| {
                    if ending {
                        history.end_for_exec(&format!("replaced by {summary} (exec)"));
                    }
                    bridge::before_exec();
                }));
            }
            if ending {
                history.end_for_exec(&format!("replaced by {} (exec)", cmd.summary()));
            }
            let err = cmd.exec_replacing();
            if ending {
                history.exec_failed();
            }
            return Err(err);
        }
        #[cfg(not(unix))]
        let _ = eval;
        #[cfg(not(unix))]
        return Err(anyhow!(
            "command {}: `exec()` needs a Unix system",
            cmd.describe()
        ));
    }

    /// Configuration for the child process's standard input (stdin) handle.
    ///
    /// Unset, it is `"null"`, or for a child marked `interactive(True)` on a
    /// terminal, `"inherit"`.
    fn stdin<'v>(
        this: values::Value<'v>,
        #[starlark(require = pos)] io: values::StringValue,
    ) -> anyhow::Result<values::Value<'v>> {
        let cmd = this.downcast_ref_err::<Command>().into_anyhow_result()?;
        cmd.chosen.set(Chosen {
            stdin: true,
            ..cmd.chosen.get()
        });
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
    /// Unset, it is piped through the CLI (copied to the task's output, then
    /// passed on to the CLI's own), or for a child marked `interactive(True)`
    /// on a terminal, `"inherit"`. A process that should outlive the CLI sets
    /// it (a file, `"null"` or `"inherit"`): a piped one dies when it writes
    /// once the CLI has gone.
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
        cmd.chosen.set(Chosen {
            stdout: true,
            ..cmd.chosen.get()
        });
        cmd.inner.borrow_mut().stdout(stdio_from(io, "stdout")?);
        Ok(this)
    }

    /// Configuration for the child process's standard error (stderr) handle.
    ///
    /// Unset, it is piped through the CLI (copied to the task's output, then
    /// passed on to the CLI's own), or for a child marked `interactive(True)`
    /// on a terminal, `"inherit"`. A process that should outlive the CLI sets
    /// it (a file, `"null"` or `"inherit"`): a piped one dies when it writes
    /// once the CLI has gone.
    ///
    /// Accepts the same values as [`stdout`].
    fn stderr<'v>(
        this: values::Value<'v>,
        #[starlark(require = pos)] io: Either<values::StringValue<'v>, stream::Writable>,
    ) -> anyhow::Result<values::Value<'v>> {
        let cmd = this.downcast_ref_err::<Command>().into_anyhow_result()?;
        cmd.chosen.set(Chosen {
            stderr: true,
            ..cmd.chosen.get()
        });
        cmd.inner.borrow_mut().stderr(stdio_from(io, "stderr")?);
        Ok(this)
    }

    /// Executes the command as a child process, returning a handle to it.
    ///
    /// Stdin, stdout and stderr the task did not set are the runtime's: see
    /// [`interactive`] and [`stdin`]/[`stdout`]/[`stderr`]. A process that
    /// should outlive the CLI sets its stdout and stderr and leads its own
    /// group (`process_group(0)`), so a Ctrl+C on the CLI does not reach it.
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
    /// Its streams are chosen as for [`spawn`].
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

/// A bridged child started ahead of need ([`prespawn_bridged`]), until
/// the TUI takes it ([`adopt_prespawned`]) or it is let go
/// ([`discard_prespawned`]).
struct Prespawned {
    child: process::Child,
    bridge: std::io::PipeReader,
    /// Where it waits for its go-ahead ([`bridge::GO_FD`]).
    go: std::io::PipeWriter,
    /// Its run folder ([`bridge::make_run_dir`]).
    dir: Option<std::path::PathBuf>,
}

static PRESPAWNED: std::sync::Mutex<Option<Prespawned>> = std::sync::Mutex::new(None);

/// Start `program` with `args` as a bridged child of this process before it
/// knows whether it will show the run, so the child's start-up runs beside
/// its own: in this process's directory and environment, stdin from
/// `/dev/null`, stdout and stderr piped, the bridge on [`bridge::FD`]
/// ([`bridge::VAR`] naming a `cols` by `rows` screen), leading a process
/// group of its own with no controlling terminal, so nothing of it reaches
/// the terminal. It waits on [`bridge::GO_FD`] before it runs its task or
/// writes a record: [`adopt_prespawned`] lets it go on,
/// [`discard_prespawned`] ends it. Once; a second is refused.
#[cfg(unix)]
pub fn prespawn_bridged(
    program: &std::path::Path,
    args: &[std::ffi::OsString],
    cols: u16,
    rows: u16,
) -> std::io::Result<()> {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    let mut slot = PRESPAWNED.lock().unwrap_or_else(|p| p.into_inner());
    if slot.is_some() {
        return Err(std::io::Error::other("a child was already started ahead"));
    }
    // Both child ends above the descriptors they go to, so placing one
    // never closes the other.
    let above = |fd: OwnedFd| -> std::io::Result<OwnedFd> {
        // SAFETY: F_DUPFD_CLOEXEC of a descriptor this process owns; the
        // copy is owned once checked.
        let copy = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 10) };
        if copy < 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(unsafe { OwnedFd::from_raw_fd(copy) })
    };
    let (bridge_read, bridge_write) = std::io::pipe()?;
    let (go_read, go_write) = std::io::pipe()?;
    let dir = bridge::make_run_dir();
    let bridge_write = above(bridge_write.into())?;
    let go_read = above(go_read.into())?;
    let (out_fd, go_fd) = (bridge_write.as_raw_fd(), go_read.as_raw_fd());
    let mut cmd = process::Command::new(program);
    cmd.args(args)
        .env(
            bridge::VAR,
            bridge::offer_value(process::id(), cols, rows, true, dir.as_deref()),
        )
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    // SAFETY: only async-signal-safe calls between fork and exec.
    unsafe {
        cmd.pre_exec(move || {
            let fd = libc::open(c"/dev/tty".as_ptr(), libc::O_RDWR | libc::O_NOCTTY);
            if fd >= 0 {
                libc::ioctl(fd, libc::TIOCNOTTY as _);
                libc::close(fd);
            }
            if libc::dup2(out_fd, bridge::FD) < 0 || libc::dup2(go_fd, bridge::GO_FD) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let child = match cmd.spawn() {
        Ok(child) => child,
        Err(e) => {
            if let Some(dir) = dir {
                let _ = std::fs::remove_dir_all(dir);
            }
            return Err(e);
        }
    };
    drop((bridge_write, go_read));
    *slot = Some(Prespawned {
        child,
        bridge: bridge_read,
        go: go_write,
        dir,
    });
    Ok(())
}

/// The child [`prespawn_bridged`] started, told to go on and bound to
/// `cancellation` (else as `spawn()` binds by default), as the
/// `std.process.Child` AXL handles; None when there is none or it was
/// taken, and None when that token is already cancelled, the child then
/// ended unseen ([`end_unseen`]) rather than started only to be stopped.
fn adopt_prespawned(signals: &Arc<Signals>, cancellation: Option<&Token>) -> Option<Child> {
    use std::io::Write;
    let taken = PRESPAWNED
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .take()?;
    let parent = match cancellation {
        Some(token) => token.inner().clone(),
        None => signals.default_binding(),
    };
    if parent.is_cancelled() {
        end_unseen(taken);
        return None;
    }
    let Prespawned {
        child,
        bridge,
        mut go,
        dir,
    } = taken;
    let pid = child.id();
    let bound = children::bind(
        signals,
        &parent,
        pid,
        Some(pid as i32),
        children::Kind::Process,
    );
    bound.mark_bridged();
    // A child that already ended (a parse error) reads nothing: no error.
    let _ = go.write_all(bridge::GO);
    Some(Child {
        inner: RefCell::new(Some(child)),
        bound,
        forwarders: RefCell::new(vec![]),
        interactive: RefCell::new(None),
        bridged: true,
        bridge_dir: dir,
        bridge: RefCell::new(Some(bridge)),
    })
}

/// End the child [`prespawn_bridged`] started, if nobody took it
/// ([`end_unseen`]). Whether there was one.
pub fn discard_prespawned() -> bool {
    let Some(taken) = PRESPAWNED.lock().unwrap_or_else(|p| p.into_inner()).take() else {
        return false;
    };
    end_unseen(taken);
    true
}

/// End `taken`, a child started ahead that was never told to go on: its
/// go-ahead pipe closed, so it runs nothing, its group killed, and it
/// reaped, all without a word.
fn end_unseen(taken: Prespawned) {
    let Prespawned {
        mut child,
        bridge,
        go,
        dir,
    } = taken;
    drop((go, bridge));
    signal::kill(Target::Group(child.id() as i32));
    let _ = child.wait();
    if let Some(dir) = dir {
        let _ = std::fs::remove_dir_all(dir);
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
    /// The threads passing on its piped stdout and stderr ([`forward`]).
    #[allocative(skip)]
    forwarders: RefCell<Vec<Forwarder>>,

    /// An interactive child's command, start, and whether it suspended a
    /// screen: for the line after it, and to take the screen again.
    #[allocative(skip)]
    interactive: RefCell<Option<(String, std::time::Instant, bool)>>,
    /// Whether it was spawned with `bridge()`.
    #[allocative(skip)]
    bridged: bool,
    /// A bridged child's run folder ([`bridge::make_run_dir`]).
    #[allocative(skip)]
    bridge_dir: Option<std::path::PathBuf>,
    /// The bridge's read end, until `bridge()` takes it.
    #[allocative(skip)]
    bridge: RefCell<Option<std::io::PipeReader>>,
}

impl Child {
    /// A child the runtime spawned through `children::spawn`, as the value
    /// AXL handles it by.
    pub(crate) fn from_parts(child: process::Child, bound: Bound) -> Self {
        Self {
            inner: RefCell::new(Some(child)),
            bound,
            forwarders: RefCell::new(vec![]),
            interactive: RefCell::new(None),
            bridged: false,
            bridge_dir: None,
            bridge: RefCell::new(None),
        }
    }

    /// Wait for the child to exit, a safe point: once the root is cancelled
    /// the task's exit comes back instead. `Ok(None)` when `timeout` passes
    /// first. Once it has exited, what it wrote is passed on in full, and an
    /// interactive one's screen taken again and its line written.
    fn wait(&self, timeout: Option<Duration>) -> std::io::Result<Option<process::ExitStatus>> {
        let status = children::wait(&self.inner, &self.bound, timeout)?;
        if let Some(status) = &status {
            self.ended(status);
        }
        Ok(status)
    }

    /// What follows the child's exit: its output passed on, and an
    /// interactive one's screen back and the line after it.
    fn ended(&self, status: &process::ExitStatus) {
        // Its output passed on until its pipes end, a pipe still open (a
        // grandchild holding it) until it has been quiet for [`FORWARD_GRACE`]
        // since the reap, for [`FORWARD_BOUND`] at most, or until the wait is
        // cancelled; what is left is finished at exit.
        let reaped = Activity::now();
        let deadline = std::time::Instant::now() + FORWARD_BOUND;
        for f in self.forwarders.borrow_mut().drain(..) {
            while !f.handle.is_finished()
                && std::time::Instant::now() < deadline
                && !f.activity.quiet_since(reaped, FORWARD_GRACE)
                && !self.bound.token().is_cancelled()
            {
                std::thread::sleep(Duration::from_millis(2));
            }
            if f.handle.is_finished() {
                let _ = f.handle.join();
            } else {
                LEFT.lock().unwrap().push(f.handle);
            }
        }
        if let Some((summary, started, suspended)) = self.interactive.borrow_mut().take() {
            if suspended {
                crate::engine::std::term::resume();
            }
            let code = status
                .code()
                .map_or_else(|| "signal".to_string(), |c| c.to_string());
            let took = started.elapsed();
            let text = format!(
                "{summary} ran interactively (exit {code}, {}.{}s); its output is in the terminal",
                took.as_secs(),
                took.subsec_millis() / 100
            );
            crate::errln!("{}", marker_line(&text, !status.success()));
        }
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

    /// The bridge a child spawned with `bridge()` reports on, to read with
    /// `poller()`: one JSON message a line. Once: a second call fails, as
    /// does one for a child spawned without it.
    fn bridge<'v>(this: values::Value<'v>) -> anyhow::Result<stream::Readable> {
        let child = this.downcast_ref_err::<Child>().into_anyhow_result()?;
        if !child.bridged {
            return Err(anyhow!(
                "the child has no bridge: spawn it with `bridge(cols, rows)`"
            ));
        }
        let pipe = child
            .bridge
            .borrow_mut()
            .take()
            .ok_or_else(|| anyhow!("the child's bridge was already taken"))?;
        Ok(stream::Readable::from(pipe))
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

    /// A bridged child's run folder: a private folder in the temp dir
    /// (`aspect-tui-*`) its parent made for it, named in its
    /// `ASPECT_BRIDGE`, where a run that keeps no history writes what the
    /// parent follows (its builds' events). The parent removes it once the
    /// run is read. None for any other child, or where none could be made.
    #[starlark(attribute)]
    fn bridge_dir<'v>(this: values::Value<'v>) -> anyhow::Result<NoneOr<String>> {
        let child = this.downcast_ref_err::<Child>().into_anyhow_result()?;
        Ok(NoneOr::from_option(
            child
                .bridge_dir
                .as_ref()
                .map(|d| d.to_string_lossy().into_owned()),
        ))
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
            let status = children::try_wait(inner, &child.bound)?;
            if let Some(status) = &status {
                child.ended(status);
            }
            status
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
    /// A stream the task did not set is passed on through the CLI, not
    /// collected: to collect it into this `Output`, set `stdout('piped')` or
    /// `stderr('piped')`.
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
        let output = if has_idle(eval) {
            children::wait_with_output_while(inner, &child.bound, IDLE_EVERY, || idle(eval))?
        } else {
            children::wait_with_output(inner, &child.bound)?
        };
        child.ended(&output.status);
        Ok(Output(output))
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

    /// A task's run of `script` under `sh`, as `command(...)` spawns it,
    /// `chain` appended to the command; what the script wrote to its file.
    fn run_child(script: &str, chain: &str) -> String {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out");
        let path = path.display();
        let result = crate::test::eval(&format!(
            r#"
def _impl(ctx):
    ctx.std.process.command("sh").args(["-c", """{script}""", "sh", "{path}"]){chain}.spawn().wait()
    return 0

t = task(implementation = _impl)
"#
        ))
        .run_task(0);
        assert_eq!(result.expect("run_task"), Some(0));
        std::fs::read_to_string(dir.path().join("out")).unwrap_or_default()
    }

    /// An unmarked child reads no terminal: stdin is `/dev/null`, at its end
    /// at once.
    #[test]
    fn an_unmarked_child_reads_dev_null() {
        let got = run_child(
            r#"if [ -t 0 ]; then echo tty; else echo notty; fi > "$1"; if read x; then echo read >> "$1"; else echo eof >> "$1"; fi"#,
            "",
        );
        assert_eq!(got, "notty\neof\n");
    }

    /// A grandchild still holding the pipe does not hold the child's wait:
    /// once the child exits its output is waited on only briefly.
    #[test]
    fn a_grandchild_holding_the_pipe_does_not_hold_the_wait() {
        let started = std::time::Instant::now();
        let got = run_child(r#"sleep 5 & echo started > $1"#, "");
        assert_eq!(got, "started\n");
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "{:?}",
            started.elapsed()
        );
    }

    /// A grandchild that keeps writing holds the child's wait for
    /// `FORWARD_BOUND` at most: the task moves on.
    #[test]
    fn a_chatty_grandchild_holds_the_wait_for_the_bound_at_most() {
        let started = std::time::Instant::now();
        let got = run_child(
            r#"(i=0; while [ $i -lt 50 ]; do echo x; sleep 0.2; i=$((i+1)); done) & echo started > $1"#,
            "",
        );
        assert_eq!(got, "started\n");
        assert!(
            started.elapsed() < FORWARD_BOUND + Duration::from_secs(2),
            "{:?}",
            started.elapsed()
        );
    }

    /// An interactive child runs in the CLI's own group: one asked to lead
    /// its own is refused at spawn, saying why.
    #[test]
    fn interactive_and_a_process_group_are_refused() {
        let result = crate::test::eval(
            r#"
def _impl(ctx):
    ctx.std.process.command("true").interactive(True).process_group(0).spawn().wait()
    return 0

t = task(implementation = _impl)
"#,
        )
        .run_task(0);
        let err = format!("{:#}", result.expect_err("refused"));
        assert!(err.contains("cannot take `process_group(...)`"), "{err}");
    }

    /// A bridged child gets the bridge's write end on fd 3 and
    /// `ASPECT_BRIDGE` naming this process, the descriptor and the size; the
    /// read end is `bridge()`'s, once. A spawn without `bridge()` has
    /// neither, nor does a reuse of the command after it.
    #[cfg(unix)]
    #[test]
    fn a_bridged_child_writes_on_fd_3() {
        let script = r#"
def _impl(ctx):
    cmd = ctx.std.process.command("sh").args(["-c", 'echo "$ASPECT_BRIDGE" >&3; echo on-3 >&3'])
    child = cmd.bridge(120, 40).stdout("null").spawn()
    child.wait()
    got = child.bridge().read_to_string()
    dir = child.bridge_dir
    if not dir or not dir.rpartition("/")[2].startswith("aspect-tui-") or not ctx.std.fs.is_dir(dir):
        fail("no run folder: %r" % dir)
    want = '{"pid":%d,"fd":3,"cols":120,"rows":40,"dir":"%s"}\non-3\n' % (ctx.std.process.id(), dir)
    if got != want:
        fail("got %r, want %r" % (got, want))
    ctx.std.fs.remove_dir_all(dir)
    plain = ctx.std.process.command("sh").args(["-c", 'test -z "$ASPECT_BRIDGE" && ! { true >&3; } 2>/dev/null']).spawn()
    if plain.wait().code != 0:
        fail("a plain child has a bridge")
    return 0

t = task(implementation = _impl)
"#;
        assert_eq!(
            crate::test::eval(script).run_task(0).expect("runs"),
            Some(0)
        );
        for (body, want) in [
            (
                r#"child = ctx.std.process.command("true").spawn()
    child.wait()
    child.bridge()"#,
                "the child has no bridge",
            ),
            (
                r#"child = ctx.std.process.command("true").bridge(80, 24).spawn()
    child.wait()
    child.bridge()
    ctx.std.fs.remove_dir_all(child.bridge_dir)
    child.bridge()"#,
                "already taken",
            ),
            (
                r#"ctx.std.process.command("true").bridge(0, 24)"#,
                "cols must be 1 to 65535",
            ),
            (
                r#"ctx.std.process.command("/nonexistent/program").exec()"#,
                "failed to exec command /nonexistent/program",
            ),
            (
                r#"ctx.std.process.command("true").bridge(80, 24).exec()"#,
                "takes no `bridge()`",
            ),
        ] {
            let script = format!(
                "def _impl(ctx):\n    {body}\n    return 0\n\nt = task(implementation = _impl)\n"
            );
            let err = format!(
                "{:#}",
                crate::test::eval(&script).run_task(0).expect_err(want)
            );
            assert!(err.contains(want), "{want}: {err}");
        }
    }

    /// A command spawned twice decides each spawn afresh, its exit polled
    /// with `try_wait` as well as waited.
    #[test]
    fn a_reused_command_spawns_again() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out");
        let path = path.display();
        let result = crate::test::eval(&format!(
            r#"
load("@std//time.axl", "sleep")

def _impl(ctx):
    cmd = ctx.std.process.command("sh").args(["-c", "echo x >> $1", "sh", "{path}"])
    cmd.spawn().wait()
    child = cmd.spawn()
    for _ in range(1000):
        if child.try_wait() != None:
            break
        sleep(5)
    return 0

t = task(implementation = _impl)
"#
        ))
        .run_task(0);
        assert_eq!(result.expect("run_task"), Some(0));
        let got = std::fs::read_to_string(dir.path().join("out")).unwrap();
        assert_eq!(got, "x\nx\n");
    }

    /// Colour forced, taken back, then forced again on one command: the
    /// runtime's own removal is no task's choice. A task's own setting
    /// after it is kept.
    #[test]
    fn colour_comes_back_on_a_reused_command() {
        let forced = |cmd: &process::Command| {
            cmd.get_envs()
                .find(|(k, _)| *k == "FORCE_COLOR")
                .and_then(|(_, v)| v)
                .map(|v| v.to_string_lossy().into_owned())
        };
        let mut cmd = process::Command::new("true");
        let mut added = vec![];
        if std::env::var_os("FORCE_COLOR").is_some() {
            return;
        }
        set_colour(&mut cmd, &mut added, true);
        assert_eq!(forced(&cmd).as_deref(), Some("1"));
        set_colour(&mut cmd, &mut added, false);
        assert_eq!(forced(&cmd), None);
        set_colour(&mut cmd, &mut added, true);
        assert_eq!(forced(&cmd).as_deref(), Some("1"), "forced again");
        added.retain(|a| a != "FORCE_COLOR");
        cmd.env("FORCE_COLOR", "0");
        set_colour(&mut cmd, &mut added, true);
        assert_eq!(forced(&cmd).as_deref(), Some("0"), "the task's own kept");
    }

    /// A task's own `FORCE_COLOR` is the child's, never overridden.
    #[test]
    fn a_tasks_own_force_color_is_kept() {
        let got = run_child(r#"echo "$FORCE_COLOR" > $1"#, r#".env("FORCE_COLOR", "0")"#);
        assert_eq!(got, "0\n");
    }

    /// An interactive child's marker names only its executable: an argument
    /// may hold a credential.
    #[test]
    fn a_marker_names_only_the_executable() {
        let cmd = Command::from_std(process::Command::new("/usr/bin/curl"), false);
        cmd.inner
            .borrow_mut()
            .args(["--user", "me:s3cret", "https://example.com"]);
        assert_eq!(cmd.summary(), "curl");
    }

    #[test]
    fn spawn_error_excludes_sensitive_args() {
        let program = "/nonexistent/program___axl_test";
        let cmd = Command {
            inner: RefCell::new(process::Command::new(program)),
            process_group: Cell::new(None),
            interactive: Cell::new(false),
            chosen: Cell::new(Chosen::default()),
            added_env: RefCell::new(vec![]),
            no_tty: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            bridge: Cell::new(None),
            bridge_fd: Arc::new(std::sync::atomic::AtomicI32::new(-1)),
            bridge_env: Cell::new(false),
            bridge_dir: RefCell::new(None),
            exec_reset: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            pre_exec_set: Cell::new(false),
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
            interactive: Cell::new(false),
            chosen: Cell::new(Chosen::default()),
            added_env: RefCell::new(vec![]),
            no_tty: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            bridge: Cell::new(None),
            bridge_fd: Arc::new(std::sync::atomic::AtomicI32::new(-1)),
            bridge_env: Cell::new(false),
            bridge_dir: RefCell::new(None),
            exec_reset: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            pre_exec_set: Cell::new(false),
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

    /// A failed `exec()` leaves nothing of itself on the command: its
    /// signal reset is off again for a later spawn, and a second attempt
    /// reuses the one closure rather than stacking another.
    #[cfg(unix)]
    #[test]
    fn a_failed_exec_leaves_the_command_as_it_was() {
        let cmd = Command::from_std(
            process::Command::new("/nonexistent/program___axl_test"),
            false,
        );
        for _ in 0..2 {
            let err = cmd.exec_replacing().to_string();
            assert!(err.contains("failed to exec"), "{err}");
            assert!(!cmd.exec_reset.load(std::sync::atomic::Ordering::SeqCst));
            assert!(cmd.pre_exec_set.get());
        }
        assert!(cmd.try_spawn(&Signals::new(), NoneOr::None).is_err());
    }

    /// A child started ahead waits for its go-ahead: taken, it gets it and
    /// reports on its bridge, its stdout and stderr its own, in a group of
    /// its own; let go instead, it reads the pipe's end, is killed and
    /// reaped, and nothing is left to take. Taken and interrupted at once,
    /// it is stopped and waited for as any child; taken with its token
    /// already cancelled, it is not taken but ended unseen, never told to
    /// go on. One test, as there is one slot.
    #[cfg(unix)]
    #[test]
    fn a_child_started_ahead_waits_to_be_taken() {
        use std::io::Read;
        let sh = std::path::Path::new("/bin/sh");
        let script = |s: &str| vec![std::ffi::OsString::from("-c"), s.into()];
        prespawn_bridged(
            sh,
            &script(
                r#"read go <&4; echo "$go $ASPECT_BRIDGE" >&3; echo out; echo err >&2; [ "$(ps -o pgid= -p $$ | tr -d ' ')" = "$$" ] && echo leads >&3"#,
            ),
            80,
            24,
        )
        .unwrap();
        assert!(
            prespawn_bridged(sh, &script("true"), 80, 24).is_err(),
            "one at a time"
        );
        let signals = Signals::new();
        let child = adopt_prespawned(&signals, None).expect("the child");
        assert!(adopt_prespawned(&signals, None).is_none(), "taken once");
        // Its run folder is the taker's, named in its offer, to remove.
        let run_dir = child.bridge_dir.clone().expect("a run folder");
        assert!(run_dir.is_dir(), "{}", run_dir.display());
        let mut bridge = String::new();
        child
            .bridge
            .borrow_mut()
            .take()
            .unwrap()
            .read_to_string(&mut bridge)
            .unwrap();
        let mut inner = child.inner.borrow_mut().take().unwrap();
        let (mut out, mut err) = (String::new(), String::new());
        inner
            .stdout
            .take()
            .unwrap()
            .read_to_string(&mut out)
            .unwrap();
        inner
            .stderr
            .take()
            .unwrap()
            .read_to_string(&mut err)
            .unwrap();
        assert!(inner.wait().unwrap().success());
        let (go, rest) = bridge.split_once(' ').unwrap();
        assert_eq!(go, "go");
        let offer = bridge::parse(rest.lines().next().unwrap()).unwrap();
        assert_eq!(
            (offer.pid, offer.cols, offer.rows, offer.go),
            (process::id() as i32, 80, 24, Some(bridge::GO_FD))
        );
        assert!(bridge.ends_with("leads\n"), "{bridge}");
        assert_eq!((out.as_str(), err.as_str()), ("out\n", "err\n"));
        assert_eq!(
            bridge::run_dir_of(rest.lines().next().unwrap()).as_deref(),
            Some(run_dir.as_path())
        );
        std::fs::remove_dir_all(&run_dir).unwrap();

        let dir = tempfile::tempdir().unwrap();
        let mark = dir.path().join("ran");
        prespawn_bridged(
            sh,
            &script(&format!(
                "read go <&4 && echo ran > {}; sleep 30",
                mark.display()
            )),
            80,
            24,
        )
        .unwrap();
        let (pid, discarded_dir) = {
            let slot = PRESPAWNED.lock().unwrap();
            let taken = slot.as_ref().unwrap();
            (taken.child.id(), taken.dir.clone().expect("a run folder"))
        };
        assert!(discard_prespawned());
        assert!(!discard_prespawned(), "nothing left");
        assert!(!discarded_dir.exists(), "its run folder removed");
        assert!(!mark.exists(), "it ran");
        // SAFETY: a probe of a pid this test started and reaped.
        assert_ne!(unsafe { libc::kill(pid as i32, 0) }, 0, "reaped");

        crate::test::default_sigint();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let _in_runtime = rt.enter();
        prespawn_bridged(sh, &script("read go <&4 && exec sleep 30"), 80, 24).unwrap();
        let child = adopt_prespawned(&signals, None).expect("the child");
        let target = child.target().unwrap().expect("a child going");
        signal::interrupt(target);
        let status = child
            .wait(Some(Duration::from_secs(20)))
            .unwrap()
            .expect("stopped within 20s");
        use std::os::unix::process::ExitStatusExt;
        assert_eq!(status.signal(), Some(libc::SIGINT), "{status:?}");
        if let Some(dir) = &child.bridge_dir {
            std::fs::remove_dir_all(dir).unwrap();
        }

        prespawn_bridged(
            sh,
            &script(&format!("read go <&4 && echo ran > {}", mark.display())),
            80,
            24,
        )
        .unwrap();
        let pid = PRESPAWNED.lock().unwrap().as_ref().unwrap().child.id();
        let cancelled = tokio_util::sync::CancellationToken::new();
        cancelled.cancel();
        let token = Token::new(cancelled, signals.clone());
        assert!(adopt_prespawned(&signals, Some(&token)).is_none());
        assert!(!discard_prespawned(), "ended, not left to take");
        assert!(!mark.exists(), "it was told to go on");
        // SAFETY: a probe of a pid this test started and reaped.
        assert_ne!(unsafe { libc::kill(pid as i32, 0) }, 0, "reaped");
    }

    #[test]
    fn describe_excludes_args_and_env_vars() {
        let cmd = Command {
            inner: RefCell::new(process::Command::new("program")),
            process_group: Cell::new(None),
            interactive: Cell::new(false),
            chosen: Cell::new(Chosen::default()),
            added_env: RefCell::new(vec![]),
            no_tty: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            bridge: Cell::new(None),
            bridge_fd: Arc::new(std::sync::atomic::AtomicI32::new(-1)),
            bridge_env: Cell::new(false),
            bridge_dir: RefCell::new(None),
            exec_reset: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            pre_exec_set: Cell::new(false),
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
