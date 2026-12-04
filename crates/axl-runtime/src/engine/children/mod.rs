//! Children the runtime spawns, bound to a cancellation token.
//!
//! Every `std.process.Command.spawn` and every bazel client goes through
//! [`bind`]: the child gets a token of its own, a `child()` of the one the
//! caller passed (`ctx.cancellation.root` by default), and one runtime task
//! that waits for that token and then runs the child's stop sequence. The
//! sequence is what cancellation means for that kind of process, and the
//! only thing the runtime decides:
//!
//! - a plain process: the usual unix escalation, each to its whole process
//!   group when it leads one: interrupt (SIGINT; a console break on Windows),
//!   then terminate (SIGTERM) after [`CHILD_GRACE`], then kill (SIGKILL)
//!   after another, each graceful signal followed by SIGCONT so a stopped
//!   process acts on it;
//! - a bazel client: bazel's own Ctrl+C sequence (see [`BAZEL_SIGINT_TICK`]),
//!   each signal to the client and every process below it, so the real
//!   client behind bazelisk or a wrapper script gets it too. Draining its
//!   build events afterwards is AXL's job.
//!
//! The waits here are the safe points for the default ending: each runs under
//! [`Signals::block`], so a wait on a child ends the task once the root is
//! cancelled. The children themselves are already stopping by then.
//!
//! A child that shares our process group already has a signal the terminal
//! delivered (`Origin::Terminal`); the sequences skip the signal it already
//! has rather than send it twice.
//!
//! No registry of PIDs exists. [`Signals`] keeps the stop states only so that
//! process exit can wait for sequences in flight and the backstop can kill
//! what is left.

use std::cell::RefCell;
use std::io::{self, Read};
use std::process::{Child, Command, ExitStatus, Output};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use tokio_util::sync::CancellationToken;

use crate::engine::cancellation::Signals;
use crate::eval::TaskExit;

use bazel::process::signal as os;
use bazel::process::signal::Target;

/// How long a signalled process gets to exit before the next rung: SIGINT,
/// then SIGTERM, then SIGKILL.
pub const CHILD_GRACE: Duration = Duration::from_millis(1500);

/// Bazel's own Ctrl+C sequence (https://bazel.build/run/cancellation): the
/// first SIGINT cancels the command gracefully, the second is still graceful,
/// the third makes the client kill its server and exit. The runtime replays
/// it with these timings: a tick between SIGINTs, a grace after the third
/// before a SIGKILL, and a beat after the kill for the kernel to settle.
///
/// On CI the sequence stops after the second SIGINT. Runners do not reap our
/// process tree, so the only thing that could hard-kill bazel mid-cleanup is
/// us, and a `KillServerProcess` or SIGKILL landing during sandbox setup
/// strands a sandbox tree that poisons the next command on the runner
/// (bazelbuild/bazel#23880). The graceful path lets `afterCommand` finish.
pub const BAZEL_SIGINT_TICK: Duration = Duration::from_millis(150);
pub const BAZEL_SIGINT_GRACE: Duration = Duration::from_secs(3);
pub const BAZEL_POST_KILL_GRACE: Duration = Duration::from_secs(1);

/// How long the stop sequence waits after its SIGKILL for the killed
/// processes to exit, so a wait on the group returns once they have released
/// what they held (a port), not the moment the signal is sent.
pub const POST_KILL_GRACE: Duration = Duration::from_secs(1);

/// How often a wait checks on its child.
const POLL: Duration = Duration::from_millis(25);

/// How often a group whose leader was reaped is checked for having emptied.
/// Its id may be reused only once it has, which takes a whole pid wrap, far
/// longer than this.
const EMPTIED_POLL: Duration = Duration::from_millis(100);

/// Which stop sequence a bound child gets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Process,
    Bazel,
}

/// The state a child's stop sequence reads and reports.
pub(crate) struct Stop {
    pid: u32,
    group: Option<i32>,
    kind: Kind,
    token: CancellationToken,
    signals: Arc<Signals>,
    /// The child was reaped by a wait, so its pid may be reused: never
    /// signal it again.
    exited: AtomicBool,
    /// The stop sequence ran to its end.
    finished: AtomicBool,
    /// A `try_wait` (or a wait) returned the child's exit, which every later
    /// `try_wait` returns too.
    reported: AtomicBool,
    /// The child was reaped and then read as gone: for good. A group's id
    /// may belong to an unrelated group from then on, so a later probe of it
    /// says nothing about this child. A child outside any group latches here
    /// on its reap.
    emptied: AtomicBool,
}

impl Stop {
    /// What the sequence signals: the group a child leads; else a bazel
    /// client and every process below it, so a wrapper script's own client
    /// gets the signal too (see [`Target::Tree`]); else the child alone.
    fn target(&self) -> Target {
        match (self.group, self.kind) {
            (Some(group), _) => Target::Group(group),
            (None, Kind::Bazel) => Target::Tree(self.pid),
            (None, Kind::Process) => Target::Pid(self.pid),
        }
    }

    pub(crate) fn exited(&self) -> bool {
        self.exited.load(Ordering::SeqCst)
    }

    /// Cancelled, still alive as far as we know, and not yet done stopping.
    pub(crate) fn stopping(&self) -> bool {
        self.token.is_cancelled() && !self.finished.load(Ordering::SeqCst) && !self.gone()
    }

    /// Still alive as far as we know: the whole group for a group leader.
    pub(crate) fn alive(&self) -> bool {
        !self.gone()
    }

    /// A group whose leader has exited, reaped or not, while its token was
    /// never cancelled. What it left running (a browser or clipboard daemon a
    /// detached opener started) is stopped through the token or not at all,
    /// never by the backstop. An opener nobody waited on long enough to reap
    /// counts: its exit, not its reap, is what leaves the rest behind.
    pub(crate) fn left_behind(&self) -> bool {
        self.group.is_some()
            && !self.token.is_cancelled()
            && (self.exited() || os::has_exited(self.pid))
    }

    pub(crate) fn is_bazel(&self) -> bool {
        self.kind == Kind::Bazel
    }

    /// The backstop's graceful rung for a child the cancel never reached (one
    /// spawned after the root was cancelled, which binds to a token of its
    /// own): a single SIGINT, sent from the caller because the process is
    /// about to exit and no runtime task would get to send it. A child whose
    /// stop sequence has begun already has its SIGINTs.
    pub(crate) fn interrupt_unless_stopping(&self) {
        if !self.token.is_cancelled() && !self.gone() {
            os::interrupt(self.target());
        }
    }

    /// The backstop's rung: kill outright, unless the child is already gone.
    pub(crate) fn kill(&self) {
        if !self.gone() {
            os::kill(self.target());
        }
    }

    /// The child has gone, as far as we can tell without reaping it. For a
    /// process group that means every member: a shell exits on SIGINT while
    /// the jobs it started with `&` ignore it, so the leader going is not
    /// the group going. How a group of zombies reads depends on the kernel:
    /// on Linux an unreaped zombie is still a member, so a leader nobody has
    /// waited on keeps the group present and the remaining rungs run,
    /// harmlessly; macOS refuses a signal to a group whose members are all
    /// zombies (EPERM), so it reads as gone.
    ///
    /// A group whose leader was reaped stays gone once it has read empty
    /// ([`Stop::emptied`]): its id is then free for reuse.
    fn gone(&self) -> bool {
        if self.emptied.load(Ordering::SeqCst) {
            return true;
        }
        let gone = match self.group {
            Some(group) => !os::is_running(Target::Group(group)),
            None => self.exited() || os::has_exited(self.pid),
        };
        if gone && self.exited() {
            self.emptied.store(true, Ordering::SeqCst);
        }
        gone
    }

    /// Resolves once a group whose leader was reaped has read empty, which
    /// latches it gone; the check every [`EMPTIED_POLL`] bounds how stale a
    /// later signal's view of the group can be. Never resolves for a child
    /// outside a group, which its reap alone marks gone.
    async fn emptied(&self) {
        if self.group.is_none() {
            return std::future::pending().await;
        }
        while !(self.exited() && self.gone()) {
            tokio::time::sleep(EMPTIED_POLL).await;
        }
    }

    /// Wait up to `grace` for the child to go, checking every [`POLL`].
    async fn linger(&self, grace: Duration) -> bool {
        let deadline = Instant::now() + grace;
        while Instant::now() < deadline {
            if self.gone() {
                return true;
            }
            tokio::time::sleep(POLL).await;
        }
        self.gone()
    }

    /// Whether a terminal already delivered the signal to this child: it
    /// shares our process group, and the signal came from the terminal.
    fn already_signalled(&self) -> bool {
        self.group.is_none() && self.signals.group_signalled()
    }

    /// What cancellation means for this child. Runs once, on its runtime
    /// task, after the token is cancelled.
    async fn run(&self) {
        if self.gone() {
            self.finished.store(true, Ordering::SeqCst);
            return;
        }
        match self.kind {
            Kind::Bazel => self.stop_bazel().await,
            Kind::Process => self.stop_process().await,
        }
        self.finished.store(true, Ordering::SeqCst);
    }

    /// Interrupt, terminate, kill, with [`CHILD_GRACE`] between each. A child
    /// the terminal already interrupted starts at the grace. For a group,
    /// each graceful signal is followed by SIGCONT, so a stopped member (one
    /// that read the terminal from outside the foreground group) acts on it
    /// rather than waiting out both graces for the kill. A child in the CLI's
    /// own group is not stopped that way, so it gets no SIGCONT. After the
    /// kill, up to [`POST_KILL_GRACE`] for the killed processes to exit.
    async fn stop_process(&self) {
        let target = self.target();
        let resume = || {
            if let Target::Group(_) = target {
                os::resume(target);
            }
        };
        if !self.already_signalled() {
            os::interrupt(target);
        }
        resume();
        if self.linger(CHILD_GRACE).await {
            return;
        }
        os::terminate(target);
        resume();
        if self.linger(CHILD_GRACE).await {
            return;
        }
        os::kill(target);
        self.linger(POST_KILL_GRACE).await;
    }

    /// Bazel's Ctrl+C sequence (see [`BAZEL_SIGINT_TICK`]). A terminal's
    /// SIGINT counts as the first rung.
    async fn stop_bazel(&self) {
        let target = self.target();
        let mut sent = if self.already_signalled() { 1 } else { 0 };
        while sent < 2 {
            if sent > 0 {
                tokio::time::sleep(BAZEL_SIGINT_TICK).await;
            }
            if self.gone() {
                return;
            }
            os::interrupt(target);
            sent += 1;
        }
        if self.signals.on_ci() {
            return;
        }
        tokio::time::sleep(BAZEL_SIGINT_TICK).await;
        if self.gone() {
            return;
        }
        os::interrupt(target);
        if self.linger(BAZEL_SIGINT_GRACE).await {
            return;
        }
        os::kill(target);
        tokio::time::sleep(BAZEL_POST_KILL_GRACE).await;
    }
}

/// A spawned child's binding: its own token, and the stop state behind it.
/// Held by the `std.process.Child` / `bazel.Build` value that owns the child.
pub struct Bound {
    token: CancellationToken,
    stop: Arc<Stop>,
}

impl std::fmt::Debug for Bound {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Bound")
            .field("pid", &self.stop.pid)
            .field("group", &self.stop.group)
            .field("kind", &self.stop.kind)
            .field("cancelled", &self.token.is_cancelled())
            .field("exited", &self.stop.exited())
            .finish()
    }
}

impl Bound {
    /// The child's token, `handle.cancellation` in AXL.
    pub fn token(&self) -> &CancellationToken {
        &self.token
    }

    /// What a signal sent now is aimed at: the group the child leads; else a
    /// bazel client and every process below it; else the child.
    pub fn target(&self) -> Target {
        self.stop.target()
    }

    /// The run's cancellation state this child belongs to.
    pub fn signals(&self) -> &Arc<Signals> {
        &self.stop.signals
    }

    /// Whether the child has been reaped. Its pid may belong to someone else
    /// from then on, so nothing may be sent to it.
    pub fn exited(&self) -> bool {
        self.stop.exited()
    }

    /// What a signal sent now may go to: [`Bound::target`] until the child
    /// is reaped; after that only a process group it led or joined, until
    /// that group is first seen empty (a pid is not reused while a group of
    /// that id exists, but may be after). `None` when nothing is left to
    /// signal.
    pub fn live_target(&self) -> Option<Target> {
        let target = self.target();
        if !self.exited() {
            return Some(target);
        }
        match target {
            Target::Group(_) if self.stop.alive() => Some(target),
            _ => None,
        }
    }

    /// Whether a `try_wait` or a wait has returned the child's exit.
    pub fn reported(&self) -> bool {
        self.stop.reported.load(Ordering::SeqCst)
    }

    fn report(&self) {
        self.stop.reported.store(true, Ordering::SeqCst);
    }

    /// The process group this child was spawned into (one it leads with
    /// `process_group(0)`, or one it joined) is still being stopped: its
    /// token was cancelled, and members remain that the stop sequence has
    /// not finished with.
    fn group_stopping(&self) -> bool {
        self.stop.group.is_some() && self.stop.stopping()
    }

    /// The child has been reaped. Its pid may be reused from here, so nothing
    /// is sent to it alone again; a group it led is still stopped as a whole
    /// until it has emptied.
    pub fn mark_exited(&self) {
        self.stop.exited.store(true, Ordering::SeqCst);
        if self.stop.gone() {
            self.stop.signals.forget(&self.stop);
        }
    }
}

/// Bind a just-spawned child to `parent`: a `child()` token of its own and
/// the runtime task that stops it when that token is cancelled. `group` is
/// the process group the child leads, when it was spawned into one.
pub fn bind(
    signals: &Arc<Signals>,
    parent: &CancellationToken,
    pid: u32,
    group: Option<i32>,
    kind: Kind,
) -> Bound {
    let token = parent.child_token();
    let stop = Arc::new(Stop {
        pid,
        group,
        kind,
        token: token.clone(),
        signals: signals.clone(),
        exited: AtomicBool::new(false),
        finished: AtomicBool::new(false),
        reported: AtomicBool::new(false),
        emptied: AtomicBool::new(false),
    });
    signals.track(stop.clone());
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        let waiting = stop.clone();
        // The binding stays tracked after its sequence: a bazel client the
        // ladder left running on CI, or anything that ignored the kill, must
        // still be found by the backstop. Only its being gone lets go of it:
        // a reap, or for a group the reaped leader's group emptying, which
        // this task watches for until the token is cancelled.
        handle.spawn(async move {
            tokio::select! {
                _ = waiting.token.cancelled() => waiting.run().await,
                _ = waiting.emptied() => {}
            }
            if waiting.gone() {
                waiting.signals.forget(&waiting);
            }
        });
    }
    Bound { token, stop }
}

/// Spawn `cmd` bound to `parent`: the runtime's spawn-time configuration,
/// then [`bind`]. `group` is the process group the child joins (`Some(0)`:
/// a new one it leads), else it stays in the CLI's. The child is put in
/// that group here, the same `group` its stop sequence signals, so the two
/// cannot disagree.
pub fn spawn(
    cmd: &mut Command,
    signals: &Arc<Signals>,
    parent: &CancellationToken,
    group: Option<i32>,
    kind: Kind,
) -> io::Result<(Child, Bound)> {
    os::creation_flags(cmd);
    #[cfg(unix)]
    if let Some(group) = group {
        use std::os::unix::process::CommandExt;
        cmd.process_group(group);
    }
    let child = cmd.spawn()?;
    // Windows has no process groups to join: the child is stopped alone.
    let group = if cfg!(unix) {
        group.map(|g| if g == 0 { child.id() as i32 } else { g })
    } else {
        None
    };
    let bound = bind(signals, parent, child.id(), group, kind);
    Ok((child, bound))
}

/// Spawn a bazel client bound to the root.
pub fn spawn_bazel(cmd: &mut Command, signals: &Arc<Signals>) -> io::Result<Spawned> {
    let (child, bound) = spawn(cmd, signals, signals.root(), None, Kind::Bazel)?;
    Ok(Spawned {
        child: RefCell::new(Some(child)),
        bound,
    })
}

/// A child spawned by the runtime for its own purposes (a `bazel info`, a
/// query): the handle and its binding, with the cancellation-aware waits.
pub struct Spawned {
    child: RefCell<Option<Child>>,
    bound: Bound,
}

impl Spawned {
    pub fn wait(&self) -> io::Result<ExitStatus> {
        wait(&self.child, &self.bound, None)?
            .ok_or_else(|| io::Error::other("wait without a timeout returned nothing"))
    }

    pub fn wait_with_output(self) -> io::Result<Output> {
        let child = self
            .child
            .take()
            .ok_or_else(|| io::Error::other("child is no longer active"))?;
        wait_with_output(child, &self.bound)
    }
}

pub use bazel::fanout::{Recv, RecvSlice, Slice};

/// Receive from `recv`, checking the root token every poll, for at most
/// `tick` when given. For iterators, which cannot raise: on `Cancelled` they
/// end, and the loop's next call raises the task's exit.
pub fn recv_cancellable<T>(
    signals: &Signals,
    recv: &impl RecvSlice<T>,
    tick: Option<Duration>,
) -> Recv<T> {
    bazel::fanout::recv_cancellable(|| signals.should_unwind(), recv, tick)
}

/// The exit a cancelled wait reports, as the `io::Error` the std-shaped
/// helpers return. `TaskExit::from_anyhow` looks inside an `io::Error` for it.
fn cancelled(exit: TaskExit) -> io::Error {
    io::Error::other(exit)
}

/// Wait for a child to exit, polling `poll` so the wait is a safe point:
/// once the root is cancelled it returns the task's exit instead. With a
/// `timeout`, `Ok(None)` when it passes first. Reaping marks the binding
/// exited. `poll` is the child's `try_wait`, however the caller stores it.
///
/// A group leader whose token was cancelled is waited for as its group: the
/// wait reports the leader's exit only once every member has gone or its
/// stop sequence has ended, not when the leader alone exits. A shell leader
/// exits on the first SIGINT while a job it started with `&` ignores it,
/// and a restart must not start the next process while that job still
/// holds a port. A timeout that passes first is `Ok(None)` even when the
/// leader is already reaped, so a caller waiting in slices sees the same.
pub fn wait_with(
    bound: &Bound,
    timeout: Option<Duration>,
    mut poll: impl FnMut() -> io::Result<Option<ExitStatus>>,
) -> io::Result<Option<ExitStatus>> {
    let deadline = timeout.map(|t| Instant::now() + t);
    let status = bound
        .signals()
        .block(async {
            let mut reaped = None;
            loop {
                if reaped.is_none() {
                    reaped = poll()?;
                    if reaped.is_some() {
                        bound.mark_exited();
                    }
                }
                if reaped.is_some() && !bound.group_stopping() {
                    bound.report();
                    return Ok::<_, io::Error>(reaped);
                }
                if deadline.is_some_and(|d| Instant::now() >= d) {
                    return Ok(None);
                }
                tokio::time::sleep(POLL).await;
            }
        })
        .map_err(cancelled)??;
    Ok(status)
}

/// [`wait_with`] over a `std.process.Child`'s slot. Like `Child::wait`, the
/// child's stdin is closed first so it cannot block on us.
pub fn wait(
    cell: &RefCell<Option<Child>>,
    bound: &Bound,
    timeout: Option<Duration>,
) -> io::Result<Option<ExitStatus>> {
    {
        let mut guard = cell.borrow_mut();
        let child = guard
            .as_mut()
            .ok_or_else(|| io::Error::other("child is no longer active"))?;
        drop(child.stdin.take());
    }
    wait_with(bound, timeout, || {
        let mut guard = cell.borrow_mut();
        let child = guard
            .as_mut()
            .ok_or_else(|| io::Error::other("child is no longer active"))?;
        child.try_wait()
    })
}

/// `Child::try_wait`, marking the binding exited when the child is reaped.
/// Like [`wait_with`], a cancelled group leader reads as running until its
/// group has gone; `Child::try_wait` keeps the status for the next call. An
/// exit once returned stays returned: a leader that exited on its own and
/// was reported is not reported running again when a later cancellation
/// starts stopping the processes it left in its group. (A wait still waits
/// for that stop to end.)
pub fn try_wait(child: &mut Child, bound: &Bound) -> io::Result<Option<ExitStatus>> {
    let status = child.try_wait()?;
    if status.is_some() {
        bound.mark_exited();
        if !bound.reported() && bound.group_stopping() {
            return Ok(None);
        }
        bound.report();
    }
    Ok(status)
}

/// `Child::wait_with_output` as a safe point: the pipes drain on threads of
/// their own while the exit is polled under [`Signals::block`].
pub fn wait_with_output(mut child: Child, bound: &Bound) -> io::Result<Output> {
    drop(child.stdin.take());
    let stdout = child.stdout.take().map(drain_on_thread);
    let stderr = child.stderr.take().map(drain_on_thread);
    let cell = RefCell::new(Some(child));
    let status = wait(&cell, bound, None)?
        .ok_or_else(|| io::Error::other("wait without a timeout returned nothing"))?;
    Ok(Output {
        status,
        stdout: join_drained(stdout)?,
        stderr: join_drained(stderr)?,
    })
}

/// [`wait_with_output`], calling `between` each `every` while the child runs.
pub fn wait_with_output_while(
    mut child: Child,
    bound: &Bound,
    every: Duration,
    mut between: impl FnMut(),
) -> io::Result<Output> {
    drop(child.stdin.take());
    let stdout = child.stdout.take().map(drain_on_thread);
    let stderr = child.stderr.take().map(drain_on_thread);
    let cell = RefCell::new(Some(child));
    let status = loop {
        if let Some(status) = wait(&cell, bound, Some(every))? {
            break status;
        }
        between();
    };
    Ok(Output {
        status,
        stdout: join_drained(stdout)?,
        stderr: join_drained(stderr)?,
    })
}

fn drain_on_thread<R: Read + Send + 'static>(
    mut reader: R,
) -> std::thread::JoinHandle<io::Result<Vec<u8>>> {
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        reader.read_to_end(&mut bytes)?;
        Ok(bytes)
    })
}

fn join_drained(
    handle: Option<std::thread::JoinHandle<io::Result<Vec<u8>>>>,
) -> io::Result<Vec<u8>> {
    match handle {
        Some(handle) => handle
            .join()
            .map_err(|_| io::Error::other("output reader thread panicked"))?,
        None => Ok(Vec::new()),
    }
}

#[cfg(all(test, unix))]
pub(crate) mod tests {
    use super::*;
    use crate::engine::cancellation::{Kind as SignalKind, Origin};
    use std::path::Path;
    use std::process::Stdio;

    fn sleeper(group: bool) -> Command {
        use std::os::unix::process::CommandExt;
        let mut cmd = Command::new("sleep");
        cmd.arg("30")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if group {
            cmd.process_group(0);
        }
        cmd
    }

    /// Run `f` on a runtime with a fresh `Signals`, off CI.
    fn with_runtime<R>(f: impl FnOnce(Arc<Signals>) -> R) -> R {
        with_runtime_on(false, f)
    }

    fn with_runtime_on<R>(on_ci: bool, f: impl FnOnce(Arc<Signals>) -> R) -> R {
        crate::test::default_sigint();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let _g = rt.enter();
        f(Signals::with_ci(on_ci))
    }

    #[test]
    fn cancelling_the_token_interrupts_the_child() {
        with_runtime(|signals| {
            let token = CancellationToken::new();
            let (child, bound) =
                spawn(&mut sleeper(false), &signals, &token, None, Kind::Process).unwrap();
            let cell = RefCell::new(Some(child));
            token.cancel();
            let status = wait(&cell, &bound, Some(Duration::from_secs(5)))
                .unwrap()
                .expect("child exits after the interrupt");
            use std::os::unix::process::ExitStatusExt;
            assert_eq!(
                status.signal(),
                Some(nix::sys::signal::Signal::SIGINT as i32)
            );
            assert!(!bound.stop.stopping());
        });
    }

    #[test]
    fn a_child_ignoring_interrupt_and_terminate_is_killed_after_the_graces() {
        with_runtime(|signals| {
            let token = CancellationToken::new();
            let mut cmd = Command::new("sh");
            cmd.args(["-c", "trap '' INT TERM; exec sleep 30"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            let (child, bound) = spawn(&mut cmd, &signals, &token, None, Kind::Process).unwrap();
            let cell = RefCell::new(Some(child));
            std::thread::sleep(Duration::from_millis(200));
            let started = Instant::now();
            token.cancel();
            let status = wait(
                &cell,
                &bound,
                Some(CHILD_GRACE * 2 + Duration::from_secs(5)),
            )
            .unwrap()
            .expect("child is killed after the graces");
            use std::os::unix::process::ExitStatusExt;
            assert_eq!(
                status.signal(),
                Some(nix::sys::signal::Signal::SIGKILL as i32)
            );
            assert!(started.elapsed() >= CHILD_GRACE * 2);
        });
    }

    /// A shell leading its own group (`Some(0)`) that starts `sleep 30` with
    /// `&`, then runs `then` (`wait` for the job, or `exit`), and the job's
    /// pid once the shell has written it. A non-interactive shell's `&` job
    /// ignores SIGINT.
    fn spawn_shell_with_job(
        signals: &Arc<Signals>,
        token: &CancellationToken,
        dir: &std::path::Path,
        then: &str,
    ) -> (RefCell<Option<Child>>, Bound, u32) {
        let pid_file = dir.join("job.pid");
        let mut cmd = Command::new("sh");
        cmd.arg("-c")
            .arg(format!(
                "sleep 30 & echo $! > \"$PID_FILE.tmp\"; mv \"$PID_FILE.tmp\" \"$PID_FILE\"; {then}"
            ))
            .env("PID_FILE", &pid_file)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let (child, bound) = spawn(&mut cmd, signals, token, Some(0), Kind::Process).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while !pid_file.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        let job: u32 = std::fs::read_to_string(&pid_file)
            .expect("job pid file")
            .trim()
            .parse()
            .unwrap();
        (RefCell::new(Some(child)), bound, job)
    }

    /// Whether `pid` is a live process. A zombie is not: the job outlives its
    /// shell, so once killed it waits for launchd or init to reap it, and
    /// `kill(pid, 0)` finds it until then. `ps` only rules a process out by
    /// naming it a zombie; its silence leaves `kill(pid, 0)`'s answer.
    fn live(pid: u32) -> bool {
        if !os::is_running(Target::Pid(pid)) {
            return false;
        }
        let out = Command::new("ps")
            .args(["-o", "stat=", "-p", &pid.to_string()])
            .stderr(Stdio::null())
            .output()
            .unwrap();
        !String::from_utf8_lossy(&out.stdout).trim().starts_with('Z')
    }

    /// The job is gone, or within half a second: on macOS a group can read
    /// as gone while a member is still exiting, so a wait on it can end while
    /// `kill(pid, 0)` still finds the job, until its exit completes a moment
    /// later. A stall could let the stop's SIGTERM land within that half
    /// second, so a premature wait is caught by [`assert_outlasted_sigint`],
    /// not here. One still live is killed so a failing test leaves nothing
    /// behind.
    fn assert_job_gone(job: u32, message: &str) {
        let deadline = Instant::now() + Duration::from_millis(500);
        let mut alive = live(job);
        while alive && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
            alive = live(job);
        }
        if alive {
            os::kill(Target::Pid(job));
        }
        assert!(!alive, "{message}");
    }

    /// The wait on a group whose job ignores SIGINT returned no sooner than
    /// the SIGTERM rung, [`CHILD_GRACE`] after the cancel: only that rung can
    /// end the job.
    fn assert_outlasted_sigint(cancelled: Instant, job: u32, message: &str) {
        let elapsed = cancelled.elapsed();
        if elapsed < CHILD_GRACE && live(job) {
            os::kill(Target::Pid(job));
        }
        assert!(
            elapsed >= CHILD_GRACE,
            "{message} ({elapsed:?} after the cancel)"
        );
    }

    /// A cancelled group leader's wait returns only once its whole group has
    /// gone: a shell leader exits on the first SIGINT, while the job it
    /// started with `&` ignores SIGINT and lives until the SIGTERM rung. A
    /// restart waiting on the leader alone would start the next process
    /// while that job still held its port.
    #[test]
    fn a_cancelled_group_leaders_wait_outlasts_its_group() {
        with_runtime(|signals| {
            let dir = tempfile::tempdir().unwrap();
            let token = CancellationToken::new();
            let (cell, bound, job) = spawn_shell_with_job(&signals, &token, dir.path(), "wait");
            assert!(live(job), "the job runs before the cancel");
            let cancelled = Instant::now();
            token.cancel();
            wait(&cell, &bound, Some(Duration::from_secs(10)))
                .unwrap()
                .expect("leader exits");
            assert_outlasted_sigint(cancelled, job, "the wait returned while the job still ran");
            assert_job_gone(job, "the wait returned while the job still ran");
        });
    }

    /// The same, waited for in timed slices as a wait with idle hooks does:
    /// no slice reports the leader's exit while the job still runs.
    #[test]
    fn a_cancelled_group_leaders_timed_waits_outlast_its_group() {
        with_runtime(|signals| {
            let dir = tempfile::tempdir().unwrap();
            let token = CancellationToken::new();
            let (cell, bound, job) = spawn_shell_with_job(&signals, &token, dir.path(), "wait");
            assert!(live(job), "the job runs before the cancel");
            let cancelled = Instant::now();
            token.cancel();
            let deadline = Instant::now() + Duration::from_secs(10);
            let mut status = None;
            while status.is_none() && Instant::now() < deadline {
                status = wait(&cell, &bound, Some(Duration::from_millis(100))).unwrap();
            }
            assert!(status.is_some(), "leader exits");
            assert_outlasted_sigint(
                cancelled,
                job,
                "a timed wait returned while the job still ran",
            );
            assert_job_gone(job, "a timed wait returned while the job still ran");
        });
    }

    /// A leader that exits on its own, its exit returned by `try_wait`, stays
    /// exited when a later cancellation starts stopping the job it left in
    /// its group; a wait after the cancellation still lasts until the job is
    /// gone.
    #[test]
    fn a_reported_exit_stays_reported_when_its_group_is_cancelled_later() {
        with_runtime(|signals| {
            let dir = tempfile::tempdir().unwrap();
            let token = CancellationToken::new();
            let (cell, bound, job) = spawn_shell_with_job(&signals, &token, dir.path(), "exit 0");
            let poll = || try_wait(cell.borrow_mut().as_mut().unwrap(), &bound).unwrap();
            let deadline = Instant::now() + Duration::from_secs(10);
            let mut status = poll();
            while status.is_none() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
                status = poll();
            }
            assert!(status.is_some(), "the leader exits on its own");
            assert!(live(job), "the job outlives its leader");
            let cancelled = Instant::now();
            token.cancel();
            let again = poll();
            if again.is_none() {
                os::kill(Target::Pid(job));
            }
            assert_eq!(again, status, "a reported exit stays reported");
            wait(&cell, &bound, Some(Duration::from_secs(10)))
                .unwrap()
                .expect("the leader's exit");
            assert_outlasted_sigint(cancelled, job, "the wait returned while the job still ran");
            assert_job_gone(job, "the wait returned while the job still ran");
        });
    }

    /// After its leader is reaped a group is still signalled while it has
    /// members, and no longer once it has none.
    #[test]
    fn a_reaped_leaders_group_is_signalled_while_it_has_members() {
        with_runtime(|signals| {
            let dir = tempfile::tempdir().unwrap();
            let token = CancellationToken::new();
            let (cell, bound, job) = spawn_shell_with_job(&signals, &token, dir.path(), "exit 0");
            let deadline = Instant::now() + Duration::from_secs(10);
            while try_wait(cell.borrow_mut().as_mut().unwrap(), &bound)
                .unwrap()
                .is_none()
                && Instant::now() < deadline
            {
                std::thread::sleep(Duration::from_millis(10));
            }
            assert!(bound.exited());
            let target = bound.live_target();
            if target.is_none() {
                os::kill(Target::Pid(job));
            }
            assert!(matches!(target, Some(Target::Group(_))), "{target:?}");
            os::kill(target.unwrap());
            let deadline = Instant::now() + Duration::from_secs(5);
            while bound.live_target().is_some() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            assert_job_gone(job, "the kill reached the job");
            assert_eq!(bound.live_target(), None);
            assert!(bound.stop.emptied.load(Ordering::SeqCst), "gone for good");
            // The tracker and the runtime task let go of it once emptied.
            let deadline = Instant::now() + Duration::from_secs(5);
            while Arc::strong_count(&bound.stop) > 1 && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            assert_eq!(Arc::strong_count(&bound.stop), 1);
        });
    }

    /// A group whose leader exited on a token nothing cancelled (a detached
    /// opener) keeps what it left running, whether or not the leader was
    /// reaped: the backstop does not kill it, nor does it hold the run's
    /// exit.
    #[test]
    fn the_backstop_spares_what_an_exited_leader_left_on_an_uncancelled_token() {
        with_runtime(|signals| {
            for reaped in [true, false] {
                let dir = tempfile::tempdir().unwrap();
                let token = CancellationToken::new();
                let (cell, bound, job) =
                    spawn_shell_with_job(&signals, &token, dir.path(), "exit 0");
                let leader = cell.borrow().as_ref().unwrap().id();
                let exited = || {
                    if reaped {
                        try_wait(cell.borrow_mut().as_mut().unwrap(), &bound)
                            .unwrap()
                            .is_some()
                    } else {
                        os::has_exited(leader)
                    }
                };
                let deadline = Instant::now() + Duration::from_secs(10);
                while !exited() && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(10));
                }
                assert_eq!(bound.exited(), reaped);
                let killed = signals.kill_all(false);
                let spared = live(job);
                let live_children = signals.has_live_children();
                if spared {
                    os::kill(Target::Pid(job));
                }
                // The unreaped leader is reaped once its job is gone.
                let _ = try_wait(cell.borrow_mut().as_mut().unwrap(), &bound);
                assert_eq!(killed, 0, "reaped: {reaped}");
                assert!(spared, "reaped: {reaped}: the job outlives the backstop");
                assert!(!live_children, "reaped: {reaped}");
            }
        });
    }

    /// A child bound as a group leader is put in that group by `spawn`
    /// itself, its command setting none, and cancelling stops its
    /// descendants with it.
    #[test]
    fn a_group_leader_takes_its_descendants_with_it() {
        with_runtime(|signals| {
            let dir = tempfile::tempdir().unwrap();
            let pid_file = dir.path().join("descendant.pid");
            let token = CancellationToken::new();
            let mut cmd = Command::new("sh");
            cmd.arg("-c")
                .arg("sleep 30 & echo $! > \"$PID_FILE.tmp\"; mv \"$PID_FILE.tmp\" \"$PID_FILE\"; wait")
                .env("PID_FILE", &pid_file)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            let (child, bound) = spawn(&mut cmd, &signals, &token, Some(0), Kind::Process).unwrap();
            assert_eq!(
                unsafe { libc::getpgid(child.id() as libc::pid_t) },
                child.id() as libc::pid_t,
                "the child leads its own group"
            );
            let deadline = Instant::now() + Duration::from_secs(10);
            while !pid_file.exists() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            // Renamed into place, so it is never read half written.
            let descendant: u32 = std::fs::read_to_string(&pid_file)
                .expect("descendant pid file")
                .trim()
                .parse()
                .unwrap();
            let cell = RefCell::new(Some(child));
            token.cancel();
            wait(&cell, &bound, Some(Duration::from_secs(5)))
                .unwrap()
                .expect("leader exits");
            let deadline = Instant::now() + Duration::from_secs(5);
            while os::is_running(Target::Pid(descendant)) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            assert!(
                !os::is_running(Target::Pid(descendant)),
                "descendant survived"
            );
        });
    }

    /// What each kind of child is signalled as: a bazel client as its tree.
    #[test]
    fn a_bazel_client_is_signalled_as_its_tree() {
        with_runtime(|signals| {
            let token = CancellationToken::new();
            for (kind, group, want) in [
                (Kind::Bazel, None, "tree"),
                (Kind::Process, None, "pid"),
                (Kind::Process, Some(0), "group"),
            ] {
                let mut cmd = Command::new("sleep");
                cmd.arg("5").stdin(Stdio::null());
                if group.is_some() {
                    use std::os::unix::process::CommandExt;
                    cmd.process_group(0);
                }
                let (mut child, bound) = spawn(&mut cmd, &signals, &token, group, kind).unwrap();
                let got = match bound.target() {
                    Target::Tree(pid) if pid == child.id() => "tree",
                    Target::Pid(pid) if pid == child.id() => "pid",
                    Target::Group(g) if g as u32 == child.id() => "group",
                    other => panic!("{kind:?}: {other:?}"),
                };
                assert_eq!(got, want, "{kind:?}");
                let _ = child.kill();
                let _ = child.wait();
                bound.mark_exited();
            }
        });
    }

    const CLIENT_COUNT: &str = "AXL_TEST_SIGINT_CLIENT_COUNT";
    const CLIENT_READY: &str = "AXL_TEST_SIGINT_CLIENT_READY";
    const CLIENT_EXIT_AT: &str = "AXL_TEST_SIGINT_CLIENT_EXIT_AT";

    /// A stand-in for a bazel client: this test binary running
    /// [`sigint_client_main`], directly or, with `wrapped`, behind a shell that
    /// runs it as its own child (`; true`, so the shell waits on it rather
    /// than exec it). It counts the SIGINTs it receives into `count`,
    /// creates `ready` once it counts, and exits 0 on the `exit_at`th.
    ///
    /// A signal handler counts every SIGINT. A shell `trap` does not: it
    /// folds the SIGINTs that arrive while the shell is busy into one, and
    /// one that lands just before a `wait` waits with it.
    pub(crate) fn sigint_client(
        wrapped: bool,
        count: &Path,
        ready: &Path,
        exit_at: u32,
    ) -> Command {
        let exe = std::env::current_exe().expect("the test binary");
        let args = [
            "--ignored",
            "--exact",
            "engine::children::tests::sigint_client_main",
            "--test-threads=1",
            "-q",
        ];
        let mut cmd = if wrapped {
            let mut cmd = Command::new("sh");
            cmd.args(["-c", "\"$@\"; true", "sh"]).arg(exe).args(args);
            cmd
        } else {
            let mut cmd = Command::new(exe);
            cmd.args(args);
            cmd
        };
        cmd.env(CLIENT_COUNT, count)
            .env(CLIENT_READY, ready)
            .env(CLIENT_EXIT_AT, exit_at.to_string())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        cmd
    }

    /// The body of [`sigint_client`]; nothing without its environment.
    #[test]
    #[ignore = "the stand-in bazel client the SIGINT tests spawn"]
    fn sigint_client_main() {
        use nix::sys::signal::{SaFlags, SigAction, SigHandler, SigSet, Signal, sigaction};
        use std::sync::atomic::AtomicU32;

        static RECEIVED: AtomicU32 = AtomicU32::new(0);
        extern "C" fn on_sigint(_: nix::libc::c_int) {
            RECEIVED.fetch_add(1, Ordering::SeqCst);
        }

        let (Some(count), Some(ready), Some(exit_at)) = (
            std::env::var_os(CLIENT_COUNT),
            std::env::var_os(CLIENT_READY),
            std::env::var(CLIENT_EXIT_AT)
                .ok()
                .and_then(|n| n.parse::<u32>().ok()),
        ) else {
            return;
        };
        let count = std::path::PathBuf::from(count);
        let action = SigAction::new(
            SigHandler::Handler(on_sigint),
            SaFlags::SA_RESTART,
            SigSet::empty(),
        );
        // SAFETY: the handler only bumps an atomic.
        unsafe { sigaction(Signal::SIGINT, &action) }.expect("install the SIGINT handler");
        std::fs::write(&ready, b"").expect("ready file");
        let mut seen = 0;
        let deadline = Instant::now() + Duration::from_secs(60);
        while Instant::now() < deadline {
            let received = RECEIVED.load(Ordering::SeqCst);
            if received != seen {
                seen = received;
                let tmp = count.with_extension("tmp");
                std::fs::write(&tmp, received.to_string()).expect("count file");
                std::fs::rename(&tmp, &count).expect("count file");
                if received >= exit_at {
                    std::process::exit(0);
                }
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        std::process::exit(1);
    }

    /// Bound to a token as a bazel client, a [`sigint_client`] that exits on
    /// its third SIGINT. Cancels the token once the client is ready and
    /// checks the ladder: three SIGINTs and an exit, or on CI two SIGINTs and
    /// a client left running. Returns the exit off CI. Every wait is bounded,
    /// and a tree still running at the end is killed.
    fn assert_ladder(on_ci: bool, wrapped: bool) -> Option<ExitStatus> {
        with_runtime_on(on_ci, |signals| {
            let dir = tempfile::tempdir().unwrap();
            let count = dir.path().join("count");
            let ready = dir.path().join("ready");
            let token = CancellationToken::new();
            let mut cmd = sigint_client(wrapped, &count, &ready, 3);
            let (child, bound) = spawn(&mut cmd, &signals, &token, None, Kind::Bazel).unwrap();
            let tree = bound.target();
            let cell = RefCell::new(Some(child));
            let sent = || -> u32 {
                std::fs::read_to_string(&count)
                    .ok()
                    .and_then(|s| s.trim().parse().ok())
                    .unwrap_or(0)
            };
            let cleanup = || {
                if !bound.exited() {
                    os::kill(tree);
                    let _ = wait(&cell, &bound, Some(Duration::from_secs(5)));
                }
            };
            let deadline = Instant::now() + Duration::from_secs(10);
            while !ready.exists() {
                if Instant::now() >= deadline {
                    cleanup();
                    panic!("the client never installed its SIGINT handler");
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            token.cancel();
            if !on_ci {
                let status = wait(&cell, &bound, Some(Duration::from_secs(10))).unwrap();
                if status.is_none() || sent() != 3 {
                    let got = sent();
                    cleanup();
                    panic!("the client got {got} of the 3 SIGINTs, exit {status:?}");
                }
                return status;
            }
            let deadline = Instant::now() + Duration::from_secs(10);
            while !(bound.stop.finished.load(Ordering::SeqCst) && sent() >= 2) {
                if Instant::now() >= deadline {
                    let got = sent();
                    cleanup();
                    panic!("the client got {got} of the 2 SIGINTs");
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            let status = wait(&cell, &bound, Some(Duration::from_millis(300))).unwrap();
            let got = sent();
            cleanup();
            assert_eq!(got, 2, "SIGINTs the client got on CI");
            assert!(status.is_none(), "the client is left to finish on CI");
            None
        })
    }

    #[test]
    fn a_bazel_child_gets_bazels_sigint_ladder() {
        let status = assert_ladder(false, false);
        assert_eq!(status.unwrap().code(), Some(0));
    }

    #[test]
    fn on_ci_a_bazel_child_gets_two_sigints_and_is_left_running() {
        assert_ladder(true, false);
    }

    /// A bazel client behind a wrapper script (a shell that runs it as its
    /// own child, as a `tools/bazel` that does not `exec` it does) still gets
    /// the ladder: a shell waiting on its foreground child would hold a
    /// SIGINT sent to it alone until the build ended.
    #[test]
    fn a_bazel_client_behind_a_wrapper_gets_the_ladder() {
        assert!(assert_ladder(false, true).is_some());
    }

    #[test]
    fn on_ci_a_bazel_client_behind_a_wrapper_gets_two_sigints() {
        assert_ladder(true, true);
    }

    /// A binding stays known to the backstop for as long as its child is
    /// alive, through the whole sequence, and only drops out once the child
    /// is gone.
    #[test]
    fn a_binding_stays_tracked_while_the_child_is_alive() {
        with_runtime(|signals| {
            let token = CancellationToken::new();
            let mut cmd = Command::new("sh");
            cmd.args(["-c", "trap '' INT TERM; while :; do sleep 0.05; done"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            let (child, bound) = spawn(&mut cmd, &signals, &token, None, Kind::Process).unwrap();
            std::thread::sleep(Duration::from_millis(200));
            token.cancel();
            // Interrupted and ignoring it: still alive, still tracked.
            std::thread::sleep(Duration::from_millis(500));
            assert_eq!(
                signals.alive().len(),
                1,
                "tracked while it ignores the signal"
            );
            let cell = RefCell::new(Some(child));
            wait(
                &cell,
                &bound,
                Some(CHILD_GRACE * 2 + Duration::from_secs(5)),
            )
            .unwrap()
            .expect("killed at the end of the sequence");
            assert!(signals.alive().is_empty(), "let go once gone");
        });
    }

    /// The terminal already interrupted a child sharing our process group:
    /// the runtime does not send that interrupt again, only the rungs after
    /// the grace.
    #[test]
    fn a_child_the_terminal_already_signalled_is_not_signalled_again() {
        with_runtime(|signals| {
            let dir = tempfile::tempdir().unwrap();
            let marker = dir.path().join("int");
            let mut cmd = Command::new("sh");
            cmd.arg("-c")
                .arg("trap 'touch \"$MARKER\"' INT; trap 'exit 0' TERM; while :; do sleep 0.05; done")
                .env("MARKER", &marker)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            let (child, bound) =
                spawn(&mut cmd, &signals, signals.root(), None, Kind::Process).unwrap();
            std::thread::sleep(Duration::from_millis(300));
            signals.record(SignalKind::Interrupt, Origin::Terminal);
            let cell = RefCell::new(Some(child));
            let status = wait(
                &cell,
                &bound,
                Some(CHILD_GRACE * 2 + Duration::from_secs(5)),
            )
            .unwrap()
            .expect("the child exits on the terminate rung");
            assert_eq!(status.code(), Some(0));
            assert!(!marker.exists(), "the child received a second interrupt");
        });
    }

    #[test]
    fn a_wait_ends_with_the_exit_once_the_body_is_forced() {
        with_runtime(|signals| {
            let mut cmd = Command::new("sh");
            cmd.args(["-c", "trap '' INT TERM; exec sleep 30"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            let (child, bound) =
                spawn(&mut cmd, &signals, signals.root(), None, Kind::Process).unwrap();
            let cell = RefCell::new(Some(child));
            let raiser = signals.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(100));
                raiser.record(SignalKind::Interrupt, Origin::Process);
                raiser.force();
            });
            let err = wait(&cell, &bound, None).expect_err("the wait ends with the exit");
            let exit = err
                .get_ref()
                .and_then(|e| e.downcast_ref::<TaskExit>())
                .expect("an io::Error carrying the TaskExit");
            assert_eq!(exit.code, 130);
            // The child is stopping on its own; wait for it so the test leaves nothing behind.
            signals.enter_unwind();
            wait(
                &cell,
                &bound,
                Some(CHILD_GRACE * 2 + Duration::from_secs(5)),
            )
            .unwrap()
            .expect("child exits");
        });
    }

    #[test]
    fn wait_with_output_collects_both_pipes() {
        with_runtime(|signals| {
            let mut cmd = Command::new("sh");
            cmd.args(["-c", "echo out; echo err >&2; exit 3"])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            let (child, bound) =
                spawn(&mut cmd, &signals, signals.root(), None, Kind::Process).unwrap();
            let out = wait_with_output(child, &bound).unwrap();
            assert_eq!(out.status.code(), Some(3));
            assert_eq!(out.stdout, b"out\n");
            assert_eq!(out.stderr, b"err\n");
            assert!(bound.stop.exited());
        });
    }
}
