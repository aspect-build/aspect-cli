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
//!   client behind bazelisk or a wrapper script gets it too, each SIGINT
//!   followed by SIGCONT as well. Draining its build events afterwards is
//!   AXL's job.
//!
//! The waits here are the safe points for the default ending: each runs under
//! [`Signals::block`]. A cancelled root leaves a wait on a child to return
//! how the child ended, its stop sequence under way; only once the body is
//! forced ([`Signals::force`]) does the wait end the task instead.
//!
//! A child that shares our process group already has a signal the terminal
//! delivered (`Origin::Terminal`); the sequences skip the signal it already
//! has rather than send it twice, though not the SIGCONT after it.
//!
//! A bridged child (`Command.bridge()`), which leads its own process group,
//! is left unreaped once a wait sees it end ([`poll`]), so the group's id,
//! its pid, stays its own until a kill of what is left in the group
//! ([`Bound::kill_group`]) or its binding's drop reaps it, after which
//! nothing is sent to the group. Every other child is reaped as a wait
//! sees it end: on Linux an unreaped leader keeps its group alive to a
//! signal check, so its stop would never see the group go. A group such a
//! leader led is still stopped, and still reached by `kill()` and the like
//! ([`Bound::live_target`]), until it has read empty ([`Stop::until_emptied`]):
//! a pid is not reused while a group of that id exists.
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
    /// A wait saw the child end (reaped, or for a bridged group leader
    /// kept unreaped, [`poll`]), so its pid may be reused: never signal it
    /// alone again.
    ended: AtomicBool,
    /// The stop sequence ran to its end.
    finished: AtomicBool,
    /// A `try_wait` (or a wait) returned the child's exit, which every later
    /// `try_wait` returns too.
    reported: AtomicBool,
    /// The child's end was seen and its group then read as empty: gone for
    /// good. Its group id may belong to an unrelated group from then on, so
    /// a later probe of it says nothing about this child. A child outside
    /// any group latches here once its end is seen.
    emptied: AtomicBool,
    /// A bridged child aspect-cli (`Command.bridge()`), which runs its own
    /// stop ladder once asked: [`Signals::has_live_bridged`].
    bridged: AtomicBool,
    /// When the task first asked the child to stop (`Child.interrupt()`,
    /// `terminate()`), where a bridged child's ladder starts:
    /// [`Signals::bridged_asked`].
    asked: std::sync::OnceLock<Instant>,
    /// A bridged child leading its own group, as its waits saw it
    /// ([`poll`]).
    leader_end: std::sync::Mutex<LeaderEnd>,
    /// When [`Stop::scan_group`] last looked, and what it found.
    group_scan: std::sync::Mutex<Option<(Instant, bool)>>,
    /// A stop had reached this process (the root cancelled, or the stop
    /// noted by the signal handler, `cancellation::stop_noted`) before the
    /// child was spawned: a signal the terminal delivered to the group came
    /// before it, so it never got that one ([`Stop::already_signalled`]).
    spawned_after_stop: bool,
}

/// A bridged child that leads its own group, as [`poll`] sees it: not seen
/// to end; ended, its status kept and the child left unreaped, so its pid
/// (the group's id) is still its own; or reaped, after which nothing may
/// be sent to the group ([`Bound::kill_group`]).
#[derive(Debug, Clone, Copy)]
enum LeaderEnd {
    Running,
    Ended(ExitStatus),
    Reaped(ExitStatus),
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

    pub(crate) fn ended(&self) -> bool {
        self.ended.load(Ordering::SeqCst)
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
    /// counts: its exit, not its reap, is what leaves the rest behind. A
    /// bridged child leading its own group is never this: one a wait saw end
    /// is held unreaped ([`LeaderEnd::Ended`]) until its group is killed, and
    /// the backstop must reach that group meanwhile. A bridged child in
    /// another's group is reaped as it ends, as any is.
    pub(crate) fn left_behind(&self) -> bool {
        let held = self.is_bridged() && self.leads_own_group();
        self.group.is_some()
            && !self.token.is_cancelled()
            && !held
            && (self.ended() || os::has_exited(self.pid))
    }

    /// Whether the child leads a process group of its own (`process_group(0)`):
    /// the group's id is its pid.
    pub(crate) fn leads_own_group(&self) -> bool {
        self.group.is_some() && self.group == i32::try_from(self.pid).ok()
    }

    pub(crate) fn is_bazel(&self) -> bool {
        self.kind == Kind::Bazel
    }

    /// Whether its token was cancelled: its stop sequence has begun.
    pub(crate) fn cancelled(&self) -> bool {
        self.token.is_cancelled()
    }

    pub(crate) fn is_bridged(&self) -> bool {
        self.bridged.load(Ordering::SeqCst)
    }

    /// Whether a stop had reached this process before the child was spawned.
    pub(crate) fn spawned_after_stop(&self) -> bool {
        self.spawned_after_stop
    }

    /// When the task first asked the child to stop, if it has.
    pub(crate) fn asked(&self) -> Option<Instant> {
        self.asked.get().copied()
    }

    /// The backstop's graceful rung for a child the cancel never reached (one
    /// spawned after the root was cancelled, which binds to a token of its
    /// own): a single SIGINT, then SIGCONT ([`Stop::signal_and_resume`]),
    /// sent from the caller because the process is about to exit and no
    /// runtime task would get to send it. A child whose stop sequence has
    /// begun already has its SIGINTs.
    pub(crate) fn interrupt_unless_stopping(&self) {
        if !self.token.is_cancelled() {
            self.signal_and_resume(os::interrupt);
        }
    }

    /// A second stop, from the caller as the process is about to exit:
    /// SIGTERM (`terminate`) or SIGINT, unless the child is already gone.
    pub(crate) fn stop_again(&self, terminate: bool) {
        self.signal_unless_gone(if terminate {
            os::terminate
        } else {
            os::interrupt
        });
    }

    /// The backstop's rung: kill outright, unless the child is already gone.
    pub(crate) fn kill(&self) {
        self.signal_unless_gone(os::kill);
    }

    /// `send` to what the sequence signals ([`Stop::target`]) unless the
    /// child is gone, its leader's end held meanwhile: a reap
    /// ([`Bound::kill_group`], a binding's drop) cannot come between the
    /// look and the signal, after which the group's id may be another's.
    fn signal_unless_gone(&self, send: fn(Target) -> bool) {
        let end = self.leader_end.lock().unwrap_or_else(|p| p.into_inner());
        if !self.gone_with(*end) {
            send(self.target());
        }
    }

    /// The child has gone, as far as we can tell without reaping it. For a
    /// process group that means every member: a shell exits on SIGINT while
    /// the jobs it started with `&` ignore it, so the leader going is not
    /// the group going. How a group of zombies reads depends on the kernel:
    /// on Linux an unreaped zombie is still a member, so a leader nobody has
    /// waited on keeps the group present and the remaining rungs run,
    /// harmlessly; macOS refuses a signal to a group whose members are all
    /// zombies (EPERM), so it reads as gone. A leader a wait saw end and
    /// left unreaped ([`LeaderEnd::Ended`], a bridged child) is a zombie
    /// whose group is gone once no other member is left
    /// ([`Stop::scan_group`]); once such a leader is reaped
    /// ([`LeaderEnd::Reaped`], after its group was killed or its binding
    /// dropped), its group is gone with it.
    ///
    /// A group whose leader was reaped stays gone once it has read empty
    /// ([`Stop::until_emptied`]): its id is then free for reuse.
    fn gone(&self) -> bool {
        let end = *self.leader_end.lock().unwrap_or_else(|p| p.into_inner());
        self.gone_with(end)
    }

    /// [`Stop::gone`], its leader's end as `end` says.
    fn gone_with(&self, end: LeaderEnd) -> bool {
        if self.emptied.load(Ordering::SeqCst) {
            return true;
        }
        let gone = match self.group {
            Some(group) => match end {
                LeaderEnd::Reaped(_) => true,
                LeaderEnd::Ended(_) => !self.scan_group(group),
                LeaderEnd::Running => !os::is_running(Target::Group(group)),
            },
            None => self.ended() || os::has_exited(self.pid),
        };
        if gone && self.ended() {
            self.emptied.store(true, Ordering::SeqCst);
        }
        gone
    }

    /// Resolves once a group whose leader was reaped has read empty, which
    /// latches it gone; the check every [`EMPTIED_POLL`] bounds how stale a
    /// later signal's view of the group can be. Never resolves for a child
    /// outside a group, which its reap alone marks gone.
    async fn until_emptied(&self) {
        if self.group.is_none() {
            return std::future::pending().await;
        }
        while !(self.ended() && self.gone()) {
            tokio::time::sleep(EMPTIED_POLL).await;
        }
    }

    /// [`others_in_group`] for this child's group, its leader left out,
    /// looked again at most every [`GROUP_SCAN_EVERY`]: on Linux it reads
    /// every process's `/proc` entry, and every wait asks it each tick.
    fn scan_group(&self, group: i32) -> bool {
        let mut scan = self.group_scan.lock().unwrap_or_else(|p| p.into_inner());
        if let Some((at, found)) = *scan
            && at.elapsed() < GROUP_SCAN_EVERY
        {
            return found;
        }
        let found = others_in_group(group, self.pid);
        *scan = Some((Instant::now(), found));
        found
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
    /// shares our process group, the signal came from the terminal, and it
    /// came after the child started ([`Stop::spawned_after_stop`]).
    fn already_signalled(&self) -> bool {
        self.group.is_none() && !self.spawned_after_stop && self.signals.group_signalled()
    }

    /// Start the stop sequence of a child whose token was never cancelled
    /// (one bound to `ctx.cancellation.new()`,
    /// [`Signals::cancel_unstopped_bazel`]).
    pub(crate) fn cancel(&self) {
        self.token.cancel();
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

    /// `send` unless the child is gone, then SIGCONT, whatever the target
    /// ([`Stop::signal_unless_gone`] each). A stopped process (SIGSTOP,
    /// Ctrl+Z, a read of the terminal from the background) holds a signal it
    /// handles or ignores until it is continued, and on Linux any signal but
    /// SIGKILL, so without the SIGCONT it would act on no rung but a kill.
    /// The signal goes first, so it is pending as the process resumes and is
    /// delivered before the process runs again, rather than after it might
    /// have stopped anew. A process that is not stopped ignores SIGCONT
    /// unless it handles it.
    fn signal_and_resume(&self, send: fn(Target) -> bool) {
        self.signal_unless_gone(send);
        self.signal_unless_gone(os::resume);
    }

    /// Interrupt, terminate, kill, with [`CHILD_GRACE`] between each, each
    /// rung unless the child is gone ([`Stop::signal_unless_gone`]), and each
    /// graceful one followed by SIGCONT ([`Stop::signal_and_resume`]). A
    /// child the terminal already interrupted gets only the SIGCONT for that
    /// rung. After the kill, up to [`POST_KILL_GRACE`] for the killed
    /// processes to exit.
    async fn stop_process(&self) {
        if self.already_signalled() {
            self.signal_unless_gone(os::resume);
        } else {
            self.signal_and_resume(os::interrupt);
        }
        if self.linger(CHILD_GRACE).await {
            return;
        }
        self.signal_and_resume(os::terminate);
        if self.linger(CHILD_GRACE).await {
            return;
        }
        self.signal_unless_gone(os::kill);
        self.linger(POST_KILL_GRACE).await;
    }

    /// Bazel's Ctrl+C sequence (see [`BAZEL_SIGINT_TICK`]), each rung unless
    /// the client is gone ([`Stop::signal_unless_gone`]), and each SIGINT
    /// followed by SIGCONT ([`Stop::signal_and_resume`]): a stopped client
    /// would hold its SIGINTs, and on CI, where no kill follows, stay
    /// stopped with its output base locked against the next command. A
    /// terminal's SIGINT counts as the first rung, and gets only the SIGCONT.
    async fn stop_bazel(&self) {
        let mut sent = 0;
        if self.already_signalled() {
            self.signal_unless_gone(os::resume);
            sent = 1;
        }
        while sent < 2 {
            if sent > 0 {
                tokio::time::sleep(BAZEL_SIGINT_TICK).await;
            }
            if self.gone() {
                return;
            }
            self.signal_and_resume(os::interrupt);
            sent += 1;
        }
        if self.signals.on_ci() {
            return;
        }
        tokio::time::sleep(BAZEL_SIGINT_TICK).await;
        if self.gone() {
            return;
        }
        self.signal_and_resume(os::interrupt);
        if self.linger(BAZEL_SIGINT_GRACE).await {
            return;
        }
        self.signal_unless_gone(os::kill);
        tokio::time::sleep(BAZEL_POST_KILL_GRACE).await;
    }
}

/// A spawned child's binding: its own token, and the stop state behind it.
/// Held by the `std.process.Child` / `bazel.Build` value that owns the child.
pub struct Bound {
    token: CancellationToken,
    stop: Arc<Stop>,
    /// The runtime task that stops the child once its token is cancelled
    /// ([`bind`]), ended with the binding by [`Bound::forget`].
    task: Option<tokio::task::AbortHandle>,
}

impl std::fmt::Debug for Bound {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Bound")
            .field("pid", &self.stop.pid)
            .field("group", &self.stop.group)
            .field("kind", &self.stop.kind)
            .field("cancelled", &self.token.is_cancelled())
            .field("ended", &self.stop.ended())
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

    /// Whether a wait saw the child end ([`Bound::mark_ended`]). Its pid
    /// may belong to someone else from then on, so nothing may be sent to it.
    pub fn ended(&self) -> bool {
        self.stop.ended()
    }

    /// What a signal sent now may go to: [`Bound::target`] until the child
    /// is reaped; after that only a process group it led or joined, until
    /// that group is first seen empty (a pid is not reused while a group of
    /// that id exists, but may be after). `None` when nothing is left to
    /// signal.
    pub fn live_target(&self) -> Option<Target> {
        let target = self.target();
        if !self.ended() {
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

    /// The child is a bridged aspect-cli, which stops itself on its own
    /// ladder once asked ([`Signals::has_live_bridged`]).
    pub fn mark_bridged(&self) {
        self.stop.bridged.store(true, Ordering::SeqCst);
    }

    /// The task asked the child to stop (`Child.interrupt()`,
    /// `terminate()`): the first time is kept ([`Signals::bridged_asked`]).
    pub fn mark_asked(&self) {
        let _ = self.stop.asked.set(Instant::now());
    }

    /// The process group the child leads, its pid, when it was spawned
    /// into one of its own (`process_group(0)`); None for a child in this
    /// process's group or another's.
    pub fn own_group(&self) -> Option<i32> {
        self.stop.group.filter(|_| self.stop.leads_own_group())
    }

    /// SIGKILL to the process group the child leads ([`Bound::own_group`]),
    /// whatever is still in it, then a bridged child reaped where its end
    /// was seen ([`poll`] leaves it unreaped): the signal goes while the
    /// child's pid, the group's id, cannot be another process's. Whether it
    /// was sent: false for a child that leads no group of its own, once it
    /// was reaped (its pid may be another's by then: for any other child,
    /// once a wait saw it end), and where the group is gone (Linux still
    /// counts an ended child not yet reaped in it; macOS does not). Once
    /// it is reaped, the binding is let go ([`Bound::forget`]): its pid
    /// may be another's.
    pub fn kill_group(&self) -> bool {
        let Some(group) = self.own_group() else {
            return false;
        };
        let mut end = self
            .stop
            .leader_end
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if let LeaderEnd::Reaped(_) = *end {
            return false;
        }
        if !self.holds_on_end() && self.ended() {
            return false;
        }
        let sent = os::kill(Target::Group(group));
        let reaped = if let LeaderEnd::Ended(status) = *end {
            reap(self.stop.pid);
            *end = LeaderEnd::Reaped(status);
            true
        } else {
            false
        };
        drop(end);
        if reaped {
            self.forget();
        }
        sent
    }

    /// Whether a wait that sees the child end leaves it unreaped ([`poll`]):
    /// a bridged child leading its own group, whose caller kills what is
    /// left in it ([`Bound::kill_group`]).
    fn holds_on_end(&self) -> bool {
        self.stop.leads_own_group() && self.stop.is_bridged()
    }

    /// A wait saw the child end: reaped, or for a bridged one that leads its
    /// own group kept unreaped until [`Bound::kill_group`] or the binding's
    /// drop ([`poll`]). Its pid may be reused from here, so nothing is sent
    /// to it alone again; a group it led is still stopped as a whole until
    /// it has emptied. Once it is gone, the binding is let go and its task
    /// ended.
    pub fn mark_ended(&self) {
        self.stop.ended.store(true, Ordering::SeqCst);
        if self.stop.gone() {
            // Nothing left to stop: its task, parked on the token until a
            // cancel, goes too, so a long session keeps none per child.
            self.forget();
        }
    }

    /// Let the run's signals forget the child and end the task waiting to
    /// stop it: a bridged leader reaped with its group's kill
    /// ([`Bound::kill_group`]) or its binding's drop, whose pid, the
    /// group's id, may be another's from then on. Any other child is let
    /// go once it is gone ([`Bound::mark_ended`], the task watching a
    /// reaped leader's group empty).
    fn forget(&self) {
        self.stop.signals.forget(&self.stop);
        if let Some(task) = &self.task {
            task.abort();
        }
    }
}

impl Drop for Bound {
    /// A child [`poll`] left unreaped is reaped with its binding, which is
    /// then let go ([`Bound::forget`]): its pid may be another's.
    fn drop(&mut self) {
        let mut end = self
            .stop
            .leader_end
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let reaped = if let LeaderEnd::Ended(status) = *end {
            reap(self.stop.pid);
            *end = LeaderEnd::Reaped(status);
            true
        } else {
            false
        };
        drop(end);
        if reaped {
            self.forget();
        }
    }
}

/// How long [`Stop::scan_group`] keeps what it found.
const GROUP_SCAN_EVERY: Duration = Duration::from_millis(200);

/// Whether process group `group` holds a live process other than
/// `leader`, a zombie whose end was seen: on Linux, from `/proc` (each
/// process's group, and whether it is a zombie or dead, `Z` or `X`);
/// elsewhere, whether the group has any member: on macOS a group left with
/// only its zombie leader fails the probe (`kill(-group, 0)`, EPERM), which
/// reads as none.
fn others_in_group(group: i32, leader: u32) -> bool {
    #[cfg(target_os = "linux")]
    {
        let Ok(entries) = std::fs::read_dir("/proc") else {
            return os::is_running(Target::Group(group));
        };
        for entry in entries.flatten() {
            let Some(pid) = entry
                .file_name()
                .to_str()
                .and_then(|n| n.parse::<u32>().ok())
            else {
                continue;
            };
            if pid == leader {
                continue;
            }
            let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else {
                continue;
            };
            // After the command's closing parenthesis: state, ppid, pgrp.
            let Some((_, rest)) = stat.rsplit_once(')') else {
                continue;
            };
            let mut fields = rest.split_whitespace();
            let (state, _, pgrp) = (fields.next(), fields.next(), fields.next());
            if pgrp.and_then(|g| g.parse::<i32>().ok()) == Some(group)
                && !matches!(state, Some("Z") | Some("X"))
            {
                return true;
            }
        }
        false
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = leader;
        os::is_running(Target::Group(group))
    }
}

/// Reap `pid`, a child of this process whose end was seen: it is a zombie,
/// so this does not wait.
fn reap(pid: u32) {
    #[cfg(unix)]
    {
        let mut status = 0;
        // SAFETY: waitpid on this process's own child, which has ended.
        while unsafe { libc::waitpid(pid as libc::pid_t, &mut status, libc::WNOHANG) } < 0
            && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted
        {}
    }
    #[cfg(not(unix))]
    let _ = pid;
}

/// The exit status of `pid`, a child of this process, once it has ended,
/// without reaping it (`waitid` with `WNOWAIT`).
#[cfg(unix)]
fn peek_exit(pid: u32) -> io::Result<Option<ExitStatus>> {
    use std::os::unix::process::ExitStatusExt;
    loop {
        // SAFETY: waitid fills `info`, zeroed (a zero `si_signo` reads as
        // still running), for this process's own child.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let rc = unsafe {
            libc::waitid(
                libc::P_PID,
                pid as libc::id_t,
                &mut info,
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            )
        };
        if rc != 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        // SAFETY: a SIGCHLD siginfo carries the child's pid and status.
        let (child, status) = unsafe { (info.si_pid(), info.si_status()) };
        if info.si_signo != libc::SIGCHLD || child == 0 {
            return Ok(None);
        }
        // The status as `waitpid` encodes it.
        let raw = match info.si_code {
            libc::CLD_EXITED => (status & 0xff) << 8,
            libc::CLD_KILLED => status & 0x7f,
            libc::CLD_DUMPED => (status & 0x7f) | 0x80,
            _ => return Ok(None),
        };
        return Ok(Some(ExitStatus::from_raw(raw)));
    }
}

/// Poll `child` for its exit, as every wait here does. A bridged child
/// that leads its own group is not reaped as it ends: its status is kept
/// on the binding and it stays a zombie, its pid, the group's id, its own
/// until [`Bound::kill_group`] or the binding's drop reaps it, so a kill to
/// the group never reaches another process's. Every other child is reaped.
pub fn poll(child: &mut Child, bound: &Bound) -> io::Result<Option<ExitStatus>> {
    #[cfg(unix)]
    if bound.holds_on_end() {
        let mut end = bound
            .stop
            .leader_end
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if let LeaderEnd::Ended(status) | LeaderEnd::Reaped(status) = *end {
            return Ok(Some(status));
        }
        let status = peek_exit(child.id())?;
        if let Some(status) = status {
            *end = LeaderEnd::Ended(status);
        }
        return Ok(status);
    }
    child.try_wait()
}

/// Whether a stop has reached this process: the root cancelled, or the
/// stop noted by the signal handler before the watcher cancels it.
fn stopped_already(signals: &Signals) -> bool {
    signals.root().is_cancelled() || crate::engine::cancellation::stop_noted()
}

/// Bind a just-spawned child to `parent`: a `child()` token of its own and
/// the runtime task that stops it when that token is cancelled. `group` is
/// the process group the child leads, when it was spawned into one. Whether
/// a stop came before the child is read now; [`spawn`] reads it before the
/// spawn ([`bind_spawned`]).
pub fn bind(
    signals: &Arc<Signals>,
    parent: &CancellationToken,
    pid: u32,
    group: Option<i32>,
    kind: Kind,
) -> Bound {
    bind_spawned(signals, parent, pid, group, kind, stopped_already(signals))
}

/// [`bind`], `spawned_after_stop` whether a stop had reached this process
/// before the child was spawned ([`Stop::spawned_after_stop`]).
fn bind_spawned(
    signals: &Arc<Signals>,
    parent: &CancellationToken,
    pid: u32,
    group: Option<i32>,
    kind: Kind,
    spawned_after_stop: bool,
) -> Bound {
    let token = parent.child_token();
    let stop = Arc::new(Stop {
        pid,
        group,
        kind,
        token: token.clone(),
        signals: signals.clone(),
        ended: AtomicBool::new(false),
        finished: AtomicBool::new(false),
        reported: AtomicBool::new(false),
        emptied: AtomicBool::new(false),
        bridged: AtomicBool::new(false),
        asked: std::sync::OnceLock::new(),
        leader_end: std::sync::Mutex::new(LeaderEnd::Running),
        group_scan: std::sync::Mutex::new(None),
        spawned_after_stop,
    });
    signals.track(stop.clone());
    let task = tokio::runtime::Handle::try_current().ok().map(|handle| {
        let waiting = stop.clone();
        // The binding stays tracked after its sequence: a bazel client the
        // ladder left running on CI, or anything that ignored the kill, must
        // still be found by the backstop. Only its being gone lets go of it:
        // a reap, or for a group the reaped leader's group emptying, which
        // this task watches for until the token is cancelled.
        handle
            .spawn(async move {
                tokio::select! {
                    _ = waiting.token.cancelled() => waiting.run().await,
                    _ = waiting.until_emptied() => {}
                }
                if waiting.gone() {
                    waiting.signals.forget(&waiting);
                }
            })
            .abort_handle()
    });
    Bound { token, stop, task }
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
    let spawned_after_stop = stopped_already(signals);
    let child = cmd.spawn()?;
    // Windows has no process groups to join: the child is stopped alone.
    let group = if cfg!(unix) {
        group.map(|g| if g == 0 { child.id() as i32 } else { g })
    } else {
        None
    };
    let bound = bind_spawned(signals, parent, child.id(), group, kind, spawned_after_stop);
    Ok((child, bound))
}

/// Spawn a bazel client bound to [`Signals::default_binding`]: the root, or,
/// once it is cancelled, a token of its own that only the CLI's exit
/// cancels, so a `query` or `shutdown` a cleanup step runs after the stop is
/// not stopped at its spawn.
pub fn spawn_bazel(cmd: &mut Command, signals: &Arc<Signals>) -> io::Result<Spawned> {
    spawn_bazel_bound(cmd, signals, &signals.default_binding())
}

/// Spawn a bazel client bound to `parent` (a build's own token, for its
/// probes).
pub fn spawn_bazel_bound(
    cmd: &mut Command,
    signals: &Arc<Signals>,
    parent: &CancellationToken,
) -> io::Result<Spawned> {
    let (child, bound) = spawn(cmd, signals, parent, None, Kind::Bazel)?;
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

/// Receive from `recv`, checking every poll whether the body is forced, for
/// at most `tick` when given. For iterators, which cannot raise: on
/// `Cancelled` they end, and the loop's next call raises the task's exit.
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
/// once the body is forced ([`Signals::force`]) it returns the task's exit
/// instead, while a cancelled root alone does not end it. With a
/// `timeout`, `Ok(None)` when it passes first. An end seen marks the binding
/// ended. `poll` is the child's `try_wait`, however the caller stores it.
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
                        bound.mark_ended();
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
        poll(child, bound)
    })
}

/// [`poll`], marking the binding ended once the child has ended. Like
/// [`wait_with`], a cancelled group leader reads as running until its
/// group has gone; the status is kept for the next call (`Child::try_wait`,
/// or [`LeaderEnd`] for a bridged leader left unreaped). An exit once
/// returned stays returned: a leader that exited on its own and was
/// reported is not reported running again when a later cancellation starts
/// stopping the processes it left in its group. (A wait still waits for
/// that stop to end.)
pub fn try_wait(child: &mut Child, bound: &Bound) -> io::Result<Option<ExitStatus>> {
    let status = poll(child, bound)?;
    if status.is_some() {
        bound.mark_ended();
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
    use std::cell::Cell;
    use std::path::Path;
    use std::process::Stdio;

    /// A group leader stays tracked until its binding forgets it, or until
    /// a wait saw it end with its group empty: nothing is left in it for
    /// the backstop to find. (One whose group still has members stays
    /// tracked until it empties: `a_reaped_leaders_group_is_signalled_while_it_has_members`.)
    #[test]
    fn a_group_leader_is_tracked_until_forgotten_or_gone() {
        let signals = Signals::new();
        let bind_one = || {
            bind(
                &signals,
                &signals.default_binding(),
                u32::MAX,
                Some(i32::MAX),
                Kind::Process,
            )
        };
        let bound = bind_one();
        assert_eq!(signals.tracked(), 1);
        bound.forget();
        assert_eq!(signals.tracked(), 0);
        let ended = bind_one();
        assert_eq!(signals.tracked(), 1);
        ended.mark_ended();
        assert_eq!(signals.tracked(), 0, "its group has no member left");
    }

    /// A grouped child that exited on a token nothing cancelled is left
    /// behind: it does not count for the body's grace, tracked or let go
    /// after the stop. One bound to the root, which the stop cancels, does.
    #[test]
    fn a_left_behind_child_does_not_count_for_the_grace() {
        // Its exit seen but the binding kept, as a wait that has yet to
        // look at the (absent) group leaves it.
        let exited_child = |signals: &Arc<Signals>, token: &CancellationToken| {
            let bound = bind(signals, token, u32::MAX, Some(i32::MAX), Kind::Process);
            bound.stop.ended.store(true, Ordering::SeqCst);
            bound
        };
        let signals = Signals::new();
        let left = exited_child(&signals, &CancellationToken::new());
        let rooted = exited_child(&signals, &signals.default_binding());
        signals.root().cancel();
        assert!(left.stop.left_behind());
        assert!(!rooted.stop.left_behind());
        assert!(signals.had_children_at_stop(), "the root's child counts");
        rooted.forget();
        left.forget();
        assert_eq!(signals.tracked(), 0);
        assert!(signals.had_children_at_stop(), "let go after the stop");

        let signals = Signals::new();
        let left = exited_child(&signals, &CancellationToken::new());
        signals.root().cancel();
        assert!(!signals.had_children_at_stop(), "left behind, tracked");
        left.forget();
        assert!(!signals.had_children_at_stop(), "left behind, let go");
    }

    /// A child bound to the root that is let go after the signal handler
    /// noted a stop but before the watcher cancelled the root, when it
    /// still reads as left behind, counts for the body's grace once the
    /// root is cancelled, as it would had it stayed on the list.
    #[test]
    fn a_child_let_go_once_the_stop_is_noted_counts_before_the_root_is_cancelled() {
        let signals = Signals::new();
        let bound = bind(
            &signals,
            &signals.default_binding(),
            u32::MAX,
            Some(i32::MAX),
            Kind::Process,
        );
        bound.stop.ended.store(true, Ordering::SeqCst);
        assert!(bound.stop.left_behind(), "its token is not cancelled yet");
        signals.forget_given_noted(&bound.stop, true);
        signals.root().cancel();
        assert!(signals.had_children_at_stop());
    }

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

    /// A spawned child and its binding. Dropping it kills what is left of
    /// the child (its whole group, for one that leads a group) and reaps it,
    /// so a test that panics leaves nothing behind. It kills only through
    /// [`Bound::live_target`], which never names a pid or group that may
    /// have been reused.
    struct GuardedChild {
        cell: RefCell<Option<Child>>,
        bound: Bound,
    }

    impl Drop for GuardedChild {
        fn drop(&mut self) {
            if let Some(target) = self.bound.live_target() {
                os::kill(target);
            }
            let Ok(mut guard) = self.cell.try_borrow_mut() else {
                return;
            };
            let Some(child) = guard.as_mut() else {
                return;
            };
            let deadline = Instant::now() + Duration::from_secs(5);
            while matches!(poll(child, &self.bound), Ok(None)) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }

    /// A `sh` bound to `parent`, in this process's group, leading none of
    /// its own, that ignores SIGINT and SIGTERM and then sleeps. It writes
    /// its pid file once its traps are set, and it is returned, guarded,
    /// only after that: a cancel sent before the traps are set would end it
    /// on the first rung.
    fn spawn_ignoring_interrupt_and_terminate(
        signals: &Arc<Signals>,
        parent: &CancellationToken,
        dir: &Path,
    ) -> GuardedChild {
        let pid_file = dir.join("child.pid");
        let mut cmd = Command::new("sh");
        cmd.args([
            "-c",
            "trap '' INT TERM; echo $$ > \"$F.tmp\"; mv \"$F.tmp\" \"$F\"; exec sleep 30",
        ])
        .env("F", &pid_file)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
        let (child, bound) = spawn(&mut cmd, signals, parent, None, Kind::Process).unwrap();
        let guarded = GuardedChild {
            cell: RefCell::new(Some(child)),
            bound,
        };
        let deadline = Instant::now() + Duration::from_secs(10);
        while !pid_file.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(pid_file.exists(), "the child never set its traps");
        guarded
    }

    #[test]
    fn a_child_ignoring_interrupt_and_terminate_is_killed_after_the_graces() {
        with_runtime(|signals| {
            let dir = tempfile::tempdir().unwrap();
            let token = CancellationToken::new();
            let child = spawn_ignoring_interrupt_and_terminate(&signals, &token, dir.path());
            let (cell, bound) = (&child.cell, &child.bound);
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

    /// A shell from [`spawn_shell_with_job`], guarded, and its job's pid:
    /// dropping it kills what is left of the shell's group, so a test that
    /// panics leaves no `sh` or `sleep 30` behind.
    struct ShellWithJob {
        leader: GuardedChild,
        job: u32,
    }

    /// A shell leading its own group (`Some(0)`) that starts a job with `&`,
    /// then runs `then` (`wait` for the job, or `exit`). The job ignores
    /// SIGINT, writes its own pid, then execs `sleep 30`, so the pid file is
    /// a handshake: once it exists, SIGINT can no longer end the job. `$!`
    /// is known as soon as the shell forks, before the job has run far
    /// enough to ignore SIGINT, so under load a cancel sent once it is read
    /// can kill the job.
    fn spawn_shell_with_job(
        signals: &Arc<Signals>,
        token: &CancellationToken,
        dir: &std::path::Path,
        then: &str,
    ) -> ShellWithJob {
        let pid_file = dir.join("job.pid");
        let mut cmd = Command::new("sh");
        cmd.arg("-c")
            .arg(format!(
                "sh -c 'trap \"\" INT; echo $$ > \"$PID_FILE.tmp\"; mv \"$PID_FILE.tmp\" \"$PID_FILE\"; exec sleep 30' & {then}"
            ))
            .env("PID_FILE", &pid_file)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let (child, bound) = spawn(&mut cmd, signals, token, Some(0), Kind::Process).unwrap();
        let leader = GuardedChild {
            cell: RefCell::new(Some(child)),
            bound,
        };
        let deadline = Instant::now() + Duration::from_secs(10);
        while !pid_file.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        let job: u32 = std::fs::read_to_string(&pid_file)
            .expect("job pid file")
            .trim()
            .parse()
            .unwrap();
        ShellWithJob { leader, job }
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
            let shell = spawn_shell_with_job(&signals, &token, dir.path(), "wait");
            let (cell, bound, job) = (&shell.leader.cell, &shell.leader.bound, shell.job);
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
            let shell = spawn_shell_with_job(&signals, &token, dir.path(), "wait");
            let (cell, bound, job) = (&shell.leader.cell, &shell.leader.bound, shell.job);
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
            let shell = spawn_shell_with_job(&signals, &token, dir.path(), "exit 0");
            let (cell, bound, job) = (&shell.leader.cell, &shell.leader.bound, shell.job);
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
            let shell = spawn_shell_with_job(&signals, &token, dir.path(), "exit 0");
            let (cell, bound, job) = (&shell.leader.cell, &shell.leader.bound, shell.job);
            let deadline = Instant::now() + Duration::from_secs(10);
            while try_wait(cell.borrow_mut().as_mut().unwrap(), &bound)
                .unwrap()
                .is_none()
                && Instant::now() < deadline
            {
                std::thread::sleep(Duration::from_millis(10));
            }
            assert!(bound.ended());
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
                let shell = spawn_shell_with_job(&signals, &token, dir.path(), "exit 0");
                let (cell, bound, job) = (&shell.leader.cell, &shell.leader.bound, shell.job);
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
                assert_eq!(bound.ended(), reaped);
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

    /// A bridged group leader's end is seen without reaping it, so the kill
    /// of what is left in its group goes while its pid, the group's id, is
    /// still its own; that kill reaps it, a second sends nothing, and its
    /// waits still report its status.
    #[test]
    fn a_bridged_group_leaders_pid_stays_its_own_until_its_group_is_killed() {
        with_runtime(|signals| {
            let dir = tempfile::tempdir().unwrap();
            let pid_file = dir.path().join("descendant.pid");
            let token = CancellationToken::new();
            let mut cmd = Command::new("sh");
            cmd.arg("-c")
                .arg("sleep 30 & echo $! > \"$PID_FILE.tmp\"; mv \"$PID_FILE.tmp\" \"$PID_FILE\"; exit 3")
                .env("PID_FILE", &pid_file)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            {
                use std::os::unix::process::CommandExt;
                cmd.process_group(0);
            }
            let (child, bound) = spawn(&mut cmd, &signals, &token, Some(0), Kind::Process).unwrap();
            bound.mark_bridged();
            let pid = child.id();
            let cell = RefCell::new(Some(child));
            let status = wait(&cell, &bound, Some(Duration::from_secs(10)))
                .unwrap()
                .expect("the leader exits");
            assert_eq!(status.code(), Some(3));
            assert!(
                peek_exit(pid).unwrap().is_some(),
                "the leader is left unreaped"
            );
            let descendant: u32 = std::fs::read_to_string(&pid_file)
                .expect("descendant pid file")
                .trim()
                .parse()
                .unwrap();
            assert!(os::is_running(Target::Pid(descendant)));

            assert_eq!(signals.tracked(), 1, "tracked until reaped");
            assert!(bound.kill_group());
            assert_eq!(
                peek_exit(pid).map_err(|e| e.raw_os_error()),
                Err(Some(libc::ECHILD)),
                "the kill reaps the leader"
            );
            assert_eq!(signals.tracked(), 0, "reaped, its binding let go");
            assert!(bound.stop.gone(), "reaped: gone, whatever has its pid now");
            let deadline = Instant::now() + Duration::from_secs(5);
            while os::is_running(Target::Pid(descendant)) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            assert!(
                !os::is_running(Target::Pid(descendant)),
                "descendant survived"
            );
            assert!(!bound.kill_group(), "nothing is sent once it was reaped");
            let again = wait(&cell, &bound, Some(Duration::from_secs(1)))
                .unwrap()
                .expect("the status stays");
            assert_eq!(again.code(), Some(3));
        });
    }

    /// Only a bridged child leading its own group is held from the
    /// backstop's spared set: one that joined another's group, ended on a
    /// token nothing cancelled, is left behind as any group member is.
    #[test]
    fn a_bridged_child_in_anothers_group_is_left_behind_as_any() {
        with_runtime(|signals| {
            let token = CancellationToken::new();
            let (leader, leader_bound) =
                spawn(&mut sleeper(true), &signals, &token, Some(0), Kind::Process).unwrap();
            let group = leader.id() as i32;
            let mut cmd = Command::new("true");
            cmd.stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            let (joined, bound) =
                spawn(&mut cmd, &signals, &token, Some(group), Kind::Process).unwrap();
            bound.mark_bridged();
            let cell = RefCell::new(Some(joined));
            wait(&cell, &bound, Some(Duration::from_secs(10)))
                .unwrap()
                .expect("it ends");
            assert!(bound.ended());
            assert!(bound.stop.left_behind(), "in another's group: left behind");
            assert!(!leader_bound.stop.left_behind(), "the leader still runs");
            os::kill(Target::Group(group));
            let leader = RefCell::new(Some(leader));
            let _ = wait(&leader, &leader_bound, Some(Duration::from_secs(10)));
        });
    }

    /// The backstop reaches a bridged leader's group while the leader is
    /// held unreaped (its end seen, its token never cancelled): what it
    /// left in the group is killed, then the leader is reaped with the
    /// group's kill.
    #[test]
    fn the_backstop_reaches_a_bridged_leaders_group_held_unreaped() {
        with_runtime(|signals| {
            let dir = tempfile::tempdir().unwrap();
            let token = CancellationToken::new();
            let shell = spawn_shell_with_job(&signals, &token, dir.path(), "exit 3");
            let (cell, bound, job) = (&shell.leader.cell, &shell.leader.bound, shell.job);
            bound.mark_bridged();
            wait(&cell, &bound, Some(Duration::from_secs(10)))
                .unwrap()
                .expect("the leader exits");
            assert!(live(job), "the job outlives its leader");
            assert_eq!(signals.kill_all(false), 1, "the backstop kills its group");
            assert_job_gone(job, "the backstop missed the job");
            bound.kill_group();
            assert_eq!(signals.tracked(), 0, "reaped, its binding let go");
        });
    }

    /// A group leader that is no bridged child is reaped as a wait sees it
    /// end, so its group is gone with it (on Linux an unreaped leader keeps
    /// it alive to a signal check) and nothing more is sent to it.
    #[test]
    fn a_plain_group_leader_is_reaped_as_it_ends() {
        with_runtime(|signals| {
            let token = CancellationToken::new();
            let mut cmd = Command::new("sh");
            cmd.args(["-c", "exit 3"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            {
                use std::os::unix::process::CommandExt;
                cmd.process_group(0);
            }
            let (child, bound) = spawn(&mut cmd, &signals, &token, Some(0), Kind::Process).unwrap();
            let pid = child.id();
            let cell = RefCell::new(Some(child));
            let status = wait(&cell, &bound, Some(Duration::from_secs(10)))
                .unwrap()
                .expect("the leader exits");
            assert_eq!(status.code(), Some(3));
            assert_eq!(
                peek_exit(pid).map_err(|e| e.raw_os_error()),
                Err(Some(libc::ECHILD)),
                "reaped"
            );
            assert!(!bound.stop.alive(), "its group is gone");
            assert!(!bound.kill_group(), "nothing is sent once it was reaped");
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
                bound.mark_ended();
            }
        });
    }

    const CLIENT_EXIT_AT: &str = "AXL_TEST_SIGINT_CLIENT_EXIT_AT";

    /// What [`sigint_client_main`] writes to its report pipe: a record once
    /// its SIGINT handler is in place, then one per SIGINT it receives. A
    /// record is its tag and the [`instant_clock_ns`] it was taken at, written
    /// in one `write(2)` well under `PIPE_BUF`, so it lands whole.
    const CLIENT_READY: u8 = b'r';
    const CLIENT_SIGINT: u8 = b'i';
    const CLIENT_RECORD_LEN: usize = 1 + size_of::<u64>();

    /// How long after a SIGINT is sent the client's handler may run without
    /// failing a timing check: a handler that runs late for one SIGINT
    /// shortens the gap to the next, and the time from the last to the kill.
    /// The checks compare the handler's timestamps, not the test's reads of
    /// them, so only the client's own scheduling counts against this.
    const HANDLER_SLACK: Duration = Duration::from_millis(75);

    /// The least the tests accept between two of the ladder's SIGINTs, as
    /// the client's handler times them: [`BAZEL_SIGINT_TICK`] less
    /// [`HANDLER_SLACK`]. This and [`MIN_KILL_GRACE`] write the ladder's
    /// timings out rather than read its constants, so shortening either by
    /// more than [`HANDLER_SLACK`] fails the tests, as a rung that skips its
    /// wait does.
    const MIN_SIGINT_GAP: Duration = Duration::from_millis(150)
        .checked_sub(HANDLER_SLACK)
        .unwrap();

    /// The least the tests accept between the ladder's last SIGINT, as the
    /// client's handler times it, and its SIGKILL: [`BAZEL_SIGINT_GRACE`]
    /// less [`HANDLER_SLACK`].
    const MIN_KILL_GRACE: Duration = Duration::from_secs(3).checked_sub(HANDLER_SLACK).unwrap();

    /// Nanoseconds on the system-wide clock [`Instant`] reads, and so the
    /// clock the ladder's sleeps run on: `CLOCK_UPTIME_RAW` on macOS,
    /// `CLOCK_MONOTONIC` elsewhere. A signal handler may read it, and,
    /// unlike an [`Instant`], its value means the same in the client and the
    /// test. Wrapping arithmetic keeps the handler free of panics.
    fn instant_clock_ns() -> u64 {
        #[cfg(target_vendor = "apple")]
        const CLOCK: libc::clockid_t = libc::CLOCK_UPTIME_RAW;
        #[cfg(not(target_vendor = "apple"))]
        const CLOCK: libc::clockid_t = libc::CLOCK_MONOTONIC;
        let mut now = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: clock_gettime(2) is async-signal-safe and only writes `now`.
        unsafe { libc::clock_gettime(CLOCK, &mut now) };
        (now.tv_sec as u64)
            .wrapping_mul(1_000_000_000)
            .wrapping_add(now.tv_nsec as u64)
    }

    /// A report record (see [`CLIENT_READY`]) taken now; built on the stack,
    /// so a signal handler may call it.
    fn client_record(tag: u8) -> [u8; CLIENT_RECORD_LEN] {
        let [a, b, c, d, e, f, g, h] = instant_clock_ns().to_ne_bytes();
        [tag, a, b, c, d, e, f, g, h]
    }

    /// A stand-in for a bazel client: this test binary running
    /// [`sigint_client_main`], directly or, with `wrapped`, behind a shell that
    /// runs it as its own child (`; true`, so the shell waits on it rather
    /// than exec it). It reports to the returned [`SigintReport`] over a pipe,
    /// its stdin, once its SIGINT handler is in place and on each SIGINT,
    /// with the time its handler ran, and exits 0 on the `exit_at`th.
    ///
    /// A signal handler counts every SIGINT delivered while one isn't already
    /// pending: two merge if the client isn't scheduled for more than one of
    /// the ladder's ticks. A shell `trap` folds more: the SIGINTs that arrive
    /// while the shell is busy become one, and one that lands just before a
    /// `wait` waits with it. The handler itself reports and exits, as bazel's
    /// client does, with no file system call between a SIGINT and either: on
    /// a loaded machine one (a rename in the temp dir) can block for seconds,
    /// past the ladder's grace before its SIGKILL.
    pub(crate) fn sigint_client(wrapped: bool, exit_at: u32) -> (Command, SigintReport) {
        let (reader, writer) = std::io::pipe().expect("the report pipe");
        nix::fcntl::fcntl(
            &reader,
            nix::fcntl::FcntlArg::F_SETFL(nix::fcntl::OFlag::O_NONBLOCK),
        )
        .expect("a non-blocking report pipe");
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
        cmd.env(CLIENT_EXIT_AT, exit_at.to_string())
            .stdin(writer)
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let report = SigintReport {
            pipe: reader,
            partial: RefCell::new(Vec::new()),
            ready: Cell::new(false),
            sigints: RefCell::new(Vec::new()),
        };
        (cmd, report)
    }

    /// The test's end of a [`sigint_client`]'s report pipe.
    pub(crate) struct SigintReport {
        pipe: std::io::PipeReader,
        /// The start of a record a read split, completed by the next.
        partial: RefCell<Vec<u8>>,
        ready: Cell<bool>,
        /// When the client's handler ran for each SIGINT, in
        /// [`instant_clock_ns`], in the order the records arrived.
        sigints: RefCell<Vec<u64>>,
    }

    impl SigintReport {
        /// Whether the client's SIGINT handler is in place.
        pub(crate) fn ready(&self) -> bool {
            self.read();
            self.ready.get()
        }

        /// How many SIGINTs the client's handler has run for.
        pub(crate) fn received(&self) -> usize {
            self.read();
            self.sigints.borrow().len()
        }

        /// When the client's handler ran for each SIGINT so far, earliest
        /// first. The client's two threads can run handlers at once, and one
        /// preempted between its clock read and its write reports after a
        /// later one, so the records' order is not the SIGINTs'. Each time
        /// falls between its SIGINT's send and [`HANDLER_SLACK`] after it, and
        /// the k-th earliest time falls in the same window around the k-th
        /// send, so the sorted gaps stay within that slack of the gaps between
        /// sends.
        fn sigints(&self) -> Vec<u64> {
            self.read();
            let mut sigints = self.sigints.borrow().clone();
            sigints.sort_unstable();
            sigints
        }

        /// Take what the client has written so far, without waiting.
        fn read(&self) {
            let mut buf = [0u8; 64];
            loop {
                match (&self.pipe).read(&mut buf) {
                    Ok(0) => return,
                    Ok(n) => {
                        let mut partial = self.partial.borrow_mut();
                        partial.extend_from_slice(&buf[..n]);
                        let whole = partial.len() / CLIENT_RECORD_LEN * CLIENT_RECORD_LEN;
                        for record in partial.drain(..whole).as_slice().chunks(CLIENT_RECORD_LEN) {
                            let at = u64::from_ne_bytes(record[1..].try_into().unwrap());
                            match record[0] {
                                CLIENT_READY => self.ready.set(true),
                                CLIENT_SIGINT => self.sigints.borrow_mut().push(at),
                                other => panic!("the client reported {other:#x}"),
                            }
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => return,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    Err(e) => panic!("reading the client's report: {e}"),
                }
            }
        }
    }

    /// The body of [`sigint_client`]; nothing without its environment.
    #[test]
    #[ignore = "the stand-in bazel client the SIGINT tests spawn"]
    fn sigint_client_main() {
        use nix::errno::Errno;
        use nix::sys::signal::{SaFlags, SigAction, SigHandler, SigSet, Signal, sigaction};
        use std::sync::atomic::AtomicU32;

        static RECEIVED: AtomicU32 = AtomicU32::new(0);
        static EXIT_AT: AtomicU32 = AtomicU32::new(0);
        extern "C" fn on_sigint(_: libc::c_int) {
            let errno = Errno::last_raw();
            let record = client_record(CLIENT_SIGINT);
            // SAFETY: write(2) and _exit(2) are async-signal-safe; stdin is
            // the report pipe's write end.
            unsafe {
                libc::write(0, record.as_ptr().cast(), record.len());
                if RECEIVED.fetch_add(1, Ordering::SeqCst).wrapping_add(1)
                    >= EXIT_AT.load(Ordering::SeqCst)
                {
                    libc::_exit(0);
                }
            }
            Errno::set_raw(errno);
        }

        let Some(exit_at) = std::env::var(CLIENT_EXIT_AT)
            .ok()
            .and_then(|n| n.parse::<u32>().ok())
        else {
            return;
        };
        EXIT_AT.store(exit_at, Ordering::SeqCst);
        let action = SigAction::new(
            SigHandler::Handler(on_sigint),
            SaFlags::SA_RESTART,
            SigSet::empty(),
        );
        // SAFETY: the handler only reads the clock, writes to a pipe, bumps
        // an atomic and exits, all async-signal-safe.
        unsafe { sigaction(Signal::SIGINT, &action) }.expect("install the SIGINT handler");
        nix::unistd::write(std::io::stdin(), &client_record(CLIENT_READY)).expect("report ready");
        std::thread::sleep(Duration::from_secs(60));
        std::process::exit(1);
    }

    /// A [`sigint_client`] bound as a bazel client, its SIGINT handler in
    /// place, and killed with what is left of its tree once dropped
    /// ([`GuardedChild`]).
    struct BoundClient {
        /// The parent the client's own token is a child of, as a build's is.
        token: CancellationToken,
        child: GuardedChild,
        report: SigintReport,
    }

    impl BoundClient {
        /// Spawn the client and wait, at most 10 s, for its handler.
        fn spawn_ready(signals: &Arc<Signals>, wrapped: bool, exit_at: u32) -> Self {
            let token = CancellationToken::new();
            let (mut cmd, report) = sigint_client(wrapped, exit_at);
            let (child, bound) = spawn(&mut cmd, signals, &token, None, Kind::Bazel).unwrap();
            let client = Self {
                token,
                child: GuardedChild {
                    cell: RefCell::new(Some(child)),
                    bound,
                },
                report,
            };
            let deadline = Instant::now() + Duration::from_secs(10);
            while !client.report.ready() {
                assert!(
                    Instant::now() < deadline,
                    "the client never installed its SIGINT handler"
                );
                std::thread::sleep(Duration::from_millis(10));
            }
            client
        }

        /// Start the ladder: cancel the token the client was spawned under.
        fn cancel(&self) {
            self.token.cancel();
        }

        fn wait(&self, timeout: Duration) -> Option<ExitStatus> {
            wait(&self.child.cell, &self.child.bound, Some(timeout)).unwrap()
        }

        /// The client's SIGINTs came at least [`MIN_SIGINT_GAP`] apart.
        fn assert_sigint_gaps(&self) {
            let sigints = self.report.sigints();
            for (n, pair) in sigints.windows(2).enumerate() {
                let gap = Duration::from_nanos(pair[1].saturating_sub(pair[0]));
                assert!(
                    gap >= MIN_SIGINT_GAP,
                    "SIGINT {} came {gap:?} after SIGINT {}, under {MIN_SIGINT_GAP:?}",
                    n + 2,
                    n + 1,
                );
            }
        }
    }

    /// A [`BoundClient`] that exits on its third SIGINT. Cancels its token
    /// once the client is ready and checks the ladder: three SIGINTs a tick
    /// apart and an exit, or on CI two SIGINTs a tick apart and a client left
    /// running. Returns the exit off CI. Every wait is bounded, and a tree
    /// still running at the end is killed.
    fn assert_ladder(on_ci: bool, wrapped: bool) -> Option<ExitStatus> {
        with_runtime_on(on_ci, |signals| {
            let client = BoundClient::spawn_ready(&signals, wrapped, 3);
            let report = &client.report;
            client.cancel();
            if !on_ci {
                let status = client.wait(Duration::from_secs(10));
                let got = report.received();
                assert!(
                    status.is_some() && got == 3,
                    "the client got {got} of the 3 SIGINTs, exit {status:?}"
                );
                client.assert_sigint_gaps();
                return status;
            }
            let deadline = Instant::now() + Duration::from_secs(10);
            while !(client.child.bound.stop.finished.load(Ordering::SeqCst)
                && report.received() >= 2)
            {
                let got = report.received();
                assert!(
                    Instant::now() < deadline,
                    "the client got {got} of the 2 SIGINTs"
                );
                std::thread::sleep(Duration::from_millis(10));
            }
            let status = client.wait(Duration::from_millis(300));
            assert_eq!(report.received(), 2, "SIGINTs the client got on CI");
            assert!(status.is_none(), "the client is left to finish on CI");
            client.assert_sigint_gaps();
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

    /// How a [`sigint_client`], bound as a bazel client to a token and
    /// stopped (SIGSTOP) once its handler is in place, ends within ten
    /// seconds of `then` asking the runtime to stop it (a cancel of that
    /// token, the backstop). It exits on its second SIGINT on CI, where the
    /// ladder sends two, and on its first elsewhere. None if it is still
    /// running.
    fn how_a_stopped_bazel_client_ends(
        on_ci: bool,
        then: impl FnOnce(&Arc<Signals>, &CancellationToken),
    ) -> Option<ExitStatus> {
        with_runtime_on(on_ci, |signals| {
            let token = CancellationToken::new();
            let (mut cmd, report) = sigint_client(false, if on_ci { 2 } else { 1 });
            let (child, bound) = spawn(&mut cmd, &signals, &token, None, Kind::Bazel).unwrap();
            let guard = crate::test::KillOnDrop::new(child.id());
            let deadline = Instant::now() + Duration::from_secs(10);
            while !report.ready() {
                assert!(
                    Instant::now() < deadline,
                    "the client never installed its SIGINT handler"
                );
                std::thread::sleep(Duration::from_millis(10));
            }
            guard.stop();
            let cell = RefCell::new(Some(child));
            then(&signals, &token);
            let status = wait(&cell, &bound, Some(Duration::from_secs(10))).unwrap();
            if status.is_none() {
                drop(guard);
                let _ = wait(&cell, &bound, Some(Duration::from_secs(5)));
            } else {
                guard.mark_reaped();
            }
            status
        })
    }

    /// On CI the ladder ends after two SIGINTs, with no kill: each is
    /// followed by SIGCONT, so a stopped client acts on both rather than
    /// staying stopped with them held.
    #[test]
    fn on_ci_a_stopped_bazel_client_acts_on_its_two_sigints() {
        let status = how_a_stopped_bazel_client_ends(true, |_, token| token.cancel());
        assert_eq!(status.and_then(|s| s.code()), Some(0), "{status:?}");
    }

    /// The backstop's one SIGINT to a bazel client the cancel never reached
    /// is followed by SIGCONT, so a stopped client acts on it.
    #[test]
    fn the_backstops_sigint_reaches_a_stopped_bazel_client() {
        let status = how_a_stopped_bazel_client_ends(false, |signals, _| {
            assert_eq!(signals.kill_all(true), 0, "the client is spared");
        });
        assert_eq!(status.and_then(|s| s.code()), Some(0), "{status:?}");
    }

    /// A bazel client still running after the third SIGINT is killed, and
    /// no sooner than [`MIN_KILL_GRACE`] after it. The kill is timed when the
    /// test's wait sees it, no earlier than the kill itself, so only a late
    /// handler for the third SIGINT, within [`HANDLER_SLACK`], counts
    /// against the grace.
    #[test]
    fn a_bazel_client_outliving_the_ladder_is_killed_after_the_grace() {
        with_runtime_on(false, |signals| {
            let client = BoundClient::spawn_ready(&signals, false, u32::MAX);
            client.cancel();
            let status = client.wait(BAZEL_SIGINT_GRACE + Duration::from_secs(10));
            let killed = instant_clock_ns();
            let got = client.report.received();
            assert!(
                status.is_some() && got == 3,
                "the client got {got} of the 3 SIGINTs, exit {status:?}"
            );
            use std::os::unix::process::ExitStatusExt;
            assert_eq!(
                status.unwrap().signal(),
                Some(nix::sys::signal::Signal::SIGKILL as i32)
            );
            client.assert_sigint_gaps();
            let third = client.report.sigints()[2];
            let grace = Duration::from_nanos(killed.saturating_sub(third));
            assert!(
                grace >= MIN_KILL_GRACE,
                "killed {grace:?} after the third SIGINT, under {MIN_KILL_GRACE:?}"
            );
        });
    }

    /// A binding stays known to the backstop for as long as its child is
    /// alive, through the whole sequence, and only drops out once the child
    /// is gone.
    #[test]
    fn a_binding_stays_tracked_while_the_child_is_alive() {
        with_runtime(|signals| {
            let dir = tempfile::tempdir().unwrap();
            let token = CancellationToken::new();
            let child = spawn_ignoring_interrupt_and_terminate(&signals, &token, dir.path());
            let (cell, bound) = (&child.cell, &child.bound);
            token.cancel();
            // Interrupted and ignoring it: still alive, still tracked.
            std::thread::sleep(Duration::from_millis(500));
            assert_eq!(
                signals.alive().len(),
                1,
                "tracked while it ignores the signal"
            );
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

    /// How a child sharing our process group, stopped (SIGSTOP), that exits
    /// 7 on SIGINT, ends once the run is cancelled by a SIGINT from
    /// `origin`. From the terminal, it reached the child before the cancel
    /// (held, as the child is stopped), and the sequence sends none of its
    /// own.
    fn how_a_stopped_sigint_trapper_ends(origin: Origin) -> ExitStatus {
        with_runtime(|signals| {
            let dir = tempfile::tempdir().unwrap();
            let ready = dir.path().join("ready");
            let mut cmd = Command::new("sh");
            cmd.arg("-c")
                .arg("trap 'exit 7' INT; : > \"$READY\"; while :; do sleep 0.05; done")
                .env("READY", &ready)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            let (child, bound) =
                spawn(&mut cmd, &signals, signals.root(), None, Kind::Process).unwrap();
            let guard = crate::test::KillOnDrop::new(child.id());
            crate::test::wait_for_file(&ready);
            guard.stop();
            if origin == Origin::Terminal {
                os::interrupt(Target::Pid(child.id()));
            }
            signals.record(SignalKind::Interrupt, origin);
            let cell = RefCell::new(Some(child));
            let status = wait(
                &cell,
                &bound,
                Some(CHILD_GRACE * 2 + Duration::from_secs(5)),
            )
            .unwrap()
            .expect("the child ends within the sequence");
            guard.mark_reaped();
            status
        })
    }

    /// A stopped child holds a SIGINT it traps until it is continued: the
    /// sequence continues it after the SIGINT, so it exits on its trap
    /// rather than by the kill at the end of the sequence.
    #[test]
    fn a_stopped_child_acts_on_the_interrupt() {
        let status = how_a_stopped_sigint_trapper_ends(Origin::Process);
        assert_eq!(status.code(), Some(7), "{status:?}");
    }

    /// The terminal's SIGINT, held by a stopped child, is acted on once the
    /// sequence continues it, though the sequence sends no SIGINT of its own.
    #[test]
    fn a_stopped_child_acts_on_the_terminals_interrupt() {
        let status = how_a_stopped_sigint_trapper_ends(Origin::Terminal);
        assert_eq!(status.code(), Some(7), "{status:?}");
    }

    /// A stopped child at SIGINT's default dies of the sequence's SIGINT,
    /// not of its SIGKILL: Linux holds even a fatal signal for a stopped
    /// process until it is continued.
    #[test]
    fn a_stopped_child_dies_of_the_interrupt() {
        with_runtime(|signals| {
            let token = CancellationToken::new();
            let (child, bound) =
                spawn(&mut sleeper(false), &signals, &token, None, Kind::Process).unwrap();
            let guard = crate::test::KillOnDrop::new(child.id());
            guard.stop();
            let cell = RefCell::new(Some(child));
            token.cancel();
            let status = wait(
                &cell,
                &bound,
                Some(CHILD_GRACE * 2 + Duration::from_secs(5)),
            )
            .unwrap()
            .expect("the child ends within the sequence");
            guard.mark_reaped();
            use std::os::unix::process::ExitStatusExt;
            assert_eq!(
                status.signal(),
                Some(nix::sys::signal::Signal::SIGINT as i32)
            );
        });
    }

    #[test]
    fn a_wait_ends_with_the_exit_once_the_body_is_forced() {
        with_runtime(|signals| {
            let dir = tempfile::tempdir().unwrap();
            let child =
                spawn_ignoring_interrupt_and_terminate(&signals, signals.root(), dir.path());
            let (cell, bound) = (&child.cell, &child.bound);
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
            assert!(bound.stop.ended());
        });
    }
}
