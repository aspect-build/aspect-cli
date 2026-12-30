//! `ctx.std.process`: the child processes a task spawns.
//!
//! A stream the task does not set is the runtime's. An unmarked child reads
//! `/dev/null` and has its stdout and stderr piped through the CLI, flushed
//! as they come and copied to the task's output a line at a time, and to its
//! `output_log(...)` file, redacted of the run's secrets, if it has one;
//! while a full screen holds the terminal it has no controlling terminal
//! either. One marked `interactive(True)` gets the terminal, when there is
//! one, and a line before and after it in the task's output. A process that should
//! outlive the CLI sets its own stdout and stderr, leads its own group
//! (`process_group(0)`), and is bound to `cancellation =
//! ctx.cancellation.new()`, so neither a stop nor the CLI's exit stops it;
//! one backgrounded by an unmarked child keeps its pipe, and dies when it
//! writes once the CLI, after a bounded wait, has gone. A file the task
//! gives a stream is the next spawned child's alone: the command closes its
//! own handle on it then, and a spawn after that needs a new one.
//!
//! A child aspect-cli spawned with `bridge()` reports to this process on a
//! pipe of its own (see [`crate::engine::std::bridge`]), read through
//! `Child.bridge()`, is told its screen's new size by
//! `Child.set_screen_size()`, and leads a process group of its own.
//! `exec()` replaces this process with the command, the terminal given
//! back to it and the task's record ended first; in a run the TUI shows,
//! the command runs as this process's child instead, its output piped
//! through the CLI as the run's own. `run_with_terminal()` runs the
//! command as a job-control shell runs a foreground job, its own process
//! group the terminal's foreground group until it ends, then takes the
//! terminal back.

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
use bazel::console::log::{Place, RawLog};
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
        Ok(Command::from_std(process::Command::new(program.as_str())))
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

/// The variables that tell a program to colour its output ([`set_colour`]).
const COLOUR_VARS: [&str; 2] = ["FORCE_COLOR", "CLICOLOR_FORCE"];

/// The entry one of [`COLOUR_VARS`] has in a command's environment.
#[derive(Clone, Debug, PartialEq, Eq)]
enum ColourEntry {
    /// None: the child gets the CLI's own.
    Unset,
    /// Taken out (`env_remove`).
    Removed,
    /// Set to this.
    Set(std::ffi::OsString),
}

/// The entry each of [`COLOUR_VARS`] has in `cmd`'s environment.
fn colour_entries(cmd: &process::Command) -> Vec<ColourEntry> {
    COLOUR_VARS
        .iter()
        .map(|var| match cmd.get_envs().find(|(k, _)| k == var) {
            None => ColourEntry::Unset,
            Some((_, None)) => ColourEntry::Removed,
            Some((_, Some(value))) => ColourEntry::Set(value.to_os_string()),
        })
        .collect()
}

/// [`COLOUR_VARS`] in `cmd`'s environment as `before` ([`colour_entries`])
/// had them: an entry back as it was, or, where it was unset, one the
/// runtime added since taken out (the CLI has no value of its own for it,
/// or [`set_colour`] would have left it be, so taken out reads as unset,
/// and the runtime's still).
fn restore_colour(cmd: &mut process::Command, before: &[ColourEntry]) {
    for (var, was) in COLOUR_VARS.iter().zip(before) {
        match was {
            ColourEntry::Set(value) => {
                cmd.env(var, value);
            }
            ColourEntry::Removed => {
                cmd.env_remove(var);
            }
            ColourEntry::Unset if cmd.get_envs().any(|(k, _)| k == *var) => {
                cmd.env_remove(var);
            }
            ColourEntry::Unset => {}
        }
    }
}

/// Force colour on (`FORCE_COLOR`, `CLICOLOR_FORCE`) for one spawn of
/// `cmd`, or take back what an earlier one forced. `added` lists the
/// variables the runtime owns on `cmd`: set or removed by it, never by the
/// task since (the task's `.env()` drops a variable from it), so a removal of
/// the runtime's own is no task's choice and a later spawn forces it again.
/// The task's values, and what the CLI inherited, are kept.
fn set_colour(cmd: &mut process::Command, added: &mut Vec<String>, colour: bool) {
    for var in COLOUR_VARS {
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
    /// The process group the child joins (`process_group(...)`), else the
    /// CLI's. Only [`children::spawn`] applies it, so the group the child is
    /// in and the one its stop sequence signals are always the same.
    #[allocative(skip)]
    process_group: Cell<Option<i32>>,
    /// Marked `interactive(True)`: given the real terminal (see [`Command::try_spawn`]).
    #[allocative(skip)]
    interactive: Cell<bool>,
    /// Which of its streams the task chose itself ([`Command::choose`]).
    #[allocative(skip)]
    chosen: Cell<StreamSet>,
    /// Which of them it set to `"piped"`, which `run_with_terminal()`
    /// refuses.
    #[allocative(skip)]
    piped: Cell<StreamSet>,
    /// Which of them hold a file the task gave, the next spawned child's
    /// alone ([`Command::hand_files_over`]).
    #[allocative(skip)]
    files: Cell<StreamSet>,
    /// Which of them gave their file to a child already: a spawn refuses
    /// them until the task sets them again ([`Command::spent_refusal`]).
    #[allocative(skip)]
    spent: Cell<StreamSet>,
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
    /// For a bridged run's hand-over (`exec()`): no stop was seen before the
    /// spawn, so the closure, once its signals are at their default, raises
    /// the stop's signal ([`bridge::stop_signal`]) where one reached the
    /// forked child before that (the run's stop, which the program must get
    /// once).
    #[allocative(skip)]
    reraise_early_stop: Arc<std::sync::atomic::AtomicBool>,
    /// The controlling terminal's descriptor for a `run_with_terminal()`
    /// spawn, -1 for none: the closure puts the child in a process group of
    /// its own and makes it the terminal's foreground group.
    #[allocative(skip)]
    foreground_tty: Arc<std::sync::atomic::AtomicI32>,
    /// Whether the command has its `pre_exec` closure
    /// ([`Command::install_pre_exec`]).
    #[allocative(skip)]
    pre_exec_set: Cell<bool>,
    /// The file `output_log(path)` names, created at each spawn, that the
    /// output the CLI passes on is also written to ([`forward`]).
    #[allocative(skip)]
    output_log: RefCell<Option<std::path::PathBuf>>,
}

/// The signals `exec()` and `run_with_terminal()` put back in the command
/// they run as this process got them ([`note_inherited_dispositions`]): at
/// their default, or ignored where they came ignored (SIGHUP under
/// `nohup`). This process handles SIGINT, SIGTERM and SIGHUP itself, and
/// ignores SIGTTOU while it lends the terminal ([`IgnoreTtou`]).
#[cfg(unix)]
const EXEC_RESET: [libc::c_int; 8] = [
    libc::SIGINT,
    libc::SIGTERM,
    libc::SIGHUP,
    libc::SIGTSTP,
    libc::SIGQUIT,
    libc::SIGPIPE,
    libc::SIGTTOU,
    libc::SIGTTIN,
];

/// The signals of [`EXEC_RESET`] this process was started with ignored, as
/// a bit per signal number ([`note_inherited_dispositions`]).
#[cfg(unix)]
static INHERITED_IGNORED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Note which of [`EXEC_RESET`]'s signals this process was started with
/// ignored (`nohup`'s SIGHUP), for the commands `exec()` and
/// `run_with_terminal()` run to get them so: to be called first thing,
/// before any handler of the CLI's own is set. SIGPIPE never counts: the
/// Rust runtime ignores it before `main`, so how it came cannot be told,
/// and a program gets it at its default.
#[cfg(unix)]
pub fn note_inherited_dispositions() {
    let mut ignored = 0u64;
    // SIGPIPE always at its default, as `Command::spawn` gives it: Rust
    // ignores it before `main`, so it looks inherited ignored whatever was.
    for signo in EXEC_RESET.into_iter().filter(|&s| s != libc::SIGPIPE) {
        // SAFETY: reading a disposition into a zeroed sigaction.
        let mut old: libc::sigaction = unsafe { std::mem::zeroed() };
        if unsafe { libc::sigaction(signo, std::ptr::null(), &mut old) } == 0
            && old.sa_sigaction == libc::SIG_IGN
        {
            ignored |= 1 << signo;
        }
    }
    INHERITED_IGNORED.store(ignored, std::sync::atomic::Ordering::SeqCst);
}

/// A command's `output_log(...)`, shared by the forwarders of its two
/// streams.
type SharedLog = Arc<std::sync::Mutex<RawLog>>;

/// How an unmarked child's output, or the program a bridged run hands
/// itself over to, reaches the CLI ([`pipe_output`], [`Forward::start`]).
enum Forward {
    /// Its stdout and stderr in one pipe, the CLI's two being one file.
    Merged(std::io::PipeReader),
    /// Whether its stdout, and its stderr, are piped apart.
    Each(bool, bool),
}

/// Where a child's output piped through the CLI goes ([`Forward::start`]).
#[derive(Clone, Copy)]
enum Sink {
    /// The CLI's stdout and stderr, as its own output goes ([`forward`]).
    CliStreams,
    /// The bridge's feed and the task's output files, never the CLI's
    /// streams ([`forward_to_bridge`]): the program a bridged run handed
    /// itself over to.
    Bridge,
}

impl Forward {
    /// Once the child is spawned (or failed to be): with [`Forward::Merged`],
    /// `cmd`'s own copies of the pipe's write end closed, its stdout and
    /// stderr `/dev/null` instead, so the pipe's reader ends with the
    /// child's.
    fn drop_write_ends_from(&self, cmd: &mut process::Command) {
        if let Forward::Merged(_) = self {
            cmd.stdout(Stdio::null());
            cmd.stderr(Stdio::null());
        }
    }

    /// The forwarders that pass on what `child` writes to where `to` says,
    /// each also writing what it reads to `log` (one log for both streams),
    /// the pipes they read taken from it, started with SIGINT blocked, as
    /// threads that start no program
    /// ([`crate::engine::cancellation::with_sigint_blocked_for_new_threads`]).
    fn start(self, child: &mut process::Child, to: Sink, log: Option<SharedLog>) -> Vec<Forwarder> {
        fn one(
            pipe: impl std::io::Read
            + std::os::fd::AsRawFd
            + Into<std::os::fd::OwnedFd>
            + Send
            + 'static,
            stderr: bool,
            to: Sink,
            log: Option<SharedLog>,
        ) -> Forwarder {
            crate::engine::cancellation::with_sigint_blocked_for_new_threads(|| match to {
                Sink::CliStreams => forward(pipe, stderr, log),
                Sink::Bridge => forward_to_bridge(pipe, stderr),
            })
        }
        match self {
            Forward::Merged(read) => vec![one(read, true, to, log)],
            Forward::Each(out, err) => {
                let mut forwarders = vec![];
                if out && let Some(pipe) = child.stdout.take() {
                    forwarders.push(one(pipe, false, to, log.clone()));
                }
                if err && let Some(pipe) = child.stderr.take() {
                    forwarders.push(one(pipe, true, to, log));
                }
                forwarders
            }
        }
    }
}

/// `cmd`'s stdout (with `out`) and stderr (with `err`) piped, for the CLI
/// to pass on ([`Forward::start`]): both into one pipe where it pipes both
/// and the CLI's two are one file, so their order is kept.
fn pipe_output(cmd: &mut process::Command, out: bool, err: bool) -> std::io::Result<Forward> {
    if out && err && bazel::console::capture::stdout_is_stderrs_file() {
        let (read, write) = std::io::pipe()?;
        cmd.stdout(write.try_clone()?);
        cmd.stderr(write);
        return Ok(Forward::Merged(read));
    }
    if out {
        cmd.stdout(Stdio::piped());
    }
    if err {
        cmd.stderr(Stdio::piped());
    }
    Ok(Forward::Each(out, err))
}

/// A set of a command's standard streams.
#[derive(Debug, Clone, Copy, Default)]
struct StreamSet {
    stdin: bool,
    stdout: bool,
    stderr: bool,
}

/// One of a command's standard streams.
#[derive(Debug, Clone, Copy)]
enum Stream {
    Stdin,
    Stdout,
    Stderr,
}

/// What the task set a stream to, as far as the command keeps track
/// ([`Command::choose`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Given {
    /// `"piped"`.
    Piped,
    /// A file from `fs.create(...)`.
    File,
    /// `"null"` or `"inherit"`.
    Other,
}

impl StreamSet {
    /// This set with `stream` in it, or out of it.
    fn with(self, stream: Stream, on: bool) -> Self {
        match stream {
            Stream::Stdin => Self { stdin: on, ..self },
            Stream::Stdout => Self { stdout: on, ..self },
            Stream::Stderr => Self { stderr: on, ..self },
        }
    }

    /// The names of the streams in this set, in order.
    fn names(self) -> Vec<&'static str> {
        [
            (self.stdin, "stdin"),
            (self.stdout, "stdout"),
            (self.stderr, "stderr"),
        ]
        .into_iter()
        .filter_map(|(on, name)| on.then_some(name))
        .collect()
    }
}

impl Command {
    /// Wrap `inner`, a program to run or a command the runtime assembled (a
    /// runnable's), spawned by the same rules as any other: in the CLI's
    /// process group unless the task calls `process_group(...)`.
    pub(crate) fn from_std(inner: process::Command) -> Self {
        Self {
            inner: RefCell::new(inner),
            process_group: Cell::new(None),
            interactive: Cell::new(false),
            chosen: Cell::new(StreamSet::default()),
            piped: Cell::new(StreamSet::default()),
            files: Cell::new(StreamSet::default()),
            spent: Cell::new(StreamSet::default()),
            added_env: RefCell::new(vec![]),
            no_tty: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            bridge: Cell::new(None),
            bridge_fd: Arc::new(std::sync::atomic::AtomicI32::new(-1)),
            bridge_env: Cell::new(false),
            bridge_dir: RefCell::new(None),
            exec_reset: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            reraise_early_stop: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            foreground_tty: Arc::new(std::sync::atomic::AtomicI32::new(-1)),
            pre_exec_set: Cell::new(false),
            output_log: RefCell::new(None),
        }
    }

    /// Set `stream` to `stdio`, the task's choice, replacing whatever it
    /// held; `given` says what `stdio` is.
    fn choose(&self, stream: Stream, stdio: Stdio, given: Given) {
        self.chosen.set(self.chosen.get().with(stream, true));
        self.piped
            .set(self.piped.get().with(stream, given == Given::Piped));
        self.files
            .set(self.files.get().with(stream, given == Given::File));
        self.spent.set(self.spent.get().with(stream, false));
        let mut cmd = self.inner.borrow_mut();
        match stream {
            Stream::Stdin => cmd.stdin(stdio),
            Stream::Stdout => cmd.stdout(stdio),
            Stream::Stderr => cmd.stderr(stdio),
        };
    }

    /// Why a spawn refuses this command, before anything: a stream whose
    /// file went to a child it spawned before ([`Command::hand_files_over`]),
    /// until the task sets that stream again.
    fn spent_refusal(&self) -> Option<anyhow::Error> {
        let spent = self.spent.get().names();
        let (what, give) = match spent.as_slice() {
            [] => return None,
            [one] => (format!("its {one} file"), format!("give {one} a new file")),
            many => (
                format!("its {} files", many.join(" and ")),
                "give each a new file".to_string(),
            ),
        };
        Some(anyhow!(
            "command {}: {what} went to the child it spawned before; {give} from fs.create(...), or another value, to spawn it again",
            self.describe()
        ))
    }

    /// Once a child has started: the command's own handles on the files the
    /// task gave its streams closed, `/dev/null` in their place, so a task
    /// spawning many children keeps no descriptor open per child. A spawn
    /// returns once the child holds its own copies, so closing these cannot
    /// race it. Those streams are spent ([`Command::spent_refusal`]). A
    /// spawn that fails skips this, keeping the files for the next.
    fn hand_files_over(&self) {
        let files = self.files.take();
        self.spent.set(files);
        let mut cmd = self.inner.borrow_mut();
        if files.stdin {
            cmd.stdin(Stdio::null());
        }
        if files.stdout {
            cmd.stdout(Stdio::null());
        }
        if files.stderr {
            cmd.stderr(Stdio::null());
        }
    }

    /// Set, for this spawn, what the task left to the runtime: every stream
    /// it did not choose, the colour variables and whether the child drops
    /// the controlling terminal, so a reused command keeps nothing of the
    /// last spawn. An interactive child inherits the CLI's stdin, stdout and
    /// stderr. An unmarked one reads `/dev/null`, has its stdout and stderr
    /// piped (one pipe for both when the CLI's are one file, their order
    /// kept), colour forced on (`FORCE_COLOR`, `CLICOLOR_FORCE`) when its
    /// stdout reaches a colour terminal through the CLI (or, in the TUI's
    /// bridged child, the TUI's screen) unless the task set them or the CLI
    /// inherited them, and while a full screen holds the terminal, no
    /// controlling terminal.
    fn streams(&self, interactive: bool) -> anyhow::Result<Forward> {
        let chosen = self.chosen.get();
        let mut cmd = self.inner.borrow_mut();
        let forward = if interactive {
            for (set, which) in [(chosen.stdin, 0), (chosen.stdout, 1), (chosen.stderr, 2)] {
                if !set {
                    match which {
                        0 => cmd.stdin(Stdio::inherit()),
                        1 => {
                            axl_types::terminal::note_untracked_writer(1);
                            cmd.stdout(Stdio::inherit())
                        }
                        _ => {
                            axl_types::terminal::note_untracked_writer(2);
                            cmd.stderr(Stdio::inherit())
                        }
                    };
                }
            }
            Forward::Each(false, false)
        } else {
            if !chosen.stdin {
                cmd.stdin(Stdio::null());
            }
            pipe_output(&mut cmd, !chosen.stdout, !chosen.stderr)?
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
    /// write end to put on [`bridge::FD`] ([`Command::bridge_fd`]), with
    /// SIGINT blocked in a bridged child, which unblocks it once it can take
    /// a stop (`main`'s `read_bridge`), so a Ctrl+C in its first moments is
    /// held for it rather than killing it; for `run_with_terminal()`, a
    /// process group of its own made the terminal's foreground group
    /// ([`Command::foreground_tty`]); and, for `exec()` and
    /// `run_with_terminal()`, the signal mask emptied and [`EXEC_RESET`]'s
    /// signals at their default ([`Command::exec_reset`]).
    #[cfg(unix)]
    fn install_pre_exec(&self, cmd: &mut process::Command) {
        if self.pre_exec_set.replace(true) {
            return;
        }
        let no_tty = self.no_tty.clone();
        let bridge_fd = self.bridge_fd.clone();
        let exec_reset = self.exec_reset.clone();
        let reraise_early_stop = self.reraise_early_stop.clone();
        let foreground_tty = self.foreground_tty.clone();
        // SAFETY: only async-signal-safe calls between fork (or the exec's
        // last moment) and exec. Dropping the controlling terminal leaves the
        // process groups as they are, so cancellation reaches the child as
        // before.
        unsafe {
            cmd.pre_exec(move || {
                // The child's group the foreground group before the exec,
                // SIGTTOU blocked: from a background group `tcsetpgrp`
                // would stop it. Only here: `spawn` returns once the exec
                // happened, and the CLI, in the background by then, would
                // be stopped by a `tcsetpgrp` of its own.
                let tty = foreground_tty.load(std::sync::atomic::Ordering::SeqCst);
                if tty >= 0 {
                    if libc::setpgid(0, 0) < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    let mut ttou: libc::sigset_t = std::mem::zeroed();
                    let mut old: libc::sigset_t = std::mem::zeroed();
                    libc::sigemptyset(&mut ttou);
                    libc::sigaddset(&mut ttou, libc::SIGTTOU);
                    libc::pthread_sigmask(libc::SIG_BLOCK, &ttou, &mut old);
                    let foreground = libc::tcsetpgrp(tty, libc::getpid()) == 0;
                    // Its interrupts on, now that they reach its group
                    // alone (they may have been left off, `interrupts_left_off`).
                    let mut modes: libc::termios = std::mem::zeroed();
                    if foreground
                        && libc::tcgetattr(tty, &mut modes) == 0
                        && modes.c_lflag & libc::ISIG == 0
                    {
                        modes.c_lflag |= libc::ISIG;
                        libc::tcsetattr(tty, libc::TCSANOW, &modes);
                    }
                    libc::pthread_sigmask(libc::SIG_SETMASK, &old, std::ptr::null_mut());
                }
                if exec_reset.load(std::sync::atomic::Ordering::SeqCst) {
                    let mut empty: libc::sigset_t = std::mem::zeroed();
                    libc::sigemptyset(&mut empty);
                    libc::pthread_sigmask(libc::SIG_SETMASK, &empty, std::ptr::null_mut());
                    let ignored = INHERITED_IGNORED.load(std::sync::atomic::Ordering::SeqCst);
                    for signo in EXEC_RESET {
                        let keep = if ignored & (1 << signo) != 0 {
                            libc::SIG_IGN
                        } else {
                            libc::SIG_DFL
                        };
                        libc::signal(signo, keep);
                    }
                    // A stop that reached the fork before the resets ran
                    // its handler here, not the program's: raised again.
                    if reraise_early_stop.load(std::sync::atomic::Ordering::SeqCst)
                        && crate::engine::cancellation::stop_noted()
                    {
                        libc::raise(bridge::stop_signal());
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
                    let mut int: libc::sigset_t = std::mem::zeroed();
                    libc::sigemptyset(&mut int);
                    libc::sigaddset(&mut int, libc::SIGINT);
                    libc::pthread_sigmask(libc::SIG_BLOCK, &int, std::ptr::null_mut());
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

    /// The values the variables of a run the TUI typed give it
    /// (`ASPECT_TUI_TYPED` in its environment), the secrets of the child
    /// this command spawns: its output, polled with `redact = True`, is
    /// redacted of them ([`Child::redactor`]). Those too short to scrub
    /// are left out.
    fn typed_secrets(&self) -> Vec<String> {
        use crate::engine::task_record::{TYPED_VAR, TypedLine, scrubs};
        self.inner
            .borrow()
            .get_envs()
            .find(|(k, _)| *k == TYPED_VAR)
            .and_then(|(_, v)| v.and_then(|v| v.to_str()).and_then(TypedLine::parse))
            .map(|typed| typed.values.into_iter().filter(|v| scrubs(v)).collect())
            .unwrap_or_default()
    }

    /// The raw log `output_log(path)` asks for, created for this spawn
    /// (`0600`, refusing a file that exists), or None without one. Refused
    /// where none of the child's output would pass through the CLI: a child
    /// marked `interactive(True)`, which gets the terminal where there is
    /// one, or both of stdout and stderr set by the task.
    fn open_output_log(&self) -> anyhow::Result<Option<SharedLog>> {
        let Some(path) = self.output_log.borrow().clone() else {
            return Ok(None);
        };
        if self.interactive.get() {
            return Err(anyhow!(
                "command {}: `interactive(True)` gives the child the terminal, so its output does not pass through the CLI for `output_log(...)` to write",
                self.describe()
            ));
        }
        let chosen = self.chosen.get();
        if chosen.stdout && chosen.stderr {
            return Err(anyhow!(
                "command {}: `output_log(...)` writes the stdout and stderr the CLI passes on, and this command sets both itself",
                self.describe()
            ));
        }
        let log = RawLog::create(&Place::At(path.clone())).map_err(|e| {
            anyhow!(
                "command {}: cannot create the `output_log(...)` file {}: {e}",
                self.describe(),
                path.display()
            )
        })?;
        Ok(Some(Arc::new(std::sync::Mutex::new(log))))
    }

    /// Spawn, bound to `cancellation` (the root unless given): cancelling
    /// that token interrupts, terminates and then kills the child.
    ///
    /// The command then closes its own handles on what the child holds: the
    /// merged pipe's write end, whether or not the child started
    /// ([`Forward::drop_write_ends_from`]), and the files the task gave its
    /// streams, once the child has them ([`Command::hand_files_over`]). A
    /// stream whose file went to a child is spent: a later spawn fails,
    /// naming it, until the task sets it again.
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
                "command {}: `interactive(True)` runs the child in the CLI's own process group, so it cannot take `process_group(...)`; a process meant to outlive the CLI sets its own stdout and stderr instead and binds to `ctx.cancellation.new()`",
                self.describe()
            ));
        }
        if let Some(refused) = self.spent_refusal() {
            return Err(refused);
        }
        let output_log = self.open_output_log()?;
        let remove_log = || {
            if let Some(log) = &output_log {
                let path = log
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .path()
                    .to_path_buf();
                let _ = std::fs::remove_file(path);
            }
        };
        // Interactive only where there is a terminal to give it: without one
        // (CI) it runs as any other child, piped and copied.
        let interactive = self.interactive.get() && has_terminal();
        let plan = self.streams(interactive).inspect_err(|_| remove_log())?;
        let bridge_pipe = self.bridge_pipe().inspect_err(|_| remove_log())?;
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
        plan.drop_write_ends_from(&mut self.inner.borrow_mut());
        if spawned.is_ok() {
            self.hand_files_over();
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
                remove_log();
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
        let forwarders = plan.start(&mut child, Sink::CliStreams, output_log);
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
            secrets: self.typed_secrets(),
        })
    }

    /// For a spawn with `bridge()`: a pipe whose write end the child gets on
    /// [`bridge::FD`] ([`Command::streams`]' closure), both ends closed on
    /// exec here, and [`bridge::VAR`] naming this process, the descriptor,
    /// the screen size and its background. Without, the variable a spawn of
    /// this command set taken back, and no descriptor passed.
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
                bridge::offer_value(
                    process::id(),
                    cols,
                    rows,
                    dir.as_deref(),
                    crate::theme::learnt_background(),
                ),
            );
            *self.bridge_dir.borrow_mut() = dir;
            self.bridge_env.set(true);
            self.bridge_fd
                .store(write.as_raw_fd(), std::sync::atomic::Ordering::SeqCst);
            Ok(Some((read, write)))
        }
    }

    /// Why `exec()` refuses this command, before anything: one with
    /// `bridge()`, or with a process group (`process_group(...)`), which the
    /// exec would move this process into (it runs in this process's place,
    /// in its group), or with `output_log(...)`, since nothing passes its
    /// output on.
    fn exec_refusal(&self) -> Option<anyhow::Error> {
        if self.bridge.get().is_some() {
            return Some(anyhow!(
                "command {}: `exec()` replaces this process, so it takes no `bridge()`",
                self.describe()
            ));
        }
        if self.process_group.get().is_some() {
            return Some(anyhow!(
                "command {}: `exec()` runs the command in this process's place and process group, so it cannot take `process_group(...)`",
                self.describe()
            ));
        }
        if self.output_log.borrow().is_some() {
            return Some(anyhow!(
                "command {}: `exec()` gives the command the CLI's own streams, so nothing passes its output on for `output_log(...)` to write",
                self.describe()
            ));
        }
        None
    }

    /// `exec()`: the terminal given back (a held screen released), what
    /// stdout and stderr buffer written, and this process replaced by the
    /// command with the CLI's own stdin, stdout and stderr, an empty signal
    /// mask, and [`EXEC_RESET`]'s signals (SIGINT, SIGTERM, SIGHUP, SIGTSTP,
    /// SIGQUIT, SIGPIPE, SIGTTOU and SIGTTIN) as this process got them: at
    /// their default, or ignored where they came ignored. Returns only when the exec fails (or it is refused,
    /// [`Command::exec_refusal`]), with this process's working directory,
    /// signal dispositions and mask as they were: the exec changes to the
    /// command's directory in this process before it runs the program. A
    /// failed exec leaves the screen it released released: a full screen
    /// the task held is not drawn again.
    #[cfg(unix)]
    fn exec_replacing(&self) -> anyhow::Error {
        use std::io::Write;
        if let Some(refused) = self.exec_refusal() {
            return refused;
        }
        #[cfg(test)]
        crate::test::assert_in_own_process();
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
        // SAFETY: opening this process's working directory, closed on exec.
        let cwd = unsafe {
            libc::open(
                c".".as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
            )
        };
        let cwd_path = if cwd < 0 {
            std::env::current_dir().ok()
        } else {
            None
        };
        self.install_pre_exec(&mut cmd);
        self.exec_reset
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let err = cmd.exec();
        self.exec_reset
            .store(false, std::sync::atomic::Ordering::SeqCst);
        drop(cmd);
        if cwd >= 0 {
            // SAFETY: back to the directory opened above, then closed.
            unsafe {
                libc::fchdir(cwd);
                libc::close(cwd);
            }
        } else if let Some(path) = cwd_path {
            let _ = std::env::set_current_dir(path);
        }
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
    /// child in its process group, with this process's stdin and signal
    /// dispositions as an exec would leave them, `started` once it runs
    /// (the record ended, the TUI told), then waited for, its end written to
    /// the record (its code, 128 + the signal that killed it, and whether
    /// the run was stopped: [`crate::engine::history::hand_over_ended`]),
    /// and this process ended as it ended: its exit code, or the signal that
    /// killed it raised again, the TUI told first (`{"t": "exit"}` with that
    /// code and whether the run was stopped, [`bridge::finish_by`]).
    ///
    /// Its stdout and stderr are piped ([`pipe_output`]) and passed on into
    /// the bridge's feed as the CLI's own lines, each timed by when it
    /// ended and sent as it comes, and copied to the run's output files,
    /// both redacted of the run's secrets ([`forward_to_bridge`]); never to
    /// the CLI's stdout and stderr. The forwarders start once `started` has
    /// sent the CLI's last lines and `replaced`, so the program's lines
    /// follow them; a thread sends any other line of the CLI's every
    /// [`IDLE_EVERY`], as the task's idle hook would. Once the program has
    /// been reaped, its record ends with when it did, and only then is
    /// what it left passed on ([`settle_forwarders`]), sent as it comes,
    /// sends to the bridge giving up [`FORWARD_BOUND`] after the reap
    /// ([`bridge::bound_sends`]). What it left in its pipes is passed on
    /// whole, with no time bound; a grandchild holding a pipe open is
    /// waited for until [`FORWARD_GRACE`] after that bound at most. Any
    /// stop that reaches [`bridge::end_handed_over`] cuts both short
    /// ([`bridge::handed_over_end_asked`]), a first one too once its grace
    /// runs out. The end
    /// ([`bridge::finish_by`], [`bridge::END_BOUND`] at most) sends the
    /// rest, its `exit` timed at the reap, then an unended line the program
    /// left is copied ended ([`copy_held_lines`]). A TUI that
    /// stopped reading holds up none of this past those bounds, and
    /// `ui.jsonl` and the output files get every line. The program is told to colour its
    /// output as a spawned child whose stdout reaches the TUI's screen is
    /// (`colour`, [`set_colour`]). One that fails to start leaves the
    /// command inheriting the CLI's stdout and stderr, its colour
    /// variables as they were.
    ///
    /// [`IDLE_EVERY`]: crate::engine::task_hooks::IDLE_EVERY
    ///
    /// A stop that reached this process before the program was started,
    /// which the signal watch read as one for a run that handed nothing
    /// over, is passed on to it once it runs, as the signal it came as (a
    /// SIGTERM or hangup as SIGTERM, else SIGINT, [`bridge::stop_signal`]),
    /// once whoever else would pass it ([`bridge::pass_stop_once`]), so it
    /// ends as stopped rather than being killed once the stop's grace runs
    /// out. One after, the program had as the run's group's, and gets once;
    /// one landing in the forked child before its signals are reset is
    /// raised again there, ending the child before the program runs. The
    /// signal watch waits out the moments around the spawn
    /// ([`bridge::begin_hand_over`]). Once a stop's backstop closed the
    /// hand-over ([`bridge::close_hand_over`]), which ends the run and its
    /// record, an exec starts nothing, and a program that started as it
    /// closed is killed, never the run's: either way this waits for that
    /// end ([`bridge::park_until_exit`]), the task going no further, as
    /// after an exec, so its own end cannot race the backstop's to the
    /// run's record. Returns only when the program cannot
    /// start (or is refused, [`Command::exec_refusal`]), having called
    /// nothing.
    #[cfg(unix)]
    fn hand_over_bridged(&self, colour: bool, started: impl FnOnce()) -> anyhow::Error {
        use std::io::Write;
        use std::os::unix::process::ExitStatusExt;
        if let Some(refused) = self.exec_refusal() {
            return refused;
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
        // An exec that fails leaves the command inheriting the CLI's
        // streams, as an exec does, and its colour variables as they were.
        let colour_before = colour_entries(&cmd);
        let undo = |cmd: &mut process::Command| {
            cmd.stdout(Stdio::inherit());
            cmd.stderr(Stdio::inherit());
            restore_colour(cmd, &colour_before);
        };
        let plan = match pipe_output(&mut cmd, true, true) {
            Ok(plan) => plan,
            Err(err) => {
                undo(&mut cmd);
                return anyhow!("failed to exec command {}: {err}", self.describe());
            }
        };
        set_colour(&mut cmd, &mut self.added_env.borrow_mut(), colour);
        self.install_pre_exec(&mut cmd);
        if !bridge::begin_hand_over() {
            // A stop's backstop is ending the run, its record with it: the
            // task goes no further, as after an exec.
            drop(cmd);
            bridge::park_until_exit();
        }
        if let Some(delay) = test_hand_over_delay() {
            std::thread::sleep(delay);
        }
        // Read before the spawn: a stop after it reaches the program as
        // the run's group's, and must not be passed on a second time.
        let stopped_before = crate::engine::cancellation::stop_noted()
            || crate::engine::cancellation::Signals::global()
                .root()
                .is_cancelled();
        self.reraise_early_stop
            .store(!stopped_before, std::sync::atomic::Ordering::SeqCst);
        self.exec_reset
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let spawn = cmd.spawn();
        self.exec_reset
            .store(false, std::sync::atomic::Ordering::SeqCst);
        self.reraise_early_stop
            .store(false, std::sync::atomic::Ordering::SeqCst);
        plan.drop_write_ends_from(&mut cmd);
        if spawn.is_err() {
            undo(&mut cmd);
        }
        drop(cmd);
        let mut child = match spawn {
            Ok(child) => child,
            Err(err) => {
                bridge::hand_over_failed();
                return anyhow!("failed to exec command {}: {err}", self.describe());
            }
        };
        if !bridge::handed_over_to(child.id() as i32) {
            // The run is ending while it started: it never runs as the
            // run's, and the task goes no further.
            let _ = child.kill();
            let _ = child.wait();
            bridge::park_until_exit();
        }
        started();
        if stopped_before {
            bridge::pass_stop_once(bridge::stop_signal());
        }
        let forwarders = plan.start(&mut child, Sink::Bridge, None);
        let _ = crate::engine::cancellation::with_sigint_blocked_for_new_threads(|| {
            std::thread::Builder::new()
                .name("cli-lines".into())
                .spawn(|| {
                    while bridge::send_cli_lines_now() {
                        std::thread::sleep(crate::engine::task_hooks::IDLE_EVERY);
                    }
                })
        });

        // Its end seen but not reaped, so its pid stays its own while the
        // run decides who ends it: the program, or a stop that is ending it
        // (and the process) already.
        signal::wait_exited(child.id());
        if !bridge::claim_program_exit() {
            bridge::park_until_exit();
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
        bridge::note_program_reaped();
        let reaped_at = std::time::Instant::now();
        // What it left is sent on as it was, but sends to the bridge give
        // up at `sends_until`.
        let sends_until = reaped_at + FORWARD_BOUND;
        bridge::bound_sends(sends_until);
        for f in forwarders.iter().filter(|f| !f.handle.is_finished()) {
            f.activity.note_leftovers();
        }
        let code = status
            .signal()
            .map_or_else(|| status.code().unwrap_or(1), |signal| 128 + signal);
        // A stop that reached the program as its group's may not have been
        // handled here yet. One the main thread took, which Linux and macOS
        // give it first, has been once that thread runs again, however long
        // a loaded machine keeps it waiting. An end a stop explains (killed
        // by one, or a shell's code for one; a program handed over to has
        // no terminal of its own to be sent a SIGINT by) waits a moment
        // more for a stop that reached this process after the program it
        // ended, as one sent to a group can on macOS, or one another thread
        // took.
        if !crate::engine::cancellation::stop_noted() {
            crate::engine::cancellation::wait_for_main_thread_signal_handlers();
        }
        if !stopped_before && handed_over_ended_by_a_stop(&status) {
            crate::engine::cancellation::wait_for_stop_note(
                crate::engine::cancellation::HANDED_OVER_STOP_NOTE_WAIT,
            );
        }
        let stopped = crate::engine::cancellation::stop_noted()
            || crate::engine::cancellation::blocked_stop_pending()
            || crate::engine::cancellation::Signals::global()
                .root()
                .is_cancelled();
        let code = u8::try_from(code).unwrap_or(u8::MAX);
        crate::engine::history::hand_over_ended(code, stopped);
        // Its record ended as it ended; what it left still goes to the
        // TUI and the output files, a grandchild holding its pipes waited
        // for a while at most, or until a stop asks for the end.
        settle_forwarders(
            forwarders,
            sends_until + FORWARD_GRACE,
            bridge::handed_over_end_asked,
        );
        // The run ends here: what was left of its temp console folders for
        // its end (builds still running at the hand-over) goes as it would.
        crate::engine::temp_console::end();
        bridge::finish_by(
            Some(std::time::Instant::now() + bridge::END_BOUND),
            code,
            stopped,
            Some(reaped_at),
        );
        // After the bridge's end, which ends the feed's unended line, the
        // output files' too; nothing the feed missed goes uncopied.
        copy_held_lines();
        if let Some(signal) = status.signal() {
            // SAFETY: this process ends here by the program's own signal,
            // unblocked on this thread first, so the raise ends it whatever
            // this thread's mask.
            unsafe {
                libc::signal(signal, libc::SIG_DFL);
                let mut only: libc::sigset_t = std::mem::zeroed();
                libc::sigemptyset(&mut only);
                libc::sigaddset(&mut only, signal);
                libc::pthread_sigmask(libc::SIG_UNBLOCK, &only, std::ptr::null_mut());
                libc::raise(signal);
            }
            std::process::exit(128 + signal);
        }
        std::process::exit(status.code().unwrap_or(1));
    }

    /// Why `run_with_terminal()` refuses this command, before anything: one
    /// with `bridge()` or `process_group(...)`, since it runs the command
    /// in a process group of its own made the terminal's foreground group;
    /// one with `output_log(...)`, whose output nothing passes on;
    /// one with a `"piped"` stream, which nothing reads or writes while
    /// this process waits; one with a stream whose file went to a child
    /// before ([`Command::spent_refusal`]); or while a screen holds the
    /// terminal (`ctx.std.term.take()`), which must be released first.
    #[cfg(unix)]
    fn foreground_refusal(&self) -> Option<anyhow::Error> {
        if let Some(stream) = self.piped.get().names().first() {
            return Some(anyhow!(
                "command {}: `run_with_terminal()` cannot take a piped {stream}: nothing reads or writes the pipe while the command runs; use \"inherit\", \"null\" or a file",
                self.describe()
            ));
        }
        if self.bridge.get().is_some() {
            return Some(anyhow!(
                "command {}: `run_with_terminal()` gives the command the terminal, so it takes no `bridge()`",
                self.describe()
            ));
        }
        if self.process_group.get().is_some() {
            return Some(anyhow!(
                "command {}: `run_with_terminal()` runs the command in a process group of its own, so it cannot take `process_group(...)`",
                self.describe()
            ));
        }
        if self.output_log.borrow().is_some() {
            return Some(anyhow!(
                "command {}: `run_with_terminal()` gives the command the terminal, so nothing passes its output on for `output_log(...)` to write",
                self.describe()
            ));
        }
        if let Some(refused) = self.spent_refusal() {
            return Some(refused);
        }
        if crate::engine::std::term::screen_taken() {
            return Some(anyhow!(
                "command {}: `run_with_terminal()` needs the terminal, which a screen holds: release it first",
                self.describe()
            ));
        }
        None
    }

    /// `run_with_terminal()`: the command run with the terminal, as a
    /// job-control shell runs a foreground job, then the terminal taken
    /// back; how it ended. See the AXL method's docs.
    ///
    /// The terminal goes back to this process's group however this returns
    /// ([`RestoreForeground`], set up before the spawn: a child whose exec
    /// failed made its group the foreground group first). While the command
    /// runs, this process writes nothing to the terminal
    /// ([`crate::engine::std::term::quiet_while_lent`], its writes held from
    /// before the spawn until then), what it wrote meanwhile written there
    /// once it has the terminal back, or at a forced exit; and from before
    /// the spawn until then it ignores SIGTTOU, as a job-control shell does
    /// ([`IgnoreTtou`]), so a terminal set to stop background writers (`stty
    /// tostop`) never stops it, whatever thread writes. The three are let
    /// go in that order ([`TerminalLend`]). Its binding is let go once the
    /// command is reaped and its group is empty: what it left running in
    /// its group stays bound to `cancellation` until then.
    #[cfg(unix)]
    fn run_with_terminal(
        &self,
        signals: &Arc<Signals>,
        cancellation: NoneOr<&Token>,
    ) -> anyhow::Result<process::ExitStatus> {
        use std::io::Write;
        use std::os::fd::AsRawFd;
        use std::os::unix::process::ExitStatusExt;
        if let Some(refused) = self.foreground_refusal() {
            return Err(refused);
        }
        let tty = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/tty")
            .map_err(|e| {
                anyhow!(
                    "command {}: `run_with_terminal()` needs a controlling terminal: {e}",
                    self.describe()
                )
            })?;
        let fd = tty.as_raw_fd();
        // SAFETY: tcgetpgrp and getpgrp take no pointers.
        if unsafe { libc::tcgetpgrp(fd) != libc::getpgrp() } {
            return Err(anyhow!(
                "command {}: `run_with_terminal()` needs the terminal, which another job has: this one runs in the background",
                self.describe()
            ));
        }
        // A stop from before the spawn is not the program's: a program run
        // after the stop (from a `ctx.defer`, say) is cleanup, which ends
        // with its own status and, given no token, gets one of its own. A
        // stop the handler noted counts, however late the watcher is.
        crate::engine::cancellation::settle_noted_stop(signals);
        let stopped_before = signals.kind().is_some() || crate::engine::cancellation::stop_noted();
        // Interrupts left off (a screen that read Ctrl+C as a key released,
        // or a command lent the terminal before ended) stay off until the
        // command is the foreground group: it turns them on itself
        // (`install_pre_exec`), so a Ctrl+C typed before is never a signal
        // to this process.
        let parent = match cancellation.into_option() {
            Some(token) => token.inner().clone(),
            None if stopped_before => tokio_util::sync::CancellationToken::new(),
            None => signals.default_binding(),
        };
        let _ = std::io::stdout().flush();
        let _ = std::io::stderr().flush();
        let mut lent = TerminalLend {
            _back: RestoreForeground {
                modes: termios_of(fd),
                tty,
            },
            quiet: None,
            _ttou: IgnoreTtou::new(),
        };
        let chosen = self.chosen.get();
        let held;
        let spawned = {
            let mut cmd = self.inner.borrow_mut();
            if !chosen.stdin {
                cmd.stdin(Stdio::inherit());
            }
            if !chosen.stdout {
                cmd.stdout(Stdio::inherit());
            }
            if !chosen.stderr {
                cmd.stderr(Stdio::inherit());
            }
            set_colour(&mut cmd, &mut self.added_env.borrow_mut(), false);
            if self.bridge_env.replace(false) {
                cmd.env_remove(bridge::VAR);
            }
            self.no_tty
                .store(false, std::sync::atomic::Ordering::SeqCst);
            self.bridge_fd
                .store(-1, std::sync::atomic::Ordering::SeqCst);
            self.install_pre_exec(&mut cmd);
            self.foreground_tty
                .store(fd, std::sync::atomic::Ordering::SeqCst);
            self.exec_reset
                .store(true, std::sync::atomic::Ordering::SeqCst);
            held = crate::engine::std::term::hold_writes();
            let spawned = cmd.spawn();
            self.exec_reset
                .store(false, std::sync::atomic::Ordering::SeqCst);
            self.foreground_tty
                .store(-1, std::sync::atomic::Ordering::SeqCst);
            spawned
        };
        if spawned.is_ok() {
            self.hand_files_over();
        }
        let child =
            spawned.map_err(|e| anyhow!("failed to spawn command {}: {e}", self.describe()))?;
        let pid = child.id() as libc::pid_t;
        // Captured once the command has started (capturing first would hand
        // it the capture's pipes as its own stdout and stderr), this
        // process's writes held from before the spawn until then, so none
        // lands on the terminal the command has.
        lent.quiet = crate::engine::std::term::quiet_while_lent(held);
        let bound = children::bind(
            signals,
            &parent,
            child.id(),
            Some(pid),
            children::Kind::Process,
        );
        let status = loop {
            let mut status = 0;
            // SAFETY: waitpid on this process's own child.
            let rc = unsafe { libc::waitpid(pid, &mut status, libc::WUNTRACED) };
            if rc < 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                bound.mark_ended();
                let mut child = child;
                let _ = child.try_wait();
                drop(lent);
                return Err(anyhow!(
                    "failed to wait for command {}: {err}",
                    self.describe()
                ));
            }
            if libc::WIFSTOPPED(status) {
                let stop = libc::WSTOPSIG(status);
                if stop == libc::SIGTTIN || stop == libc::SIGTTOU {
                    // Stopped touching the terminal from the background
                    // (it gave its group up): the terminal its group's
                    // again first, as `fg` does, or it stops at once anew.
                    with_ttou_blocked(|| {
                        // SAFETY: tcsetpgrp on the terminal this holds.
                        unsafe { libc::tcsetpgrp(fd, pid) };
                    });
                }
                // SAFETY: a signal to the group the child leads.
                unsafe { libc::killpg(pid, libc::SIGCONT) };
                continue;
            }
            break process::ExitStatus::from_raw(status);
        };
        bound.mark_ended();
        drop(child);
        drop(lent);
        // A signal to this process (SIGTERM, a hangup) while the command ran
        // stopped the command too: the task ends as stopped, not with what
        // the command exited with, the stop read once the watcher has
        // recorded one the signal handler noted. A command that ended by a
        // SIGTERM or a hangup (or a shell's exit code for one), as sent to
        // the whole run, may have ended before this process's handler ran:
        // it is waited for a moment first. A Ctrl+C typed meanwhile is the
        // command's alone, so one ended by SIGINT is not. A token the task
        // cancelled itself stopped the command alone, and the task goes
        // on.
        if !stopped_before && ended_by_a_stop(&status) {
            crate::engine::cancellation::wait_for_stop_note(
                crate::engine::cancellation::LENT_STOP_NOTE_WAIT,
            );
        }
        crate::engine::cancellation::settle_noted_stop(signals);
        if !stopped_before && signals.kind().is_some() {
            return Err(std::io::Error::other(signals.exit_for()).into());
        }
        Ok(status)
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

/// Whether a command ended as a stop sent to the whole run ends one: by
/// SIGTERM or SIGHUP, or with the exit code a shell gives them (143, 129).
/// Not SIGINT: a Ctrl+C typed while it had the terminal was its alone.
#[cfg(unix)]
fn ended_by_a_stop(status: &process::ExitStatus) -> bool {
    use std::os::unix::process::ExitStatusExt;
    matches!(status.signal(), Some(libc::SIGTERM | libc::SIGHUP))
        || matches!(status.code(), Some(143 | 129))
}

/// Whether a program a bridged run handed over to ended as a stop to the
/// run ends one: as [`ended_by_a_stop`] says, or by SIGINT, or with the
/// exit code a shell gives it (130). SIGINT counts here: the program has
/// no terminal of its own for a Ctrl+C typed at it to come from, so one
/// came to the run's group, as the TUI's Ctrl+C does.
#[cfg(unix)]
fn handed_over_ended_by_a_stop(status: &process::ExitStatus) -> bool {
    use std::os::unix::process::ExitStatusExt;
    ended_by_a_stop(status) || status.signal() == Some(libc::SIGINT) || status.code() == Some(130)
}

/// The modes of the terminal `fd`, None when they cannot be read.
#[cfg(unix)]
fn termios_of(fd: std::os::fd::RawFd) -> Option<libc::termios> {
    // SAFETY: tcgetattr fills a zeroed termios.
    let mut modes: libc::termios = unsafe { std::mem::zeroed() };
    (unsafe { libc::tcgetattr(fd, &mut modes) } == 0).then_some(modes)
}

/// What lends the terminal to a `run_with_terminal()` command, let go in
/// the order of its fields: the terminal back to this process
/// ([`RestoreForeground`]), then fds 1 and 2 back on it and what was written
/// meanwhile written there ([`crate::engine::std::term::quiet_while_lent`]),
/// then SIGTTOU at its disposition again ([`IgnoreTtou`]). The output is
/// let go only once the terminal is this process's again, so what it held
/// lands on the terminal after the command has given it up, never on the
/// command's own display (a full-screen program's, still up while its
/// group has the terminal).
#[cfg(unix)]
struct TerminalLend {
    _back: RestoreForeground,
    quiet: Option<crate::engine::std::term::LentQuiet>,
    _ttou: IgnoreTtou,
}

/// SIGTTOU ignored, process-wide, while this lives, as a job-control shell
/// ignores it: no write to the terminal, and no change to its modes or
/// foreground group, stops this process from the background, whatever
/// thread does it. Its disposition as it was put back when dropped. A
/// `run_with_terminal()` command gets it at its default ([`EXEC_RESET`]);
/// a child another thread spawns meanwhile (a `spawn()` in a task's
/// thread) inherits it ignored, as a disposition of SIG_IGN is kept
/// across `exec`.
#[cfg(unix)]
struct IgnoreTtou(libc::sigaction);

#[cfg(unix)]
impl IgnoreTtou {
    fn new() -> IgnoreTtou {
        // SAFETY: sigaction with zeroed values this function fills.
        unsafe {
            let mut ignore: libc::sigaction = std::mem::zeroed();
            ignore.sa_sigaction = libc::SIG_IGN;
            libc::sigemptyset(&mut ignore.sa_mask);
            let mut old: libc::sigaction = std::mem::zeroed();
            libc::sigaction(libc::SIGTTOU, &ignore, &mut old);
            IgnoreTtou(old)
        }
    }
}

#[cfg(unix)]
impl Drop for IgnoreTtou {
    fn drop(&mut self) {
        // SAFETY: the disposition `new` read back.
        unsafe { libc::sigaction(libc::SIGTTOU, &self.0, std::ptr::null_mut()) };
    }
}

/// Run `f` with SIGTTOU blocked on this thread, as a job-control shell
/// does around `tcsetattr` and `tcsetpgrp`, which from the background
/// would stop the process.
#[cfg(unix)]
fn with_ttou_blocked<T>(f: impl FnOnce() -> T) -> T {
    // SAFETY: this thread's signal mask, set and put back.
    unsafe {
        let mut ttou: libc::sigset_t = std::mem::zeroed();
        let mut old: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut ttou);
        libc::sigaddset(&mut ttou, libc::SIGTTOU);
        libc::pthread_sigmask(libc::SIG_BLOCK, &ttou, &mut old);
        let out = f();
        libc::pthread_sigmask(libc::SIG_SETMASK, &old, std::ptr::null_mut());
        out
    }
}

/// Gives the terminal back to this process when dropped, after
/// `run_with_terminal()`: both its modes and its foreground group, despite
/// the name. First the modes it had before the command ran, which one that
/// died without restoring its own (raw mode, no echo) would leave, set once
/// what the command wrote has gone out, or after a bounded wait for it
/// ([`crate::engine::std::term::drain_terminal`]), as a screen's release
/// sets them (a terminal that hung up never drains); then this process's
/// group the foreground group again, last, so a key typed before the caller
/// takes a screen again meets the fewest moments with this process in the
/// foreground. Where the screen released last read Ctrl+C as a key
/// ([`crate::engine::std::term::released_reads_interrupts_as_keys`]), the
/// terminal's interrupts go off first, before the wait, and stay off, the
/// foreground group this process's at once: a Ctrl+C typed as the command
/// ends is then input the next take reads as a key, neither a signal to the
/// command's emptied group nor one to this process (the next program lent
/// the terminal, or the process's end where none is, puts them back on).
/// SIGTTOU is blocked on this thread meanwhile, as a job-control shell
/// blocks it: from the background, `tcsetattr` and `tcsetpgrp` would stop
/// the process.
#[cfg(unix)]
struct RestoreForeground {
    tty: std::fs::File,
    modes: Option<libc::termios>,
}

#[cfg(unix)]
impl Drop for RestoreForeground {
    fn drop(&mut self) {
        use std::os::fd::AsRawFd;
        let fd = self.tty.as_raw_fd();
        let keys = crate::engine::std::term::released_reads_interrupts_as_keys();
        if keys {
            crate::engine::std::term::interrupts_left_off();
        }
        // SAFETY: plain terminal calls on a descriptor this value owns.
        with_ttou_blocked(|| unsafe {
            if keys {
                if let Some(mut now) = termios_of(fd) {
                    now.c_lflag &= !libc::ISIG;
                    libc::tcsetattr(fd, libc::TCSANOW, &now);
                }
                libc::tcsetpgrp(fd, libc::getpgrp());
            }
            if let Some(modes) = &self.modes {
                let mut modes = *modes;
                if keys {
                    modes.c_lflag &= !libc::ISIG;
                }
                crate::engine::std::term::drain_terminal(fd);
                libc::tcsetattr(fd, libc::TCSANOW, &modes);
            }
            libc::tcsetpgrp(fd, libc::getpgrp());
        });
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

/// What a forwarder thread is doing ([`forward`] to the CLI's streams,
/// [`forward_to_bridge`] to the bridge), for a wait deciding whether the
/// child's output has all been passed on. Only [`forward_to_bridge`]
/// counts what it reads and passes on, for [`Activity::note_leftovers`].
#[derive(Default)]
struct Activity {
    /// Writing what it read: a slow reader is progress.
    busy: std::sync::atomic::AtomicBool,
    /// When it last read, in ms of [`Activity::now`].
    read_ms: std::sync::atomic::AtomicU64,
    /// The pipe it reads, shared with the thread, so that it stays open
    /// while its owner asks how much is left in it
    /// ([`Activity::note_leftovers`]).
    pipe: std::sync::OnceLock<Arc<std::fs::File>>,
    /// Held over each read of the pipe, and counting the bytes read, so
    /// that a count of what is left in the pipe taken under it too is
    /// exact ([`Activity::note_leftovers`]).
    read: std::sync::Mutex<u64>,
    /// How many of the bytes read it passed on.
    passed_on: std::sync::atomic::AtomicU64,
    /// The count of bytes passed on ([`Activity::passed_on`]) that what was
    /// left in the pipe at the reap ends at, once noted
    /// ([`Activity::note_leftovers`]); 0 for none.
    leftovers_end: std::sync::atomic::AtomicU64,
}

impl Activity {
    /// Note what is left in its pipe now, its child reaped: at most the
    /// pipe's capacity, written by the child or by a grandchild sharing the
    /// pipe before the reap, all of which a wait on the forwarder lets it
    /// pass on ([`settle_forwarders`]); what comes after is a grandchild's.
    #[cfg(unix)]
    fn note_leftovers(&self) {
        use std::os::fd::AsRawFd;
        use std::sync::atomic::Ordering::SeqCst;
        let Some(pipe) = self.pipe.get() else {
            return;
        };
        let read = self.read.lock().unwrap_or_else(|p| p.into_inner());
        let mut left: libc::c_int = 0;
        // SAFETY: FIONREAD into an int, on the pipe this activity keeps
        // open.
        if unsafe { libc::ioctl(pipe.as_raw_fd(), libc::FIONREAD, &mut left) } == 0 && left > 0 {
            self.leftovers_end.store(*read + left as u64, SeqCst);
        }
    }

    /// Whether it has yet to pass on what was left in its pipe at the reap
    /// ([`Activity::note_leftovers`]).
    fn owes_leftovers(&self) -> bool {
        use std::sync::atomic::Ordering::SeqCst;
        self.passed_on.load(SeqCst) < self.leftovers_end.load(SeqCst)
    }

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

/// Keep `handle`, a forwarder a wait left running, in [`LEFT`], joining and
/// letting go of the ones kept before that have finished since, so a
/// long-lived process holds only those still running.
fn leave_running(handle: std::thread::JoinHandle<()>) {
    let finished: Vec<_> = {
        let mut left = LEFT.lock().unwrap();
        let (finished, running) = left.drain(..).partition(|h| h.is_finished());
        *left = running;
        left.push(handle);
        finished
    };
    for h in finished {
        let _ = h.join();
    }
}

/// How long the output of a child that has exited is passed on before what
/// is left is let go: after its wait (a backgrounded grandchild holding the
/// pipe, writing or not), and again at the CLI's exit.
pub const FORWARD_BOUND: Duration = Duration::from_secs(2);

/// Once their child is reaped: `forwarders` pass on what it wrote until
/// their pipes end, a pipe still open (a grandchild holding it) until it
/// has been quiet for [`FORWARD_GRACE`] since the reap, until `deadline`
/// at most, or until `cancelled`; one still running then is left to
/// finish at the CLI's exit ([`leave_running`]). What the child itself
/// left in a pipe, where noted ([`Activity::note_leftovers`]), is waited for
/// past `deadline`, without a bound but a stop's (`cancelled`): it is in
/// the pipe already, at most the pipe's capacity, and passing it on waits
/// on no reader past the bridge's own bound ([`bridge::bound_sends`]), so
/// however loaded the machine, the child's last lines are passed on.
fn settle_forwarders(
    forwarders: Vec<Forwarder>,
    deadline: std::time::Instant,
    cancelled: impl Fn() -> bool,
) {
    let reaped = Activity::now();
    for f in forwarders {
        while !f.handle.is_finished()
            && !cancelled()
            && (f.activity.owes_leftovers()
                || (std::time::Instant::now() < deadline
                    && !f.activity.quiet_since(reaped, FORWARD_GRACE)))
        {
            std::thread::sleep(Duration::from_millis(2));
        }
        if f.handle.is_finished() {
            let _ = f.handle.join();
        } else {
            leave_running(f.handle);
        }
    }
}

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
/// - With `log` (the command's `output_log(...)`), what is read is written
///   to it before anything is shown, partial lines and colour included,
///   whatever the console does with it, redacted of the run's secrets
///   ([`crate::out::LogRedactor`]): while there are any, a line once it
///   ends.
fn forward(
    mut pipe: impl std::io::Read + std::os::fd::AsRawFd + Send + 'static,
    stderr: bool,
    log: Option<SharedLog>,
) -> Forwarder {
    use std::sync::atomic::Ordering::SeqCst;
    let activity = Arc::new(Activity::default());
    let mine = activity.clone();
    let handle = std::thread::Builder::new()
        .name("program-output".into())
        .spawn(move || {
            let mut buf = [0u8; 8192];
            // Not yet copied; its first `shown` bytes written out already.
            let mut line = Vec::new();
            let mut shown = 0;
            // Whether a show of the line being gathered went into a screen's
            // capture, which copies it: then this forwarder does not.
            let mut captured = false;
            let show = |bytes: &[u8]| crate::engine::std::term::write_std_unit(stderr, bytes);
            let fd = if stderr { 2 } else { 1 };
            let mut redactor = log.as_ref().map(|_| crate::out::LogRedactor::default());
            let write_log = |bytes: Vec<u8>| {
                if let Some(log) = &log
                    && !bytes.is_empty()
                {
                    log.lock().unwrap_or_else(|p| p.into_inner()).write(&bytes);
                }
            };
            loop {
                match pipe.read(&mut buf) {
                    Ok(0) => break,
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                    Ok(n) => {
                        mine.busy.store(true, SeqCst);
                        mine.read_ms.store(Activity::now(), SeqCst);
                        if let Some(r) = &mut redactor {
                            write_log(r.push(&buf[..n]));
                        }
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
            if let Some(r) = &mut redactor {
                write_log(r.finish());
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
        })
        .expect("a thread to pass on a program's output");
    Forwarder { handle, activity }
}

/// A wait after each read of a handed-over program's pipe before it is
/// passed on, for tests, to make passing on what the program left at its
/// reap outlast the forwarders' other bounds
/// (`ASPECT_TEST_FORWARD_PASS_DELAY_MS`, at most 2 s).
fn test_forward_pass_delay() -> Option<Duration> {
    std::env::var("ASPECT_TEST_FORWARD_PASS_DELAY_MS")
        .ok()?
        .parse::<u64>()
        .ok()
        .map(|ms| Duration::from_millis(ms.min(2000)))
}

/// A wait between the start of a hand-over and its spawn, for tests, to
/// widen the moment a stop's backstop can close it in
/// (`ASPECT_TEST_HAND_OVER_SPAWN_DELAY_MS`, at most 2 s).
fn test_hand_over_delay() -> Option<Duration> {
    std::env::var("ASPECT_TEST_HAND_OVER_SPAWN_DELAY_MS")
        .ok()?
        .parse::<u64>()
        .ok()
        .map(|ms| Duration::from_millis(ms.min(2000)))
}

/// The lines a handed-over program's forwarders hold back
/// ([`forward_to_bridge`]), for the run's end to copy, whichever way it
/// ends ([`copy_held_lines`]).
static HELD_LINES: std::sync::Mutex<Vec<Arc<HeldLine>>> = std::sync::Mutex::new(Vec::new());

/// Copy the unended line each handed-over program's forwarder holds to the
/// task's output, ended, and copy nothing more ([`HeldLine::copy_and_close`]):
/// at the run's end, its program reaped or killed by a stop
/// ([`bridge::end_handed_over`]).
pub(crate) fn copy_held_lines() {
    let held = HELD_LINES.lock().unwrap_or_else(|p| p.into_inner()).clone();
    for line in held {
        line.copy_and_close();
    }
}

/// The unended line a [`forward_to_bridge`] thread holds back from the
/// task's output, and the descriptor it came on.
struct HeldLine {
    fd: i32,
    state: std::sync::Mutex<HeldState>,
}

/// What a [`HeldLine`] holds.
struct HeldState {
    /// The line so far.
    line: Vec<u8>,
    /// Copied for good ([`HeldLine::copy_and_close`]): nothing more is
    /// copied after it.
    closed: bool,
}

impl HeldLine {
    /// Copy what of `bytes`, the next the pipe gave, ends a line to the
    /// task's output, holding back the rest (up to [`MAX_FORWARD_LINE`],
    /// past which it is copied too); nothing once closed.
    fn copy_whole_lines(&self, bytes: &[u8]) {
        let mut held = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if held.closed {
            return;
        }
        held.line.extend_from_slice(bytes);
        let whole = held
            .line
            .iter()
            .rposition(|&b| b == b'\n')
            .map(|end| end + 1)
            .or((held.line.len() > MAX_FORWARD_LINE).then_some(held.line.len()));
        if let Some(end) = whole {
            crate::out::copy_std(self.fd, &held.line[..end]);
            held.line.drain(..end);
        }
    }

    /// Copy the line held back to the task's output, ended, and copy
    /// nothing more: at the pipe's end, or, a grandchild still holding the
    /// pipe, once the bridge's end has ended the feed's unended line too.
    /// Once.
    fn copy_and_close(&self) {
        let mut held = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if std::mem::replace(&mut held.closed, true) || held.line.is_empty() {
            return;
        }
        held.line.push(b'\n');
        crate::out::copy_std(self.fd, &held.line);
        held.line.clear();
    }
}

/// Pass what the program a bridged run handed itself over to writes to
/// `pipe` (its stdout, or with `stderr` its stderr) into the bridge's feed
/// as the CLI's own lines, and copy it to the task's output a whole line
/// at a time ([`HeldLine`]), as [`forward`] copies them. An unended line
/// waits in the feed for its end, or the bridge's
/// ([`bridge::finish_by`]); in the output files for the pipe's, or the
/// run's ([`copy_held_lines`]).
///
/// - No task's AXL drains the feed once the run handed over, so the
///   forwarder sends what each read passed in
///   ([`bridge::send_cli_lines_now`]): one read passes in fewer lines than
///   the feed keeps, and a TUI slow to read them holds the program back,
///   as a full pipe would. A bridged child's stderr is its stdout
///   (`main`'s `dup2`), so the program's two are one pipe, one forwarder
///   ([`pipe_output`]).
/// - Once the program is reaped, writes to the bridge give up at a bound
///   ([`bridge::bound_sends`]): a TUI slow to read what it left gets what
///   it took by then, and `ui.jsonl` and the output files all of it.
/// - Nothing goes to the CLI's stdout or stderr, which the TUI reads
///   unredacted of the run's secret flags: what comes once the bridge has
///   sent its end (a grandchild still writing to the pipe, in the moment
///   before this process exits) reaches no feed, and once the held line is
///   copied for good, no output file either.
fn forward_to_bridge(pipe: impl Into<std::os::fd::OwnedFd>, stderr: bool) -> Forwarder {
    use std::os::fd::AsRawFd;
    use std::sync::atomic::Ordering::SeqCst;
    let pipe = Arc::new(std::fs::File::from(pipe.into()));
    let activity = Arc::new(Activity::default());
    let _ = activity.pipe.set(pipe.clone());
    let mine = activity.clone();
    let line = Arc::new(HeldLine {
        fd: if stderr { 2 } else { 1 },
        state: std::sync::Mutex::new(HeldState {
            line: Vec::new(),
            closed: false,
        }),
    });
    HELD_LINES
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .push(line.clone());
    let handle = std::thread::Builder::new()
        .name("program-bridge".into())
        .spawn(move || {
            let mut buf = [0u8; 8192];
            let fd = pipe.as_raw_fd();
            let pass_delay = test_forward_pass_delay();
            loop {
                // Wait for the pipe to have something, or to end, before the
                // read under `read`'s lock, which then never blocks on it.
                let mut ready = libc::pollfd {
                    fd,
                    events: libc::POLLIN,
                    revents: 0,
                };
                // SAFETY: a poll of the pipe this thread owns.
                if unsafe { libc::poll(&mut ready, 1, -1) } < 0 {
                    if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                        continue;
                    }
                    break;
                }
                let n = {
                    let mut read = mine.read.lock().unwrap_or_else(|p| p.into_inner());
                    match std::io::Read::read(&mut &*pipe, &mut buf) {
                        Ok(0) => break,
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(_) => break,
                        Ok(n) => {
                            *read += n as u64;
                            n
                        }
                    }
                };
                mine.busy.store(true, SeqCst);
                mine.read_ms.store(Activity::now(), SeqCst);
                if let Some(delay) = pass_delay {
                    std::thread::sleep(delay);
                }
                let fed = bridge::route(line.fd, &buf[..n]);
                line.copy_whole_lines(&buf[..n]);
                if fed {
                    bridge::send_cli_lines_now();
                }
                mine.passed_on.fetch_add(n as u64, SeqCst);
                mine.busy.store(false, SeqCst);
            }
            line.copy_and_close();
        })
        .expect("a thread to pass on a program's output");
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

/// What a `stdout`/`stderr` argument sets the stream to, for
/// [`Command::choose`].
fn given(io: &Either<values::StringValue<'_>, stream::Writable>) -> Given {
    match io {
        Either::Left(mode) if mode.as_str() == "piped" => Given::Piped,
        Either::Left(_) => Given::Other,
        Either::Right(_) => Given::File,
    }
}

/// Resolve a `stdout`/`stderr` argument to a [`Stdio`]. Accepts the mode
/// strings `"null"`/`"piped"`/`"inherit"`, or a writable file stream from
/// `fs.create(...)` — whose owned file is taken and handed to the child so its
/// output lands directly on disk. `field` names the caller for error messages;
/// an inherited stdout or stderr is noted as an untracked writer
/// ([`axl_types::terminal::note_untracked_writer`]).
pub(crate) fn stdio_from<'v>(
    io: Either<values::StringValue<'v>, stream::Writable>,
    field: &str,
) -> anyhow::Result<Stdio> {
    match io {
        Either::Left(mode) => match mode.as_str() {
            "null" => Ok(Stdio::null()),
            "piped" => Ok(Stdio::piped()),
            "inherit" => {
                match field {
                    "stdout" => axl_types::terminal::note_untracked_writer(1),
                    "stderr" => axl_types::terminal::note_untracked_writer(2),
                    _ => {}
                }
                Ok(Stdio::inherit())
            }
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
    /// reaches every process in the group, not just the child. The CLI's
    /// own group is refused: stopping the child would signal the CLI. Leave
    /// `process_group` unset to run the child in the CLI's group. `exec()`
    /// refuses a command with one: it runs in this process's place and
    /// group. This setting has no effect on Windows.
    fn process_group<'v>(
        this: values::Value<'v>,
        #[starlark(require = pos)] group: i32,
    ) -> anyhow::Result<values::Value<'v>> {
        let cmd = this.downcast_ref_err::<Command>().into_anyhow_result()?;
        if group < 0 {
            return Err(anyhow!("process group must be non-negative, got {group}"));
        }
        #[cfg(unix)]
        if group == unsafe { libc::getpgrp() } {
            return Err(anyhow!(
                "process group {group} is the CLI's own: stopping the child would signal the CLI; leave process_group unset to run the child in the CLI's group"
            ));
        }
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
    /// `ASPECT_BRIDGE` with this process's pid, the screen size `cols` by
    /// `rows` it shows the run in and the background its terminal said it
    /// has), which `Child.bridge()` reads, one JSON message a line. The
    /// child heeds it only as this process's child. It leads a process
    /// group of its own (`process_group(0)`, unless one was given), so a
    /// SIGINT to it as a terminal's reaches its run alone; so it cannot be
    /// `interactive(True)`. It starts with SIGINT blocked, which the child
    /// unblocks once its handlers are installed, so a SIGINT in its first
    /// moments stops its run as any stop does rather than killing it. Unix
    /// only: spawning so elsewhere fails.
    fn bridge<'v>(
        this: values::Value<'v>,
        #[starlark(require = pos)] cols: i32,
        #[starlark(require = pos)] rows: i32,
    ) -> anyhow::Result<values::Value<'v>> {
        let cmd = this.downcast_ref_err::<Command>().into_anyhow_result()?;
        cmd.bridge
            .set(Some(checked_screen_size("bridge", cols, rows)?));
        if cmd.process_group.get().is_none() {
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
    /// SIGQUIT, SIGPIPE, SIGTTOU and SIGTTIN as the CLI got them: at their
    /// default, or ignored where it was started with them ignored (`nohup`'s
    /// SIGHUP). Nothing after it runs: no
    /// defer, hook or closing line. A task that keeps history has its
    /// output files written out and its record ended first, as a run that
    /// handed over: no exit code, its outcome `replaced` and its closing
    /// line `replaced by <program> (exec)`. Returns only by failing, when
    /// the exec does (no such program; the record then running again, this
    /// process in the directory it was in), or for a command with `bridge()`,
    /// `process_group(...)` or `output_log(...)`, refused before anything.
    /// Unix only.
    ///
    /// In a run the TUI shows (a bridged child), the program does not take
    /// this process's place: it runs as this process's child, in its
    /// process group, with the same stdin and signal dispositions, and
    /// this process waits for it and exits with its code (or by its
    /// signal). Its stdout and stderr are pipes the CLI reads: what it
    /// writes is the run's own output, as a spawned child's is, sent to the
    /// TUI as the CLI's lines after those the task wrote and kept in the
    /// run's output files and `ui.jsonl`, redacted of the run's secrets.
    /// The TUI's Ctrl+C and SIGTERM reach it as the group's, and one that
    /// did not (sent to this process alone, or a hangup) is passed
    /// on to it once, as the signal it came as. One that came before the
    /// program was started is passed on just after the spawn, landing on its
    /// first instructions, before any handler of its own is set; one that
    /// lands in the forked child before its signals are reset ends the child
    /// before the program runs at all. One still running after the
    /// stop's grace (or a second signal) is killed with what is left in the
    /// run's process group, the run ending with the signal's code; the
    /// watch that stops a run once the TUI is gone stops it too (a SIGINT,
    /// then the same after three seconds). Its record then takes the
    /// program's exit code once it ends (a stop's, 128 + its signal, for one
    /// a stop ended) and whether the run was stopped, and the TUI's `exit`
    /// message says the same.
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
            // Both ways refuse some commands before anything
            // (`exec_refusal`), which leaves the record as it is.
            let ending = cmd.exec_refusal().is_none();
            if bridge::accepted().is_some() {
                let summary = cmd.summary();
                let colour = crate::color::stdout_supports_color();
                return Err(cmd.hand_over_bridged(colour, || {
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

    /// Run the command with the terminal and wait for it, as a job-control
    /// shell runs a foreground job, then take the terminal back: for a
    /// full-screen feature that gives the terminal to a program (`aspect
    /// run`) and comes back once it ends. Release the screen first
    /// (`screen.release()`); take it again after (`ctx.std.term.take()`).
    ///
    /// The command gets the CLI's stdin, stdout and stderr (those the task
    /// did not set), an empty signal mask, SIGINT, SIGTERM, SIGHUP,
    /// SIGTSTP, SIGQUIT and SIGPIPE as the CLI got them (at their default,
    /// or ignored where it was started with them ignored), and a process
    /// group of its own, which is made the terminal's foreground group
    /// while it runs: a Ctrl+C or Ctrl+\ typed meanwhile reaches it and
    /// what it started, never this process. A Ctrl+Z stops it, and it is resumed
    /// at once (SIGCONT to its group), the terminal still its: this process
    /// has no job control to hand it to. Once it ends, this process's group
    /// is the foreground group again and the terminal's modes are put back
    /// as they were before it ran.
    ///
    /// The child is bound to `cancellation` as in [`spawn`]: cancelling it
    /// stops the child's whole group, and the task goes on with how it
    /// ended; after it ended, cancelling it still stops what it left
    /// running in its group (a job it started with `&`), until the group is
    /// empty. Left uncancelled, that runs on. The wait runs to the child's
    /// end. A signal to this process (a SIGTERM or a hangup, 143; a `kill
    /// -INT`, 130) while the child runs, which reaches the child as its
    /// stop, ends the task as stopped once the child has ended, also where
    /// the same signal ended the child first: a child ended by SIGTERM or
    /// SIGHUP (or exiting 143 or 129) has the CLI wait up to 100 ms for its
    /// own handler to note the stop. One window is left: a
    /// signal whose handler has not run within that time (a heavily loaded
    /// machine) is not seen there, and the task goes on with how the child
    /// ended until it next reads the stop. A Ctrl+C typed meanwhile is the
    /// child's alone. Called after a stop (from a `ctx.defer`, say), the
    /// child runs, on a token of its own unless given one, and its status
    /// is returned.
    ///
    /// While the command runs this process writes nothing to the terminal:
    /// its own output and what else reaches its stdout and stderr, where
    /// either is the terminal, are held (and copied to the task's output
    /// files as they come), then written to the terminal once the command
    /// has ended and the terminal is this process's again. From before the
    /// command starts until then this process ignores SIGTTOU, as a
    /// job-control shell does, so a terminal set to stop background writers
    /// (`stty tostop`) never stops it; the command gets SIGTTOU and SIGTTIN
    /// as the CLI got them, at their default unless started ignored. A
    /// command stopped for touching the terminal from the background
    /// (SIGTTIN, SIGTTOU) is given the terminal again before it is resumed.
    ///
    /// Returns its `std.process.ExitStatus`, as `status()` does: `code`,
    /// its exit code, or `signal`, the signal that ended it (`success` and
    /// `stopped_signal` too, the latter always None). Fails, before
    /// anything runs, for a command with `bridge()`, `process_group(...)`
    /// or `output_log(...)`, or with a stream set to `"piped"` (nothing
    /// reads or writes the pipe while it runs) or to a file that went to a
    /// child before (see [`stdout`]), while a screen holds the
    /// terminal, without a controlling terminal, and while this process
    /// runs in the background (another job has the terminal); fails also
    /// when the command cannot start. Unix only.
    fn run_with_terminal<'v>(
        this: values::Value<'v>,
        #[starlark(require = named, default = NoneOr::None)] cancellation: NoneOr<&'v Token>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<ExitStatus> {
        let cmd = this.downcast_ref_err::<Command>().into_anyhow_result()?;
        #[cfg(unix)]
        {
            return Ok(ExitStatus(cmd.run_with_terminal(
                &Env::from_eval(eval)?.signals,
                cancellation,
            )?));
        }
        #[cfg(not(unix))]
        {
            let _ = (eval, cancellation);
            return Err(anyhow!(
                "command {}: `run_with_terminal()` needs a Unix system",
                cmd.describe()
            ));
        }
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
        let (stdio, given) = match io.as_str() {
            "null" => (Stdio::null(), Given::Other),
            "piped" => (Stdio::piped(), Given::Piped),
            "inherit" => (Stdio::inherit(), Given::Other),
            v => return Err(anyhow::anyhow!("invalid stdin type {v}")),
        };
        cmd.choose(Stream::Stdin, stdio, given);
        Ok(this)
    }

    /// Configuration for the child process's standard output (stdout) handle.
    ///
    /// Unset, it is piped through the CLI (copied to the task's output, then
    /// passed on to the CLI's own), or for a child marked `interactive(True)`
    /// on a terminal, `"inherit"`. A process that should outlive the CLI sets
    /// it (a file, `"null"` or `"inherit"`), leads its own group
    /// (`process_group(0)`), and is bound to `cancellation =
    /// ctx.cancellation.new()`, so neither a stop nor the CLI's exit stops
    /// it: a piped one dies when it writes once the CLI has gone.
    ///
    /// Accepts the strings `"null"`, `"piped"`, `"inherit"`, or a writable file
    /// stream from `fs.create(...)` to redirect output straight to that file -
    /// letting a caller poll the child's liveness with `try_wait` and read the
    /// file afterwards instead of draining a pipe with `wait_with_output`.
    ///
    /// A file is the next spawned child's alone: once a child has started
    /// with it, the command closes its own handle on the file (the child
    /// keeps its own until it exits), so a task can spawn any number of
    /// commands with files of their own without running out of descriptors.
    /// Spawning the command again fails, naming the stream, until it is
    /// given a new file or another value; a spawn that fails keeps the file.
    fn stdout<'v>(
        this: values::Value<'v>,
        #[starlark(require = pos)] io: Either<values::StringValue<'v>, stream::Writable>,
    ) -> anyhow::Result<values::Value<'v>> {
        let cmd = this.downcast_ref_err::<Command>().into_anyhow_result()?;
        let given = given(&io);
        cmd.choose(Stream::Stdout, stdio_from(io, "stdout")?, given);
        Ok(this)
    }

    /// Configuration for the child process's standard error (stderr) handle.
    ///
    /// Unset, it is piped through the CLI (copied to the task's output, then
    /// passed on to the CLI's own), or for a child marked `interactive(True)`
    /// on a terminal, `"inherit"`. A process that should outlive the CLI sets
    /// it (a file, `"null"` or `"inherit"`), leads its own group
    /// (`process_group(0)`), and is bound to `cancellation =
    /// ctx.cancellation.new()`, so neither a stop nor the CLI's exit stops
    /// it: a piped one dies when it writes once the CLI has gone.
    ///
    /// Accepts the same values as [`stdout`]; a file is the next spawned
    /// child's alone, as there.
    fn stderr<'v>(
        this: values::Value<'v>,
        #[starlark(require = pos)] io: Either<values::StringValue<'v>, stream::Writable>,
    ) -> anyhow::Result<values::Value<'v>> {
        let cmd = this.downcast_ref_err::<Command>().into_anyhow_result()?;
        let given = given(&io);
        cmd.choose(Stream::Stderr, stdio_from(io, "stderr")?, given);
        Ok(this)
    }

    /// Also write the child's output, as the CLI passes it on, to the file
    /// at `path`: the stdout and stderr the task left to the runtime, as it
    /// is read, partial lines and colour included, while the console shows
    /// it as it would without. The file is redacted of the run's secrets as
    /// the task's history is (each `<REDACTED>`): while there are any, a
    /// line is written once it ends, so one split across reads is found.
    /// Where the CLI's stdout and stderr are one file (a terminal, a CI
    /// log) the child's two are one pipe, so the file has them in the order
    /// the child wrote them; else each stream's is written as it comes.
    ///
    /// A relative `path` is taken from the CLI's working directory when
    /// `output_log` is called, not the command's `current_dir`. Each spawn
    /// creates the file, `0600`, with any directories it lacks (`0700`), and
    /// fails if it exists; a spawn that fails removes it. What the CLI
    /// reads is written by the time the stream ends, so once `wait()`
    /// returns the file has what the child wrote, unless the wait was
    /// cancelled or gave up at its bound (a process the child left behind
    /// holding the pipe, or a CLI stream nobody reads): such a stream's
    /// forwarder goes on writing until the CLI exits. Fails at the spawn for a child
    /// marked `interactive(True)` or with both stdout and stderr set, whose
    /// output does not pass through the CLI, and for `exec()` and
    /// `run_with_terminal()`, which give the command the CLI's streams.
    ///
    /// ```python
    /// child = ctx.std.process.command("make").output_log(log_path).spawn()
    /// ```
    fn output_log<'v>(
        this: values::Value<'v>,
        #[starlark(require = pos)] path: values::StringValue<'v>,
    ) -> anyhow::Result<values::Value<'v>> {
        let cmd = this.downcast_ref_err::<Command>().into_anyhow_result()?;
        let path = std::path::absolute(path.as_str())
            .map_err(|e| anyhow!("output_log({:?}): {e}", path.as_str()))?;
        *cmd.output_log.borrow_mut() = Some(path);
        Ok(this)
    }

    /// Executes the command as a child process, returning a handle to it.
    ///
    /// Stdin, stdout and stderr the task did not set are the runtime's: see
    /// [`interactive`] and [`stdin`]/[`stdout`]/[`stderr`]. A process that
    /// should outlive the CLI sets its stdout and stderr, leads its own group
    /// (`process_group(0)`), so a Ctrl+C on the CLI does not reach it, and is
    /// bound to `cancellation = ctx.cancellation.new()`, so neither a stop
    /// nor the CLI's exit stops it.
    ///
    /// The child is bound to `cancellation`, `ctx.cancellation.root` unless
    /// given: when that token is cancelled (Ctrl+C for the root) the child is
    /// interrupted, then terminated, then killed, a grace between each, all
    /// to its whole process group if it leads one. Bind to
    /// `ctx.cancellation.new()` to keep a child out of that and stop it
    /// yourself. A child spawned from a post-task hook or `ctx.defer` after
    /// a cancel is cleanup, not part of what was cancelled: without an
    /// explicit token it gets one of its own, so the cancel does not stop
    /// it, and one still running when the task ends is stopped as the CLI
    /// exits.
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
    /// The child is bound to `cancellation` as in [`spawn`], and the wait is
    /// a safe point as in `Child.wait`: a cancelled root leaves it to return
    /// how the child ended, and only a forced body ends the task there.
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
    /// The secrets its command gave it ([`Command::typed_secrets`]), its
    /// own: what of its output is polled with `redact = True` is redacted
    /// of them, and nothing else is.
    #[allocative(skip)]
    secrets: Vec<String>,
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
            secrets: vec![],
        }
    }

    /// What redacts this child's output as it is polled with `redact =
    /// True`: its own secrets ([`Child::secrets`]), as the output files
    /// redact them ([`crate::out::redact_shown`]).
    fn redactor(&self) -> stream::Redactor {
        let secrets = self.secrets.clone();
        stream::Redactor(std::sync::Arc::new(
            move |line: &str| match crate::out::redact_shown(line, &secrets) {
                std::borrow::Cow::Owned(shown) => Some(shown),
                std::borrow::Cow::Borrowed(_) => None,
            },
        ))
    }

    /// Wait for the child to exit, a safe point: the task's exit comes back
    /// instead only once the body is forced ([`Signals::force`]); a cancelled
    /// root alone leaves the wait to return how the child ended. `Ok(None)`
    /// when `timeout` passes first. Once it has exited, what it wrote is
    /// passed on in full, and an interactive one's screen taken again and its
    /// line written.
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
        let forwarders: Vec<_> = self.forwarders.borrow_mut().drain(..).collect();
        settle_forwarders(
            forwarders,
            std::time::Instant::now() + FORWARD_BOUND,
            || self.bound.token().is_cancelled(),
        );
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
    /// The child's pid, or the group it leads, for a signal sent now. Once
    /// the child was reaped its pid may be someone else's, so a signal then
    /// goes only to a group it led or joined that still has members (see
    /// [`Bound::live_target`]), and otherwise nowhere.
    fn target(&self) -> anyhow::Result<Option<Target>> {
        if self.inner.borrow().is_none() {
            return Err(anyhow::anyhow!("child is no longer active"));
        }
        Ok(self.bound.live_target())
    }
}

/// `cols` by `rows` as a screen size, each 1 to 65535; else an error that
/// names `method`.
fn checked_screen_size(method: &str, cols: i32, rows: i32) -> anyhow::Result<(u16, u16)> {
    let size = |n: i32, what: &str| {
        u16::try_from(n)
            .ok()
            .filter(|&n| n > 0)
            .ok_or_else(|| anyhow!("{method}(): {what} must be 1 to 65535, got {n}"))
    };
    Ok((size(cols, "cols")?, size(rows, "rows")?))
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

        Ok(stream::Readable::from(child_stdout).redacting(child.redactor()))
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

        Ok(stream::Readable::from(child_stderr).redacting(child.redactor()))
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
    /// `poller()`: one JSON message a line, a line too long to keep given as
    /// `{"t": "overlong", "bytes": N}`. Once: a second call fails, as does
    /// one for a child spawned without it.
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
        Ok(stream::Readable::bridge(pipe))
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
    /// parent follows (its builds' events), and where `set_screen_size()`
    /// writes the screen's size. The parent removes it once the run is
    /// read. None for any other child, or where none could be made.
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
    /// cancellation does, to its whole process group when it leads one: an
    /// interrupt, then a terminate signal 1.5 seconds later, then a kill 1.5
    /// seconds after that, each only if the child is still running. A group
    /// counts as running while any member remains, and after the kill a wait
    /// lasts up to one more second for the killed processes to exit.
    #[starlark(attribute)]
    fn cancellation<'v>(this: values::Value<'v>) -> anyhow::Result<Token> {
        let child = this.downcast_ref_err::<Child>().into_anyhow_result()?;
        Ok(Token::new(
            child.bound.token().clone(),
            child.bound.signals().clone(),
        ))
    }

    /// Tell a child spawned with `bridge(cols, rows)` that the screen it is
    /// shown in is now `cols` by `rows`: the size written to its run folder
    /// (`bridge_dir`), then SIGWINCH to it alone, so the builds it runs
    /// write their lines from then on at that width, those running now
    /// included. What it wrote already stays as it was written. Nothing for
    /// a child that has no run folder or has exited; fails for one spawned
    /// without `bridge()`, and where the size cannot be written.
    fn set_screen_size<'v>(
        this: values::Value<'v>,
        #[starlark(require = pos)] cols: i32,
        #[starlark(require = pos)] rows: i32,
    ) -> anyhow::Result<NoneType> {
        let child = this.downcast_ref_err::<Child>().into_anyhow_result()?;
        if !child.bridged {
            return Err(anyhow!(
                "the child has no bridge: spawn it with `bridge(cols, rows)`"
            ));
        }
        let (cols, rows) = checked_screen_size("set_screen_size", cols, rows)?;
        let Some(dir) = &child.bridge_dir else {
            return Ok(NoneType);
        };
        if let Some(target) = child.target()? {
            bridge::write_screen_size(dir, cols, rows)?;
            signal::window_changed(Target::Pid(target.pid()));
        }
        Ok(NoneType)
    }

    /// Send the child an interrupt now, what Ctrl+C at a terminal delivers
    /// (SIGINT; a console break on Windows), to its whole process group when
    /// it leads one. One signal, no escalation; `wait()` to see the result.
    /// Once the child has exited it is a no-op, unless the child led or
    /// joined a process group that still has members: they get the signal.
    fn interrupt<'v>(this: values::Value<'v>) -> anyhow::Result<NoneType> {
        let child = this.downcast_ref_err::<Child>().into_anyhow_result()?;
        if let Some(target) = child.target()? {
            child.bound.mark_asked();
            signal::interrupt(target);
        }
        Ok(NoneType)
    }

    /// Ask the child to exit now (SIGTERM; a console break on Windows), to
    /// its whole process group when it leads one. One signal, no escalation;
    /// `wait()` to see the result. Once the child has exited it is a no-op,
    /// unless the child led or joined a process group that still has
    /// members: they get the signal.
    fn terminate<'v>(this: values::Value<'v>) -> anyhow::Result<NoneType> {
        let child = this.downcast_ref_err::<Child>().into_anyhow_result()?;
        if let Some(target) = child.target()? {
            child.bound.mark_asked();
            signal::terminate(target);
        }
        Ok(NoneType)
    }

    /// Forces the child process to exit (SIGKILL), and with it every process
    /// in its process group when it leads one. Once the child has exited it
    /// is a no-op, unless the child led or joined a process group that still
    /// has members: they are killed. A cancelled child that `try_wait()` still
    /// reports running may be such a group, its leader gone and its members
    /// not yet stopped.
    fn kill<'v>(this: values::Value<'v>) -> anyhow::Result<NoneType> {
        let child = this.downcast_ref_err::<Child>().into_anyhow_result()?;
        if let Some(target) = child.target()? {
            signal::kill(target);
        }
        Ok(NoneType)
    }

    /// SIGKILL to the process group the child leads (spawned with
    /// `process_group(0)`, or `bridge()`, whose group id is its pid),
    /// whatever is still in it. For a `bridge()` child, unlike `kill()`, also
    /// once a wait saw it end, for what it started that outlived it: such a
    /// child is left unreaped by its waits until this call (or until the
    /// handle goes), so its pid, the group's id, cannot be another process's
    /// when the signal is sent. Any other child is reaped as a wait sees it
    /// end, after which this sends nothing. Whether the signal was sent:
    /// False for a child that leads no group of its own (or on a system
    /// without process groups), once its group is gone (Linux counts an
    /// ended child this has not yet reaped as still in it), for a child
    /// other than a `bridge()` one once a wait saw it end, and for every
    /// call after the first that came once a `bridge()` child had ended.
    fn kill_group<'v>(this: values::Value<'v>) -> anyhow::Result<bool> {
        let child = this.downcast_ref_err::<Child>().into_anyhow_result()?;
        Ok(child.bound.kill_group())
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
    /// A child leading its own process group whose `cancellation` was
    /// cancelled is waited for as its group: the wait ends once every
    /// member has gone or the stop sequence has ended.
    ///
    /// The wait is a safe point. A cancelled `ctx.cancellation.root` does
    /// not end it: a child bound to the root stops, and the wait returns how
    /// it ended (its `signal` is 2 after a SIGINT) for the task to go on
    /// with. Only once the body is forced, a few seconds after the signal or
    /// at a second one, does the wait end the task instead, with 130 (143
    /// for SIGTERM); see `ctx.cancellation` and `docs/axl.md` §17. The
    /// task's idle hooks (`ctx.hooks.idle`) run meanwhile, as in every wait
    /// on a child.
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
    /// A child leading its own process group whose `cancellation` was
    /// cancelled reads as running until its whole group has gone: its leader
    /// may have exited on the interrupt while processes it started are still
    /// being stopped. Once a status has been returned, every later call
    /// returns it too, even if a cancellation then starts stopping processes
    /// left in the group; `wait()` lasts until that stop has ended.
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
        let status = if timeout_ms == 0 || child.bound.reported() {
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

    /// A child is in the process group its command asked for: one of its own
    /// with `process_group(0)`, else the CLI's.
    #[cfg(unix)]
    #[test]
    fn a_child_is_in_the_process_group_its_command_asked_for() {
        let script = r#"echo $$ $(ps -o pgid= -p $$) > $1"#;
        let ours = unsafe { libc::getpgrp() };
        for (chain, own) in [("", false), (".process_group(0)", true)] {
            let got = run_child(script, chain);
            let ids: Vec<i32> = got.split_whitespace().map(|n| n.parse().unwrap()).collect();
            let (pid, pgid) = (ids[0], ids[1]);
            if own {
                assert_eq!(pgid, pid, "{chain}: leads its own group");
            } else {
                assert_eq!(pgid, ours, "{chain}: stays in the CLI's group");
            }
        }
    }

    /// `process_group` refuses the CLI's own group, which a stop would
    /// signal along with the child.
    #[cfg(unix)]
    #[test]
    fn process_group_refuses_the_clis_own_group() {
        let ours = unsafe { libc::getpgrp() };
        let result = crate::test::eval(&format!(
            r#"
def _impl(ctx):
    ctx.std.process.command("true").process_group({ours})
    return 0

t = task(implementation = _impl)
"#
        ))
        .run_task(0);
        let err = format!("{:#}", result.expect_err("refused"));
        assert!(err.contains("is the CLI's own"), "{err}");
    }

    /// `kill()` after the child exited still reaches the process group it
    /// led while that group has members: here a job the shell left behind.
    #[cfg(unix)]
    #[test]
    fn kill_reaches_the_group_a_reaped_leader_left() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("job");
        let path = path.display();
        let result = crate::test::eval(&format!(
            r#"
def _gone(ctx, pid):
    out = ctx.std.process.command("ps").args(["-o", "stat=", "-p", pid]).stdout("piped").stderr("null").spawn().wait_with_output()
    stat = out.stdout.strip()
    return stat == "" or stat.startswith("Z")

def _impl(ctx):
    child = ctx.std.process.command("sh").args(["-c", """sleep 30 & echo $! > $1.tmp; mv $1.tmp $1""", "sh", "{path}"]).process_group(0).spawn()
    for _ in range(500):
        if child.try_wait(timeout_ms = 20) != None:
            break
    job = ctx.std.fs.read_to_string("{path}").strip()
    if _gone(ctx, job):
        return 2
    child.kill()
    for _ in range(100):
        if _gone(ctx, job):
            return 0
        ctx.std.process.command("sleep").args(["0.02"]).spawn().wait()
    return 1

t = task(implementation = _impl)
"#
        ))
        .run_task(0)
        .expect("run_task");
        // A job the kill missed is still ours to clean up.
        if result != Some(0)
            && let Ok(job) = std::fs::read_to_string(dir.path().join("job"))
        {
            if let Ok(job) = job.trim().parse::<i32>() {
                let _ = nix::sys::signal::kill(
                    nix::unistd::Pid::from_raw(job),
                    nix::sys::signal::Signal::SIGKILL,
                );
            }
        }
        assert_eq!(result, Some(0));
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

    /// `run_with_terminal()` refuses a command with `bridge()`,
    /// `process_group(...)` or a `"piped"` stream before anything runs,
    /// terminal or not, saying why; a pipe set back to another value is
    /// none.
    #[cfg(unix)]
    #[test]
    fn run_with_terminal_refuses_a_bridge_a_process_group_or_a_pipe() {
        for (chain, says) in [
            (".process_group(0)", "cannot take `process_group(...)`"),
            (".bridge(80, 24)", "takes no `bridge()`"),
            (".stdin(\"piped\")", "cannot take a piped stdin"),
            (".stdout(\"piped\")", "cannot take a piped stdout"),
            (".stderr(\"piped\")", "cannot take a piped stderr"),
            (
                ".stdout(\"piped\").stdout(\"null\").stderr(\"piped\")",
                "cannot take a piped stderr",
            ),
        ] {
            let result = crate::test::eval(&format!(
                r#"
def _impl(ctx):
    ctx.std.process.command("true"){chain}.run_with_terminal()
    return 0

t = task(implementation = _impl)
"#
            ))
            .run_task(0);
            let err = format!("{:#}", result.expect_err("refused"));
            assert!(err.contains("`run_with_terminal()`"), "{err}");
            assert!(err.contains(says), "{err}");
        }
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
    offer, _, rest = got.partition("\n")
    offer = json.decode(offer)
    want = {"pid": ctx.std.process.id(), "fd": 3, "cols": 120, "rows": 40, "dir": dir}
    if offer != want or rest != "on-3\n":
        fail("got %r, want %r and on-3" % (got, want))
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

    /// A task spawning many more commands with files of their own than the
    /// process may hold descriptors open runs them all: 300 commands, each
    /// with its own stdout and stderr files and all kept alive in a list,
    /// under a limit of 256 descriptors (macOS's default), in a process of
    /// its own so the rest of the suite keeps its limit.
    #[cfg(unix)]
    #[test]
    fn many_commands_with_files_keep_no_descriptor_each() {
        crate::assert_passes_in_own_process!();
        let mut limit = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: plain syscalls on a local struct.
        unsafe {
            assert_eq!(libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit), 0);
            limit.rlim_cur = limit.rlim_cur.min(256);
            assert_eq!(libc::setrlimit(libc::RLIMIT_NOFILE, &limit), 0);
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().display();
        let result = crate::test::eval(&format!(
            r#"
def _impl(ctx):
    commands = []
    for i in range(300):
        cmd = ctx.std.process.command("sh").args(["-c", "echo out $1; echo err $1 >&2", "sh", str(i)]) \
            .stdout(ctx.std.fs.create("{path}/%d.out" % i)).stderr(ctx.std.fs.create("{path}/%d.err" % i))
        if not cmd.spawn().wait().success:
            return 1
        commands.append(cmd)
    return 0

t = task(implementation = _impl)
"#
        ))
        .run_task(0);
        assert_eq!(result.expect("run_task"), Some(0));
        for i in 0..300 {
            let read = |ext| std::fs::read_to_string(dir.path().join(format!("{i}.{ext}")));
            assert_eq!(read("out").unwrap(), format!("out {i}\n"));
            assert_eq!(read("err").unwrap(), format!("err {i}\n"));
        }
    }

    /// The command's handle on a file closed at the spawn, the child still
    /// writes all its output there, begun after the spawn and outlasting it.
    #[test]
    fn a_child_writes_all_its_output_to_its_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().display();
        let result = crate::test::eval(&format!(
            r#"
def _impl(ctx):
    cmd = ctx.std.process.command("sh").args(["-c", "sleep 0.2; seq 1 20000; seq 1 10000 >&2"]) \
        .stdout(ctx.std.fs.create("{path}/out")).stderr(ctx.std.fs.create("{path}/err"))
    child = cmd.spawn()
    return 0 if child.wait().success else 1

t = task(implementation = _impl)
"#
        ))
        .run_task(0);
        assert_eq!(result.expect("run_task"), Some(0));
        let seq = |n: u32| (1..=n).map(|i| format!("{i}\n")).collect::<String>();
        let read = |name| std::fs::read_to_string(dir.path().join(name)).unwrap();
        assert_eq!(read("out"), seq(20000));
        assert_eq!(read("err"), seq(10000));
    }

    /// A file is one child's: spawning the command again fails, naming the
    /// spent streams, until each is set again, to a new file or another
    /// value.
    #[test]
    fn a_file_is_the_next_childs_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().display();
        let result = crate::test::eval(&format!(
            r#"
def _impl(ctx):
    cmd = ctx.std.process.command("sh").args(["-c", "echo out; echo err >&2"]) \
        .stdout(ctx.std.fs.create("{path}/out1")).stderr(ctx.std.fs.create("{path}/err1"))
    cmd.spawn().wait()
    both, _ = catch(cmd.spawn)
    cmd.stdout(ctx.std.fs.create("{path}/out2"))
    one, _ = catch(cmd.spawn)
    if not both or not one:
        return 1
    if "its stdout and stderr files went to the child it spawned before" not in both.message:
        return 2
    if "its stderr file went to the child it spawned before; give stderr a new file" not in one.message:
        return 3
    if not cmd.stderr("null").spawn().wait().success:
        return 4
    return 0

t = task(implementation = _impl)
"#
        ))
        .run_task(0);
        assert_eq!(result.expect("run_task"), Some(0));
        let read = |name| std::fs::read_to_string(dir.path().join(name)).unwrap();
        assert_eq!(read("out1"), "out\n");
        assert_eq!(read("err1"), "err\n");
        assert_eq!(read("out2"), "out\n");
    }

    /// `run_with_terminal()` refuses a command whose file went to a child
    /// before, as a spawn does, before it looks for a terminal.
    #[cfg(unix)]
    #[test]
    fn run_with_terminal_refuses_a_spent_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().display();
        let result = crate::test::eval(&format!(
            r#"
def _impl(ctx):
    cmd = ctx.std.process.command("true").stdout(ctx.std.fs.create("{path}/out"))
    cmd.spawn().wait()
    err, _ = catch(cmd.run_with_terminal)
    if not err:
        return 1
    if "its stdout file went to the child it spawned before" not in err.message:
        return 2
    return 0

t = task(implementation = _impl)
"#
        ))
        .run_task(0);
        assert_eq!(result.expect("run_task"), Some(0));
    }

    /// Any stream holding a file is closed at the spawn, stdin too: the
    /// read end of a pipe given as stdin, once the child is gone, leaves its
    /// writer nothing to write to.
    #[cfg(unix)]
    #[test]
    fn a_stdin_file_is_closed_at_the_spawn() {
        let (read, mut write) = std::io::pipe().unwrap();
        let cmd = Command::from_std(process::Command::new("true"));
        cmd.choose(Stream::Stdin, Stdio::from(read), Given::File);
        let child = cmd.try_spawn(&Signals::new(), NoneOr::None).unwrap();
        let mut inner = child.inner.borrow_mut().take().unwrap();
        assert!(inner.wait().unwrap().success());
        let err = std::io::Write::write_all(&mut write, b"x").expect_err("no reader left");
        assert_eq!(err.kind(), std::io::ErrorKind::BrokenPipe);
    }

    /// A spawn that fails leaves the command its files: one that succeeds
    /// after it writes to them.
    #[cfg(unix)]
    #[test]
    fn a_failed_spawn_keeps_its_files_for_the_next() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().display();
        let result = crate::test::eval(&format!(
            r#"
def _impl(ctx):
    cmd = ctx.std.process.command("{path}/prog").stdout(ctx.std.fs.create("{path}/out"))
    err, _ = catch(cmd.spawn)
    if not err:
        return 1
    ctx.std.process.command("sh").args(["-c", "printf '#!/bin/sh\\necho ran\\n' > $1 && chmod +x $1", "sh", "{path}/prog"]).spawn().wait()
    return 0 if cmd.spawn().wait().success else 2

t = task(implementation = _impl)
"#
        ))
        .run_task(0);
        assert_eq!(result.expect("run_task"), Some(0));
        let got = std::fs::read_to_string(dir.path().join("out")).unwrap();
        assert_eq!(got, "ran\n");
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
        let cmd = Command::from_std(process::Command::new("/usr/bin/curl"));
        cmd.inner
            .borrow_mut()
            .args(["--user", "me:s3cret", "https://example.com"]);
        assert_eq!(cmd.summary(), "curl");
    }

    /// The colour variables a failed exec set are put back as they were: a
    /// value, one taken out by a spawn without colour, or none.
    #[test]
    fn colour_entries_are_restored_as_they_were() {
        for earlier in [None, Some(true), Some(false)] {
            let mut cmd = process::Command::new("sh");
            let mut added = vec![];
            if let Some(colour) = earlier {
                set_colour(&mut cmd, &mut added, true);
                set_colour(&mut cmd, &mut added, colour);
            }
            let before = colour_entries(&cmd);
            set_colour(&mut cmd, &mut added, true);
            restore_colour(&mut cmd, &before);
            let after = colour_entries(&cmd);
            if earlier.is_none() {
                assert!(
                    after
                        .iter()
                        .all(|e| matches!(e, ColourEntry::Unset | ColourEntry::Removed)),
                    "{after:?}"
                );
            } else {
                assert_eq!(after, before, "{earlier:?}");
            }
        }
    }

    /// A run's exec that fails to start, told to colour, leaves a command
    /// whose colour a spawn without colour took out as it was: its
    /// environment's colour entries, and a spawn after it running as one
    /// of a command never exec'd.
    #[cfg(unix)]
    #[test]
    fn a_failed_hand_over_leaves_the_command_as_it_was() {
        let _one = crate::test::hand_over_lock();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let _entered = rt.enter();
        let dir = tempfile::tempdir().unwrap();
        let make = |name: &str| {
            let cmd = Command::from_std(process::Command::new("sh"));
            let out = dir.path().join(name);
            cmd.inner.borrow_mut().args([
                "-c",
                &format!(
                    "echo \"${{FORCE_COLOR:-unset}} ${{CLICOLOR_FORCE:-unset}}\" > '{}'",
                    out.display()
                ),
            ]);
            cmd
        };
        let once = |cmd: &Command| {
            cmd.inner.borrow_mut().current_dir(dir.path());
            let child = cmd.try_spawn(&Signals::new(), NoneOr::None).unwrap();
            child.wait(None).unwrap();
        };
        let (fresh, failed) = (make("fresh"), make("failed"));
        // A coloured spawn, then one without: the colour taken out.
        for colour in [true, false] {
            set_colour(
                &mut failed.inner.borrow_mut(),
                &mut failed.added_env.borrow_mut(),
                colour,
            );
        }
        let before = colour_entries(&failed.inner.borrow());
        assert_eq!(before, vec![ColourEntry::Removed; 2]);
        failed
            .inner
            .borrow_mut()
            .current_dir("/nonexistent/dir___axl_test");
        let err = failed
            .hand_over_bridged(true, || panic!("started"))
            .to_string();
        assert!(err.contains("failed to exec"), "{err}");
        assert_eq!(colour_entries(&failed.inner.borrow()), before);
        once(&failed);
        once(&fresh);
        let read = |name: &str| std::fs::read_to_string(dir.path().join(name)).unwrap();
        assert_eq!(read("failed"), read("fresh"));
    }

    #[test]
    fn spawn_error_excludes_sensitive_args() {
        let program = "/nonexistent/program___axl_test";
        let cmd = Command::from_std(process::Command::new(program));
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
        let cmd = Command::from_std(process::Command::new(program));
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

    /// A task's `exec()` of a program that is not there fails the task,
    /// saying which. Run in a process of its own.
    #[cfg(unix)]
    #[test]
    fn a_failed_exec_fails_the_task() {
        crate::assert_passes_in_own_process!();
        let err = crate::test::eval(
            r#"
def _impl(ctx):
    ctx.std.process.command("/nonexistent/program").exec()
    return 0

t = task(implementation = _impl)
"#,
        )
        .run_task(0)
        .expect_err("the exec fails");
        let err = format!("{err:#}");
        assert!(
            err.contains("failed to exec command /nonexistent/program"),
            "{err}"
        );
    }

    /// A failed `exec()` (no such program, in a directory that exists)
    /// leaves this process as it was: its working directory, which the
    /// exec changed to the command's before it ran the program, its signal
    /// dispositions and its mask. And nothing of itself on the command: a
    /// second attempt reuses the one closure rather than stacking another,
    /// and its signal reset is off again, so a program it spawns then keeps
    /// the signals this process ignores. SIGTSTP stands for them, told
    /// apart by a shell, which cannot trap a signal ignored when it starts;
    /// the program is found on the command's `PATH`, empty for the exec and
    /// holding a shell for the spawn. Run in a process of its own.
    #[cfg(unix)]
    #[test]
    fn a_failed_exec_leaves_the_process_as_it_was() {
        crate::assert_passes_in_own_process!();
        let tstp = || {
            // SAFETY: reading SIGTSTP's disposition into a zeroed value.
            unsafe {
                let mut old: libc::sigaction = std::mem::zeroed();
                libc::sigaction(libc::SIGTSTP, std::ptr::null(), &mut old);
                old.sa_sigaction
            }
        };
        let usr2_blocked = || {
            // SAFETY: reading this thread's mask into a zeroed set.
            unsafe {
                let mut mask: libc::sigset_t = std::mem::zeroed();
                libc::pthread_sigmask(libc::SIG_SETMASK, std::ptr::null(), &mut mask);
                libc::sigismember(&mask, libc::SIGUSR2) == 1
            }
        };
        // SAFETY: in this process of the test's own: SIGTSTP ignored and
        // SIGUSR2 blocked, for the exec to reset and put back.
        unsafe {
            libc::signal(libc::SIGTSTP, libc::SIG_IGN);
            let mut usr2: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut usr2);
            libc::sigaddset(&mut usr2, libc::SIGUSR2);
            libc::pthread_sigmask(libc::SIG_BLOCK, &usr2, std::ptr::null_mut());
        }
        let was = std::env::current_dir().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let (empty, bin) = (dir.path().join("empty"), dir.path().join("bin"));
        std::fs::create_dir(&empty).unwrap();
        std::fs::create_dir(&bin).unwrap();
        std::os::unix::fs::symlink("/bin/sh", bin.join("prog")).unwrap();
        let out = dir.path().join("out");
        let mut sh = process::Command::new("prog");
        sh.args([
            "-c",
            r#"trap 'echo trapped > "$1"' TSTP; kill -TSTP $$; echo ran >> "$1""#,
            "sh",
        ])
        .arg(&out)
        .env("PATH", &empty)
        .current_dir(dir.path());
        let cmd = Command::from_std(sh);
        for _ in 0..2 {
            let err = cmd.exec_replacing().to_string();
            assert!(err.contains("failed to exec"), "{err}");
            assert_eq!(std::env::current_dir().unwrap(), was);
            assert_eq!(tstp(), libc::SIG_IGN);
            assert!(usr2_blocked());
            assert!(!cmd.exec_reset.load(std::sync::atomic::Ordering::SeqCst));
            assert!(cmd.pre_exec_set.get());
        }
        cmd.inner.borrow_mut().env("PATH", &bin);
        let rt = tokio::runtime::Runtime::new().unwrap();
        let _entered = rt.enter();
        let child = cmd.try_spawn(&Signals::new(), NoneOr::None).unwrap();
        child.wait(None).unwrap();
        assert_eq!(
            std::fs::read_to_string(&out).unwrap_or_default(),
            "ran\n",
            "SIGTSTP still ignored"
        );
    }

    /// `exec()` refuses a command with a process group before anything, as
    /// one with a bridge: it runs in this process's place and group.
    #[cfg(unix)]
    #[test]
    fn exec_refuses_a_process_group() {
        let cmd = Command::from_std(process::Command::new("true"));
        cmd.process_group.set(Some(0));
        let err = cmd.exec_replacing().to_string();
        assert!(err.contains("process_group"), "{err}");
        assert!(!cmd.pre_exec_set.get(), "refused before anything");
    }

    /// A bridged child starts with SIGINT blocked, for it to unblock once
    /// it can take a stop: a SIGINT to it then is held, not its end. An
    /// unbridged one starts with it as this process has it.
    #[cfg(unix)]
    #[test]
    fn a_bridged_child_starts_with_sigint_blocked() {
        crate::test::default_sigint();
        let dir = tempfile::tempdir().unwrap();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let _entered = rt.enter();
        for bridged in [true, false] {
            let out = dir.path().join(format!("out-{bridged}"));
            let mut sh = process::Command::new("/bin/sh");
            sh.args(["-c", r#"kill -INT $$; echo survived > "$1""#, "sh"])
                .arg(&out)
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            let cmd = Command::from_std(sh);
            cmd.process_group.set(Some(0));
            cmd.chosen.set(StreamSet {
                stdin: false,
                stdout: true,
                stderr: true,
            });
            if bridged {
                cmd.bridge.set(Some((80, 24)));
            }
            let child = cmd.try_spawn(&Signals::new(), NoneOr::None).unwrap();
            child.wait(None).unwrap();
            if let Some(run_dir) = &child.bridge_dir {
                let _ = std::fs::remove_dir_all(run_dir);
            }
            assert_eq!(
                std::fs::read_to_string(&out).unwrap_or_default(),
                if bridged { "survived\n" } else { "" },
                "bridged: {bridged}"
            );
        }
    }

    #[test]
    fn describe_excludes_args_and_env_vars() {
        let cmd = Command::from_std(process::Command::new("program"));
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
