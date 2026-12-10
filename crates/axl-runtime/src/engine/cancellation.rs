//! Cancellation: how an OS signal, or AXL itself, stops a run.
//!
//! Cancellation is a tree of tokens (tokio-util's [`CancellationToken`]).
//! The run has one root, [`Signals::root`], which the OS cancels when the
//! process receives Ctrl+C or SIGTERM, and which AXL reaches as
//! `ctx.cancellation.root`. Every process the runtime spawns is bound to a
//! token at its spawn (`engine/children.rs`) and is stopped when that token
//! is cancelled. One spawned with no token of its own after the root was
//! cancelled is bound under a second tree, the late spawns'
//! ([`Signals::default_binding`]), which the run's wind-down cancels
//! (`engine::wind_down`), so cleanup the task leaves running ends with the
//! run. The AXL body is left alone: its waits return as its children
//! stop, its loops read `root.cancelled`, and it ends the way it chooses. Only
//! a deadline the binary's signal task sets ([`Signals::force`]), or a second
//! signal, ends a body that has not returned: every blocking builtin runs
//! under [`Signals::block`], so the body then ends at its next blocking call
//! the way `ctx.std.process.exit(130, "interrupted")` would, and post-task
//! hooks, `ctx.defer` callbacks and the bookend still run; code that blocks
//! on nothing ends at the evaluator's next check, and a file being loaded
//! once its own code has run long past the force (`eval::load`). Nothing in
//! the runtime ever calls back into AXL on a signal.
//!
//! The run's [`Signals`] travels with its context: `Env.signals` for every
//! builtin that has an evaluator, the `ctx` values for the attribute getters,
//! and the iterators and handles that hold it from construction. The binary's
//! signal task records into [`Signals::global`], which is also what a fresh
//! `Env` starts with; the test harness gives each run a `Signals` of its own.
//!
//! The signal handler itself notes a stop as it lands ([`note_stop`],
//! [`stop_noted`], the first one's signal in [`first_stop_signal`]), before
//! the watcher, on another thread, records it and cancels the root. What
//! must not miss a stop the watcher has yet to record reads that note: a
//! child spawned after it never got the terminal's signal, and a decision
//! that turns on the root first waits for the watcher
//! ([`settle_noted_stop`]): AXL's `Token.cancelled` and
//! `Cancellation.exit_code`, the run's verdict
//! (`TaskInfo::cancelled_reading`), `run_with_terminal()` before its
//! program starts and after it ends, a bridged run's `exec()`, whose
//! program's end is judged once the main thread has handled any stop sent
//! with it ([`wait_for_main_thread_signal_handlers`]), a failed server or
//! flag probe read as the stop, no client spawned after a stop, the Bazel
//! version probe, the bridge's last message (`bridge::finish`), and the
//! CLI's start-up after each of its steps before the task begins (a stop
//! ends it there).

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use allocative::Allocative;
use derive_more::Display;
use starlark::StarlarkResultExt;
use starlark::environment::{GlobalsBuilder, Methods, MethodsBuilder, MethodsStatic};
use starlark::starlark_module;
use starlark::starlark_simple_value;
use starlark::values::none::{NoneOr, NoneType};
use starlark::values::starlark_value_as_type::StarlarkValueAsType;
use starlark::values::{self, NoSerialize, ProvidesStaticType, ValueLike, starlark_value};
use tokio_util::sync::CancellationToken;

use crate::engine::children::Stop;
use crate::eval::TaskExit;

/// Set as a stop (SIGINT, SIGTERM, a hangup) reaches this process, in the
/// signal handler itself ([`note_stop`]), so what reads it later (whether a
/// run was stopped, whether to ask a program to stop, whether a failed
/// probe was a stop) never misses one the async watcher has yet to record.
static STOP_NOTED: AtomicBool = AtomicBool::new(false);

/// The signal the first stop came as ([`note_stop`]), 0 for none.
static FIRST_STOP: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);

/// Note that a stop reached this process, as `signo`. Async-signal-safe:
/// atomic stores alone.
pub fn note_stop(signo: i32) {
    let _ = FIRST_STOP.compare_exchange(0, signo, Ordering::SeqCst, Ordering::SeqCst);
    STOP_NOTED.store(true, Ordering::SeqCst);
}

/// Whether a stop reached this process ([`note_stop`]).
pub fn stop_noted() -> bool {
    STOP_NOTED.load(Ordering::SeqCst)
}

/// The signal the first stop came as ([`note_stop`]), 0 for none.
/// Async-signal-safe: an atomic load alone.
pub fn first_stop_signal() -> i32 {
    FIRST_STOP.load(Ordering::SeqCst)
}

/// Whether a stop (SIGINT, SIGTERM, a hangup) is pending while the
/// calling thread blocks it (`sigpending`, which reports only blocked
/// signals): a bridged run's SIGINT before the main thread takes it, once
/// the handlers are installed. On Linux that is a stop pending for the
/// calling thread or the process; on macOS only one pending on the
/// calling thread, so it sees a stop held for the main thread from the
/// main thread, and not from an evaluation thread. A stop no thread
/// blocks is delivered at once, to a thread whose handler a loaded machine
/// may not have run yet, and this does not see it; [`wait_for_stop_note`]
/// waits for that handler instead.
#[cfg(unix)]
pub fn blocked_stop_pending() -> bool {
    // SAFETY: a signal set filled by sigpending, then read.
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        if libc::sigpending(&mut set) != 0 {
            return false;
        }
        [libc::SIGINT, libc::SIGTERM, libc::SIGHUP]
            .into_iter()
            .any(|s| libc::sigismember(&set, s) == 1)
    }
}

/// Whether a stop is pending while blocked: never, without Unix signals.
#[cfg(not(unix))]
pub fn blocked_stop_pending() -> bool {
    false
}

/// How a thread waits for the main thread to run code of its own once more
/// ([`wait_for_main_thread_signal_handlers`]), `bound` at most, and the main
/// thread's id; set by the binary, whose main thread answers it
/// ([`set_main_thread_signal_handlers_wait`]).
type MainThreadSignalHandlersWait = (Box<dyn Fn(Duration) + Send + Sync>, std::thread::ThreadId);

/// See [`MainThreadSignalHandlersWait`].
static MAIN_THREAD_SIGNAL_HANDLERS_WAIT: OnceLock<MainThreadSignalHandlersWait> = OnceLock::new();

/// Set, from the main thread, how another thread waits for it to run code
/// of its own once more ([`wait_for_main_thread_signal_handlers`]): `wait`
/// returns once the main thread ran some after `wait` was called, or after
/// `bound`. Only the first call sets it.
pub fn set_main_thread_signal_handlers_wait(wait: impl Fn(Duration) + Send + Sync + 'static) {
    let _ = MAIN_THREAD_SIGNAL_HANDLERS_WAIT.set((Box::new(wait), std::thread::current().id()));
}

/// How long [`wait_for_main_thread_signal_handlers`] waits at most.
const MAIN_THREAD_SIGNAL_HANDLERS_WAIT_BOUND: Duration = Duration::from_secs(2);

/// Wait for the main thread to run code of its own once more,
/// [`MAIN_THREAD_SIGNAL_HANDLERS_WAIT_BOUND`] at most; nothing where the
/// binary set no way to ([`set_main_thread_signal_handlers_wait`]). Never
/// called from the main thread, which would wait on itself.
///
/// A thread runs the handler of a signal pending for it before its own
/// code, so a stop the main thread was sent before this call has been
/// noted once it returns ([`stop_noted`]), however long a loaded machine
/// kept that thread from running. Linux and macOS give a stop sent to the
/// process to its main thread first, where that thread does not block it;
/// in a bridged child the threads that start no program keep SIGINT
/// blocked (`main.rs`'s `take_sigint_once_watched`): a caller whose child,
/// in this process's group, ended as the run's stop reached both learns
/// whether one did. Linux gives one to another thread where the main
/// thread has a signal pending already, and on macOS a stop sent to the
/// whole group may reach this process a moment after the child it ended:
/// a caller that has reason to think one came waits for the handler too
/// ([`wait_for_stop_note`]).
pub fn wait_for_main_thread_signal_handlers() {
    if let Some((wait, main)) = MAIN_THREAD_SIGNAL_HANDLERS_WAIT.get() {
        debug_assert_ne!(
            std::thread::current().id(),
            *main,
            "the main thread waits on itself"
        );
        wait(MAIN_THREAD_SIGNAL_HANDLERS_WAIT_BOUND);
    }
}

/// `start()`, which starts threads that start no program, run with SIGINT
/// blocked on the calling thread where this is a bridged child, then its
/// mask as it was (a SIGINT pending meanwhile then delivered, where the
/// mask takes it): those threads start with SIGINT blocked, as a thread
/// inherits the mask of the thread that starts it, leaving it to the main
/// thread, which a handed-over program's end waits for
/// ([`wait_for_main_thread_signal_handlers`]). Just `start()` for any
/// other process.
pub fn with_sigint_blocked_for_new_threads<T>(start: impl FnOnce() -> T) -> T {
    #[cfg(unix)]
    if crate::engine::bridge::accepted().is_some() {
        // SAFETY: a signal set made empty, then SIGINT added, for this
        // thread's own mask, put back as it was after `start()`.
        unsafe {
            let mut int: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut int);
            libc::sigaddset(&mut int, libc::SIGINT);
            let mut was: libc::sigset_t = std::mem::zeroed();
            libc::pthread_sigmask(libc::SIG_BLOCK, &int, &mut was);
            let started = start();
            libc::pthread_sigmask(libc::SIG_SETMASK, &was, std::ptr::null_mut());
            return started;
        }
    }
    start()
}

/// How long [`wait_for_stop_note`] waits for the signal handler where a
/// command `run_with_terminal()` ran ended as a stop to the run would end
/// it. An end a stop would explain, with no stop behind it, waits all of
/// it.
pub(crate) const LENT_STOP_NOTE_WAIT: Duration = Duration::from_millis(100);

/// How long [`wait_for_stop_note`] waits for the signal handler where a
/// program a bridged run handed over to ended as a stop to the run would
/// end it. An end a stop would explain, with no stop behind it, waits all
/// of it.
pub(crate) const HANDED_OVER_STOP_NOTE_WAIT: Duration = Duration::from_secs(1);

/// Wait up to `bound` for the signal handler to note a stop
/// ([`stop_noted`]): for a caller whose child just ended as a stop sent to
/// the whole run ends one, which may have reached this process too and
/// whose handler a loaded machine has yet to run. That is a SIGTERM, a
/// hangup, or the exit code a shell gives one ([`LENT_STOP_NOTE_WAIT`]);
/// and for a program a bridged run handed over to, a SIGINT or 130 too, as
/// it has no terminal of its own for a Ctrl+C to come from (`process.rs`'s
/// `handed_over_ended_by_a_stop`, [`HANDED_OVER_STOP_NOTE_WAIT`]). Returns
/// at once where one is noted.
pub fn wait_for_stop_note(bound: Duration) {
    let until = std::time::Instant::now() + bound;
    while !stop_noted() && std::time::Instant::now() < until {
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// How long [`settle_noted_stop`] waits for the signal watcher.
const STOP_SETTLE: Duration = Duration::from_secs(1);

/// Where a stop has reached this process ([`stop_noted`], or pending while
/// blocked, [`blocked_stop_pending`]) but the signal watcher, on another
/// thread, has yet to cancel `signals`' root: wait for it, up to
/// [`STOP_SETTLE`], so what is decided next sees the stop. The module docs
/// list the callers. A Ctrl+C reaches a child in this process's group at
/// the same moment as this process, and the child's end can beat the
/// watcher. Returns at once otherwise.
///
/// Two gaps are left: a signal that arrives after the root was read and
/// before the caller acts on it (a few microseconds) is not seen here, and
/// the stop then reaches what the caller started through its token; and a
/// signal delivered to a thread whose handler has yet to run is not seen
/// either (a caller that knows a stop may have come waits for the handler
/// first, [`wait_for_stop_note`]).
pub fn settle_noted_stop(signals: &Signals) {
    let until = std::time::Instant::now() + STOP_SETTLE;
    while (stop_noted() || blocked_stop_pending())
        && !signals.root().is_cancelled()
        && std::time::Instant::now() < until
    {
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// What the operating system asked for. AXL never sees the signal's name;
/// the kind only picks the conventional exit code of the default ending.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// SIGINT, Ctrl+C or Ctrl+Break: someone at the console.
    Interrupt,
    /// SIGTERM, a hangup (SIGHUP), or a console close, logoff or shutdown:
    /// an orchestrator, or a terminal gone, that expects a bounded
    /// wind-down.
    Terminate,
}

impl Kind {
    /// The shell convention: 128 + the signal's number.
    pub fn exit_code(self) -> u8 {
        match self {
            Kind::Interrupt => 130,
            Kind::Terminate => 143,
        }
    }

    /// The request in the past tense, for the stop line and the `ERROR:`
    /// line the default ending prints.
    pub fn message(self) -> &'static str {
        match self {
            Kind::Interrupt => "interrupted",
            Kind::Terminate => "terminated",
        }
    }
}

/// Who sent the signal, which decides who else already has it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    /// `kill(2)` from another process (a CI runner, a script): delivered to
    /// this process alone.
    Process,
    /// The terminal (Ctrl+C), which delivers to the whole foreground process
    /// group: every child sharing our group already has the signal, and the
    /// runtime must not send it a second one.
    Terminal,
}

/// The run's cancellation state: the root token, what the OS asked for, and
/// the children whose stop sequences are in flight. Spawns on the default
/// binding after the root is cancelled hang off a token of their own,
/// `late_spawns`, which the run's wind-down cancels
/// ([`Signals::cancel_late_spawns`]).
pub struct Signals {
    root: CancellationToken,
    /// Cancelled when the body is to be ended: the deadline passed, or a
    /// second signal arrived. What the safe points and the evaluator's check
    /// watch.
    force: CancellationToken,
    kind: OnceLock<Kind>,
    count: AtomicU32,
    /// A signal reached our whole process group (it came from the terminal),
    /// so children in that group already have it.
    group_signalled: AtomicBool,
    /// Set once the task body has ended and the post-task hooks and defers
    /// are running: blocking builtins block normally again so cleanup can
    /// wait on things.
    unwinding: AtomicBool,
    /// Running on a recognized CI host, where a bazel client's stop sequence
    /// ends after its second SIGINT (see `children::BAZEL_SIGINT_TICK`).
    on_ci: bool,
    /// The parent of every default binding handed out once the root is
    /// cancelled ([`Signals::default_binding`]), cancelled as the run winds
    /// down ([`Signals::cancel_late_spawns`]).
    late_spawns: CancellationToken,
    stops: Mutex<Vec<Arc<Stop>>>,
    /// A child spawned before the stop was let go after it
    /// ([`Signals::forget`]).
    child_let_go_since_stop: AtomicBool,
}

impl std::fmt::Debug for Signals {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Signals")
            .field("root_cancelled", &self.root.is_cancelled())
            .field("kind", &self.kind())
            .field("count", &self.count.load(Ordering::SeqCst))
            .field("on_ci", &self.on_ci)
            .finish()
    }
}

impl Signals {
    /// A fresh state, on CI when [`crate::ci::on_recognized_ci`] says so.
    pub fn new() -> Arc<Self> {
        Self::with_ci(crate::ci::on_recognized_ci())
    }

    /// A fresh state that is on CI exactly when `on_ci` is set.
    pub(crate) fn with_ci(on_ci: bool) -> Arc<Self> {
        Arc::new(Self {
            root: CancellationToken::new(),
            force: CancellationToken::new(),
            kind: OnceLock::new(),
            count: AtomicU32::new(0),
            group_signalled: AtomicBool::new(false),
            unwinding: AtomicBool::new(false),
            on_ci,
            late_spawns: CancellationToken::new(),
            stops: Mutex::new(Vec::new()),
            child_let_go_since_stop: AtomicBool::new(false),
        })
    }

    /// The process-wide instance: what the binary's signal task records into,
    /// and what a fresh `Env` starts with.
    pub fn global() -> &'static Arc<Signals> {
        static GLOBAL: OnceLock<Arc<Signals>> = OnceLock::new();
        GLOBAL.get_or_init(Signals::new)
    }

    /// The run's root token.
    pub fn root(&self) -> &CancellationToken {
        &self.root
    }

    /// What a spawn with no explicit `cancellation =` is bound to: the root,
    /// unless it is already cancelled. A process started after the cancel is
    /// cleanup, not part of what was cancelled: it gets a token of its own,
    /// which is not cancelled with the root but as the run winds down
    /// ([`Signals::cancel_late_spawns`]), so one still running then never
    /// outlives the CLI.
    pub fn default_binding(&self) -> CancellationToken {
        if self.root.is_cancelled() {
            self.late_spawns.child_token()
        } else {
            self.root.clone()
        }
    }

    /// Start the stop sequence of every process spawned on the default
    /// binding after the root was cancelled ([`Signals::default_binding`])
    /// and still running: a cleanup step the task left behind, which
    /// [`Signals::drain`] then waits on (`engine::wind_down`). One the task
    /// waited for has ended by then. One bound to `ctx.cancellation.new()`
    /// is left running: the task chose to keep it out of every cancel.
    pub fn cancel_late_spawns(&self) {
        self.late_spawns.cancel();
    }

    /// The OS asked the process to stop: cancel the root. Returns how many
    /// requests have arrived, so the caller can tell a repeat from the first.
    pub fn record(&self, kind: Kind, origin: Origin) -> u32 {
        let _ = self.kind.set(kind);
        if origin == Origin::Terminal {
            self.group_signalled.store(true, Ordering::SeqCst);
        }
        let count = self.count.fetch_add(1, Ordering::SeqCst) + 1;
        self.root.cancel();
        count
    }

    /// End the body: the deadline for returning on its own has passed, or a
    /// second signal arrived. From here every blocking builtin and the
    /// evaluator's check end the task with [`Signals::exit_for`].
    pub fn force(&self) {
        self.force.cancel();
    }

    /// Whether any child the run tracks is still alive, its exit not yet
    /// seen.
    pub fn has_live_children(&self) -> bool {
        !self.alive().is_empty()
    }

    /// Whether the body may still be at work on a child: one alive now
    /// ([`Signals::has_live_children`]), or one that may have been alive
    /// when the stop came: spawned before the stop and still tracked, alive
    /// or exited and not yet let go, or spawned before it and let go after
    /// it. What decides how long the body gets after a signal before it is
    /// ended. The stop reaches a child as it reaches this process (the
    /// terminal's Ctrl+C to the group) or as the root is cancelled, and one
    /// that ends at once on it can have exited by the time the signal
    /// watcher looks, while the body is still at work on its end: a build
    /// drains its events before its wait reaps the client, a task returns
    /// its child's exit code. A child that exited before the stop and that
    /// nothing waited on counts too, which only gives a body that ignores
    /// the stop the longer grace; so does a group leader that exited while
    /// the rest of its group ran, if bound to the root, which the stop
    /// cancels, or let go between the stop being noted and the root
    /// cancelled (one on a token nothing cancelled is otherwise left behind,
    /// `Stop::left_behind`). Not counted: a child the terminal's Ctrl+C
    /// ended that a wait reaped before this process's signal handler noted
    /// the stop ([`stop_noted`]), a window only a loaded machine opens.
    pub fn had_children_at_stop(&self) -> bool {
        // The list before the flag: `forget` sets the flag before it takes
        // the child off the list, so a child let go between the two reads
        // is in the copy or already in the flag.
        let stops = self.snapshot();
        self.child_let_go_since_stop.load(Ordering::SeqCst)
            || stops
                .iter()
                .any(|s| !s.left_behind() && (!s.spawned_after_stop() || s.alive()))
    }

    /// Whether a bridged child (`Command.bridge()`, a run the TUI shows)
    /// is still alive, its whole group: one asked to stop runs its own
    /// ladder, as long as this process's, which the backstop waits out
    /// rather than cutting it short.
    pub fn has_live_bridged(&self) -> bool {
        !self.live_bridged().is_empty()
    }

    /// The bridged children still alive: picked out before asking whether
    /// each is alive, which can read every process's `/proc` entry.
    fn live_bridged(&self) -> Vec<Arc<Stop>> {
        let bridged: Vec<Arc<Stop>> = self
            .stops
            .lock()
            .map(|stops| stops.iter().filter(|s| s.is_bridged()).cloned().collect())
            .unwrap_or_default();
        bridged.into_iter().filter(|s| s.alive()).collect()
    }

    /// Pass `kind`, the second signal this process got, to each bridged
    /// child still alive (to its group), before the backstop kills it: a
    /// second stop ends a bridged run at once, its record ended as a
    /// stopped run's on its way out (`history::end_forced` in it). How
    /// many it was passed to.
    pub fn stop_bridged_again(&self, kind: Kind) -> usize {
        let bridged = self.live_bridged();
        for stop in &bridged {
            stop.stop_again(kind == Kind::Terminate);
        }
        bridged.len()
    }

    /// For each bridged child still alive, when the task first asked it to
    /// stop (`Child.interrupt()`, `terminate()`), where its own ladder
    /// starts; None for one not asked yet.
    pub fn bridged_asked(&self) -> Vec<Option<std::time::Instant>> {
        self.live_bridged().iter().map(|s| s.asked()).collect()
    }

    /// What the OS asked for, if it did.
    pub fn kind(&self) -> Option<Kind> {
        self.kind.get().copied()
    }

    /// Whether a signal already reached every child in our process group.
    pub fn group_signalled(&self) -> bool {
        self.group_signalled.load(Ordering::SeqCst)
    }

    /// The task body has ended; blocking builtins block normally from here.
    pub fn enter_unwind(&self) {
        self.unwinding.store(true, Ordering::SeqCst);
    }

    pub fn unwinding(&self) -> bool {
        self.unwinding.load(Ordering::SeqCst)
    }

    /// Whether the run is on a recognized CI host.
    pub fn on_ci(&self) -> bool {
        self.on_ci
    }

    /// Whether the body should end now: it was forced and the post-task hooks
    /// have not started yet. The starlark bytecode check and every blocking
    /// builtin ask this.
    pub fn should_unwind(&self) -> bool {
        self.force.is_cancelled() && !self.unwinding()
    }

    /// The exit the default ending reports: 130 or 143 after a signal, 130
    /// when AXL cancelled the root itself.
    pub fn exit_for(&self) -> TaskExit {
        match self.kind() {
            Some(kind) => TaskExit::new(kind.exit_code(), Some(kind.message().to_owned())),
            None => TaskExit::new(Kind::Interrupt.exit_code(), Some("cancelled".to_owned())),
        }
    }

    /// Drive `fut` to completion on the runtime, unless the body is forced to
    /// end first, in which case the exit the task should end with is returned
    /// instead. While unwinding, `fut` runs to completion regardless. Every
    /// blocking builtin goes through here.
    pub fn block<F: std::future::Future>(&self, fut: F) -> Result<F::Output, TaskExit> {
        let handle = tokio::runtime::Handle::current();
        if self.unwinding() {
            return Ok(handle.block_on(fut));
        }
        match handle.block_on(self.force.run_until_cancelled(fut)) {
            Some(out) => Ok(out),
            None => Err(self.exit_for()),
        }
    }

    pub(crate) fn track(&self, stop: Arc<Stop>) {
        if let Ok(mut stops) = self.stops.lock() {
            stops.push(stop);
        }
    }

    /// Let go of `stop`, a child that is gone, noting one spawned before the
    /// stop that is let go after it ([`Signals::had_children_at_stop`]),
    /// before it leaves the list.
    pub(crate) fn forget(&self, stop: &Arc<Stop>) {
        self.forget_given_noted(stop, stop_noted());
    }

    /// [`Signals::forget`], `noted` whether the signal handler has noted a
    /// stop ([`stop_noted`]). Once the root is cancelled, the child is
    /// noted as the list's copy would count it: not when left behind
    /// (`Stop::left_behind`). Before, a stop noted but not yet recorded
    /// counts it whatever its token: whether it is left behind turns on a
    /// cancel that has yet to come.
    pub(crate) fn forget_given_noted(&self, stop: &Arc<Stop>, noted: bool) {
        let counts = if self.root.is_cancelled() {
            !stop.left_behind()
        } else {
            noted
        };
        if !stop.spawned_after_stop() && counts {
            self.child_let_go_since_stop.store(true, Ordering::SeqCst);
        }
        if let Ok(mut stops) = self.stops.lock() {
            stops.retain(|s| !Arc::ptr_eq(s, stop));
        }
    }

    /// How many bound children it tracks.
    #[cfg(test)]
    pub(crate) fn tracked(&self) -> usize {
        self.stops.lock().map(|stops| stops.len()).unwrap_or(0)
    }

    /// The bound children whose stop sequence has begun and not finished:
    /// what process exit waits for.
    pub(crate) fn stopping(&self) -> Vec<Arc<Stop>> {
        self.snapshot()
            .into_iter()
            .filter(|s| s.stopping())
            .collect()
    }

    /// The tracked children, copied so they are looked at with the list let
    /// go: whether one is alive can read every process's `/proc` entry.
    fn snapshot(&self) -> Vec<Arc<Stop>> {
        self.stops
            .lock()
            .map(|stops| stops.clone())
            .unwrap_or_default()
    }

    /// Every bound child still alive, for the backstop, but for what a
    /// group leader that exited, reaped or not, left running on a token
    /// nobody cancelled (see `Stop::left_behind`); a bridged child leading its own group, held
    /// unreaped once it ended, is never spared so.
    pub(crate) fn alive(&self) -> Vec<Arc<Stop>> {
        self.snapshot()
            .into_iter()
            .filter(|s| !s.left_behind() && s.alive())
            .collect()
    }

    /// Start the stop sequence of every Bazel client still alive whose token
    /// was never cancelled (one a task bound to `ctx.cancellation.new()`,
    /// or that started as the stop came), so the exit's [`Signals::drain`]
    /// waits on its Ctrl+C sequence rather than leaving the server to run
    /// on. Only after a stop (`kind`). How many it started.
    pub fn cancel_unstopped_bazel(&self) -> usize {
        if self.kind().is_none() {
            return 0;
        }
        let unstopped: Vec<Arc<Stop>> = self
            .alive()
            .into_iter()
            .filter(|s| s.is_bazel() && !s.cancelled())
            .collect();
        for stop in &unstopped {
            stop.cancel();
        }
        unstopped.len()
    }

    /// Wait until every stop sequence in flight has finished, or `timeout`
    /// passes. Returns whether they all finished.
    pub async fn drain(&self, timeout: Duration) -> bool {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if self.stopping().is_empty() {
                return true;
            }
            if tokio::time::Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    /// The backstop: kill every bound child still alive. With `spare_bazel`,
    /// bazel clients are never killed (a SIGKILL during sandbox cleanup
    /// poisons the next command, bazelbuild/bazel#23880), so one that ignores
    /// its SIGINTs outlives us and the next command's health check handles it.
    /// One the cancel never reached, a build a task started while shutting
    /// down, still gets its single graceful SIGINT here rather than running on
    /// uncancelled.
    pub fn kill_all(&self, spare_bazel: bool) -> usize {
        let mut killed = 0;
        for stop in self.alive() {
            if spare_bazel && stop.is_bazel() {
                stop.interrupt_unless_stopping();
                continue;
            }
            stop.kill();
            killed += 1;
        }
        killed
    }
}

/// `"Evaluation cancelled"` is what the evaluator raises when the bytecode
/// cancel check fires. Its error type is private to starlark, so the text is
/// matched, and only once the body really was forced: nothing else makes the
/// check return true.
pub fn is_cancelled_error(err: &starlark::Error, signals: &Signals) -> bool {
    match err.kind() {
        starlark::ErrorKind::Other(inner) => {
            inner.to_string() == "Evaluation cancelled" && signals.force.is_cancelled()
        }
        _ => false,
    }
}

/// A cancellation token: `ctx.cancellation.root`, what `ctx.cancellation.new()`
/// returns, a token's `child()`, and `handle.cancellation` on
/// every process the runtime spawned.
///
/// Cancelling a token cancels every token derived from it with `child()`,
/// never its parent. A process bound to a token (`cancellation = tok` at its
/// spawn) is stopped when the token is cancelled, the way its kind needs: a
/// `std.process.Child` gets SIGINT, then SIGTERM, then SIGKILL, a pause
/// between each; a `bazel.Build` gets bazel's own Ctrl+C sequence.
///
/// Libraries take a token as a plain argument and default it to
/// `ctx.cancellation.root`; their loops check `cancellation.cancelled`.
#[derive(Debug, Display, ProvidesStaticType, NoSerialize, Allocative)]
#[display("<cancellation.Token>")]
pub struct Token {
    #[allocative(skip)]
    inner: CancellationToken,
    #[allocative(skip)]
    signals: Arc<Signals>,
}

starlark_simple_value!(Token);

impl Token {
    pub fn new(inner: CancellationToken, signals: Arc<Signals>) -> Self {
        Self { inner, signals }
    }

    pub fn inner(&self) -> &CancellationToken {
        &self.inner
    }
}

#[starlark_value(type = "cancellation.Token")]
impl<'v> values::StarlarkValue<'v> for Token {
    fn get_methods() -> Option<&'static Methods> {
        static RES: MethodsStatic = MethodsStatic::new("token_methods", token_methods);
        Some(RES.methods())
    }
}

#[starlark_module]
fn token_methods(registry: &mut MethodsBuilder) {
    /// A token cancelled whenever this one is. Cancelling the child never
    /// affects this token. Bind a piece of work to a child to be able to stop
    /// just that piece: `sub = ctx.cancellation.root.child()`.
    fn child<'v>(this: values::Value<'v>) -> anyhow::Result<Token> {
        let token = this.downcast_ref_err::<Token>().into_anyhow_result()?;
        Ok(Token::new(token.inner.child_token(), token.signals.clone()))
    }

    /// Cancel this token and every token derived from it, and wake every
    /// `wait()`. Every process bound to one of them starts its stop sequence.
    /// Cancelling `ctx.cancellation.root` stops what is bound to it as Ctrl+C
    /// would, and `ctx.cancellation.exit_code` reads 130. The task keeps
    /// running and ends with the code it returns: with no signal, nothing
    /// forces its body to end.
    fn cancel<'v>(this: values::Value<'v>) -> anyhow::Result<NoneType> {
        let token = this.downcast_ref_err::<Token>().into_anyhow_result()?;
        token.inner.cancel();
        Ok(NoneType)
    }

    /// Whether this token has been cancelled, by `cancel()` on it or on an
    /// ancestor, or by the operating system for the root. What a loop checks
    /// on its tick. A stop the signal handler has noted is read as one: the
    /// read first waits (up to a second) for the watcher to cancel the root
    /// ([`settle_noted_stop`]), so a run whose child the same Ctrl+C or
    /// SIGTERM ended never reads as not stopped.
    #[starlark(attribute)]
    fn cancelled<'v>(this: values::Value<'v>) -> anyhow::Result<bool> {
        let token = this.downcast_ref_err::<Token>().into_anyhow_result()?;
        if !token.inner.is_cancelled() {
            settle_noted_stop(&token.signals);
        }
        Ok(token.inner.is_cancelled())
    }

    /// Block until this token is cancelled, or `timeout_ms` passes. Returns
    /// `True` when it was cancelled, `False` on the timeout.
    fn wait<'v>(
        this: values::Value<'v>,
        #[starlark(require = named, default = NoneOr::None)] timeout_ms: NoneOr<i32>,
    ) -> anyhow::Result<bool> {
        let this = this.downcast_ref_err::<Token>().into_anyhow_result()?;
        let token = this.inner.clone();
        let timeout = match timeout_ms.into_option() {
            Some(ms) if ms < 0 => anyhow::bail!("timeout_ms must not be negative: {ms}"),
            Some(ms) => Some(Duration::from_millis(ms as u64)),
            None => None,
        };
        Ok(this.signals.block(async move {
            match timeout {
                Some(timeout) => tokio::time::timeout(timeout, token.cancelled())
                    .await
                    .is_ok(),
                None => {
                    token.cancelled().await;
                    true
                }
            }
        })?)
    }
}

/// `ctx.cancellation`: where a task gets its tokens.
///
/// - `root` is cancelled by the operating system (Ctrl+C, SIGTERM) or by
///   you, and is what every spawn is bound to unless told otherwise.
/// - `new()` is a token nothing cancels but you.
///
/// Cancelling the root stops what is bound to it and nothing else: the task
/// keeps running, its waits return as the children stop, and it ends the way
/// it chooses. A task that did not return within the deadline is ended with
/// exit 130 (143 for SIGTERM).
///
/// ```python
/// def _impl(ctx):
///     child = ctx.std.process.command("dev-server").spawn()
///     for _tick in sleep_iter(100):
///         if ctx.cancellation.root.cancelled:
///             child.wait()          # already stopping
///             return 0
/// ```
#[derive(Debug, Display, ProvidesStaticType, NoSerialize, Allocative)]
#[display("<cancellation.Cancellation>")]
pub struct Cancellation {
    #[allocative(skip)]
    signals: Arc<Signals>,
}

starlark_simple_value!(Cancellation);

impl Cancellation {
    pub fn new(signals: Arc<Signals>) -> Self {
        Self { signals }
    }
}

#[starlark_value(type = "cancellation.Cancellation")]
impl<'v> values::StarlarkValue<'v> for Cancellation {
    fn get_methods() -> Option<&'static Methods> {
        static RES: MethodsStatic =
            MethodsStatic::new("cancellation_methods", cancellation_methods);
        Some(RES.methods())
    }
}

#[starlark_module]
fn cancellation_methods(registry: &mut MethodsBuilder) {
    /// The run's root token. The operating system cancels it on Ctrl+C or
    /// SIGTERM; `root.cancel()` does the same from AXL. Every process spawned
    /// without an explicit `cancellation =` is bound to it and stops when it
    /// is cancelled. The task itself keeps running: read `root.cancelled` on
    /// a tick to end on your own terms, or let your waits return as the
    /// children stop. A task still running at a signal's deadline is ended
    /// with exit 130 (143 for SIGTERM), its post-task hooks, `ctx.defer`
    /// callbacks and bookend intact.
    #[starlark(attribute)]
    fn root<'v>(this: values::Value<'v>) -> anyhow::Result<Token> {
        let this = this
            .downcast_ref_err::<Cancellation>()
            .into_anyhow_result()?;
        Ok(Token::new(
            this.signals.root().clone(),
            this.signals.clone(),
        ))
    }

    /// The exit code a run whose root was cancelled ends with by default,
    /// by the shell's convention and the first signal's kind: 143 when that
    /// asked it to terminate (SIGTERM, a hangup), else 130 (Ctrl+C, SIGINT,
    /// or `root.cancel()` with no signal); None while the root is not
    /// cancelled, a stop the signal handler noted read as one
    /// ([`settle_noted_stop`]).
    #[starlark(attribute)]
    fn exit_code<'v>(this: values::Value<'v>) -> anyhow::Result<NoneOr<i32>> {
        let this = this
            .downcast_ref_err::<Cancellation>()
            .into_anyhow_result()?;
        if !this.signals.root().is_cancelled() {
            settle_noted_stop(&this.signals);
        }
        if !this.signals.root().is_cancelled() {
            return Ok(NoneOr::None);
        }
        Ok(NoneOr::Other(this.signals.exit_for().code as i32))
    }

    /// A token nothing cancels but you. Bind a process to it to keep it out
    /// of Ctrl+C and stop it yourself, with `cancel()` on the token or
    /// `interrupt()`, `terminate()` and `kill()` on the handle.
    fn new<'v>(this: values::Value<'v>) -> anyhow::Result<Token> {
        let this = this
            .downcast_ref_err::<Cancellation>()
            .into_anyhow_result()?;
        Ok(Token::new(CancellationToken::new(), this.signals.clone()))
    }
}

#[starlark_module]
fn register_types(globals: &mut GlobalsBuilder) {
    const Cancellation: StarlarkValueAsType<Cancellation> = StarlarkValueAsType::new();
    const Token: StarlarkValueAsType<Token> = StarlarkValueAsType::new();
}

pub fn register_globals(globals: &mut GlobalsBuilder) {
    globals.namespace("cancellation", register_types);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_signal_cancels_the_root_and_nothing_more() {
        let s = Signals::new();
        assert!(!s.root().is_cancelled());
        assert_eq!(s.record(Kind::Interrupt, Origin::Process), 1);
        assert!(s.root().is_cancelled());
        // The body is not ended by the root, only by the deadline.
        assert!(!s.should_unwind());
        s.force();
        assert!(s.should_unwind());
        assert_eq!(s.exit_for(), TaskExit::new(130, Some("interrupted".into())));
        assert_eq!(s.record(Kind::Terminate, Origin::Process), 2);
    }

    #[test]
    fn unwinding_turns_the_check_off() {
        let s = Signals::new();
        s.record(Kind::Terminate, Origin::Process);
        s.force();
        s.enter_unwind();
        assert!(!s.should_unwind());
        assert!(s.root().is_cancelled());
    }

    #[test]
    fn block_returns_the_exit_once_the_body_is_forced() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let _g = rt.enter();
        let s = Signals::new();
        assert_eq!(s.block(async { 7 }), Ok(7));
        s.record(Kind::Interrupt, Origin::Process);
        // Cancelled, not forced: a blocking call still blocks.
        assert_eq!(s.block(async { 9 }), Ok(9));
        s.force();
        assert_eq!(
            s.block(std::future::pending::<()>()),
            Err(TaskExit::new(130, Some("interrupted".into())))
        );
        s.enter_unwind();
        assert_eq!(s.block(async { 8 }), Ok(8));
    }

    #[test]
    fn a_spawn_after_the_cancel_is_cancelled_only_at_exit() {
        let s = Signals::new();
        assert!(!s.default_binding().is_cancelled());
        s.record(Kind::Interrupt, Origin::Process);
        let first = s.default_binding();
        let second = s.default_binding();
        assert!(!first.is_cancelled());
        first.cancel();
        assert!(!second.is_cancelled(), "a token of its own");
        s.cancel_late_spawns();
        assert!(second.is_cancelled());
    }

    #[cfg(unix)]
    #[test]
    fn the_backstop_interrupts_a_spared_bazel_the_cancel_never_reached() {
        use crate::engine::children::tests::sigint_client;
        use crate::engine::children::{Kind as ChildKind, bind};
        use std::time::Instant;

        fn give_up(child: &mut std::process::Child, msg: &str) -> ! {
            let _ = child.kill();
            let _ = child.wait();
            panic!("{msg}");
        }

        crate::test::default_sigint();
        let (mut cmd, report) = sigint_client(false, 1);
        let mut child = cmd.spawn().unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while !report.ready() {
            if Instant::now() >= deadline {
                give_up(&mut child, "the client never installed its SIGINT handler");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let s = Signals::new();
        s.record(Kind::Terminate, Origin::Process);
        // Spawned after the root was cancelled: bound to a token of its own.
        let _bound = bind(&s, &s.default_binding(), child.id(), None, ChildKind::Bazel);

        assert_eq!(s.kill_all(true), 0, "a spared bazel client is not killed");
        let deadline = Instant::now() + Duration::from_secs(10);
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if Instant::now() >= deadline {
                give_up(
                    &mut child,
                    "the spared bazel client never got the backstop's SIGINT",
                );
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        assert!(
            status.success(),
            "the client did not exit through its SIGINT handler: {status:?}"
        );
    }

    /// A file the AXL under test appends one line per event to.
    struct Trace {
        _dir: tempfile::TempDir,
        path: String,
    }

    impl Trace {
        fn new() -> Self {
            let dir = tempfile::tempdir().expect("temp dir");
            let path = dir.path().join("trace").to_string_lossy().into_owned();
            Self { _dir: dir, path }
        }

        fn read(&self) -> String {
            std::fs::read_to_string(&self.path).unwrap_or_default()
        }
    }

    /// When [`run_signalled`] records its signal.
    #[derive(Clone, Copy)]
    enum When {
        /// This long after the run starts.
        After(Duration),
        /// Once the body has a child alive, checked every 5 ms for up to
        /// 60 s: for a test whose child must be spawned before the stop,
        /// however slow the run is to reach it.
        Spawned,
    }

    /// Run `body` as a task with a post-task hook and a defer that each
    /// append a line, under a private `Signals`. Another thread records
    /// `kind` at `when`, and forces the body after `force_after` when
    /// given, the way the binary's deadline would.
    fn run_signalled(
        body: &str,
        kind: Kind,
        when: When,
        force_after: Option<Duration>,
    ) -> (anyhow::Result<Option<u8>>, String, Arc<Signals>) {
        let trace = Trace::new();
        let signals = Signals::new();
        let raiser = signals.clone();
        std::thread::spawn(move || {
            match when {
                When::After(after) => std::thread::sleep(after),
                When::Spawned => {
                    let until = std::time::Instant::now() + Duration::from_secs(60);
                    while !raiser.has_live_children() && std::time::Instant::now() < until {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                }
            }
            raiser.record(kind, Origin::Process);
            if let Some(force_after) = force_after {
                std::thread::sleep(force_after);
                raiser.force();
            }
        });
        let code = format!(
            r#"
load("@std//time.axl", "sleep", "sleep_iter")

def _post(ctx, outcome):
    ctx.std.fs.try_append("{path}", "post:" + str(outcome.exit_code) + "\n")

def _impl(ctx):
    ctx.hooks.post_task(_post)
    ctx.defer(ctx.std.fs.try_append, "{path}", "defer\n")
{body}

t = task(implementation = _impl)
"#,
            path = trace.path,
            body = body
                .lines()
                .map(|l| format!("    {l}"))
                .collect::<Vec<_>>()
                .join("\n"),
        );
        let result = crate::test::eval(&code)
            .with_loader()
            .with_signals(signals.clone())
            .run_task(0);
        (result, trace.read(), signals)
    }

    const SOON: When = When::After(Duration::from_millis(200));
    const DEADLINE: Option<Duration> = Some(Duration::from_millis(300));

    #[test]
    fn a_loop_that_ignores_the_cancel_is_ended_at_the_deadline() {
        let (result, trace, _) = run_signalled(
            "for _tick in sleep_iter(20):\n    pass\nreturn 0",
            Kind::Interrupt,
            SOON,
            DEADLINE,
        );
        assert_eq!(result.expect("run_task"), Some(130));
        assert_eq!(trace, "post:130\ndefer\n");
    }

    #[test]
    fn a_loop_that_watches_the_root_ends_on_its_own_terms() {
        let (result, trace, signals) = run_signalled(
            r#"for _tick in sleep_iter(20):
    if ctx.cancellation.root.cancelled:
        return 7
return 1"#,
            Kind::Interrupt,
            SOON,
            None,
        );
        assert_eq!(result.expect("run_task"), Some(7));
        assert_eq!(trace, "post:7\ndefer\n");
        assert!(signals.root().is_cancelled());
    }

    #[test]
    fn a_terminate_at_the_deadline_reports_143() {
        let (result, trace, _) =
            run_signalled("sleep(30000)\nreturn 0", Kind::Terminate, SOON, DEADLINE);
        assert_eq!(result.expect("run_task"), Some(143));
        assert_eq!(trace, "post:143\ndefer\n");
    }

    /// The signal stops the child; the wait returns; the body goes on and
    /// decides. No deadline is needed.
    #[cfg(unix)]
    #[test]
    fn a_wait_returns_as_the_child_is_stopped_and_the_body_goes_on() {
        let (result, trace, _) = run_signalled(
            r#"c = ctx.std.process.command("sleep").arg("30").spawn()
status = c.wait()
return 3 if status.signal == 2 else 4"#,
            Kind::Interrupt,
            When::Spawned,
            None,
        );
        assert_eq!(
            result.expect("run_task"),
            Some(3),
            "the child got SIGINT first"
        );
        assert_eq!(trace, "post:3\ndefer\n");
    }

    #[cfg(unix)]
    #[test]
    fn a_long_sleeping_shell_and_its_sleeper_are_gone_once_the_task_ended() {
        let pidfile = Trace::new();
        let (result, _, _) = run_signalled(
            &format!(
                r#"c = ctx.std.process.command("bash").args(["-c", "sleep 600; echo never"]).process_group(0).spawn()
ctx.std.fs.try_append("{}", str(c.id))
c.wait()
return 0"#,
                pidfile.path
            ),
            Kind::Interrupt,
            When::Spawned,
            None,
        );
        assert_eq!(result.expect("run_task"), Some(0));
        let pid: u32 = pidfile.read().trim().parse().expect("pid");
        assert!(
            bazel::process::signal::has_exited(pid),
            "bash outlived the task"
        );
        assert!(
            !bazel::process::signal::is_running(bazel::process::signal::Target::Group(pid as i32)),
            "a member of bash's process group outlived the task"
        );
    }

    /// A process started by cleanup after the cancel is cleanup, not part of
    /// what was cancelled: it runs to completion.
    #[cfg(unix)]
    #[test]
    fn a_process_spawned_by_a_defer_after_the_signal_is_not_cancelled() {
        let out = Trace::new();
        let (result, trace, _) = run_signalled(
            &format!(
                r#"def _cleanup():
    status = ctx.std.process.command("sh").args(["-c", "sleep 0.3; echo done"]).spawn().wait()
    ctx.std.fs.try_append("{out}", "cleanup:" + str(status.code) + ":" + str(status.signal) + "\n")
ctx.defer(_cleanup)
for _tick in sleep_iter(20):
    pass"#,
                out = out.path
            ),
            Kind::Interrupt,
            SOON,
            DEADLINE,
        );
        assert_eq!(result.expect("run_task"), Some(130));
        assert_eq!(trace, "post:130\ndefer\n");
        assert_eq!(out.read(), "cleanup:0:None\n");
    }

    /// A process spawned after the cancel and left running when the task
    /// ends is stopped as the run winds down rather than outliving it.
    #[cfg(unix)]
    #[test]
    fn a_process_spawned_after_the_cancel_and_left_running_is_stopped_at_the_end() {
        let pidfile = Trace::new();
        let (result, _, _) = run_signalled(
            &format!(
                r#"for _tick in sleep_iter(10):
    if ctx.cancellation.root.cancelled:
        break
c = ctx.std.process.command("sleep").arg("300").spawn()
ctx.std.fs.try_append("{}", str(c.id))
return 130"#,
                pidfile.path
            ),
            Kind::Interrupt,
            SOON,
            None,
        );
        let pid: u32 = pidfile.read().trim().parse().expect("pid");
        let exited = bazel::process::signal::has_exited(pid);
        if !exited {
            // SAFETY: a signal to the `sleep` this test's task started.
            unsafe { nix::libc::kill(pid as i32, nix::libc::SIGKILL) };
        }
        assert!(
            exited,
            "the sleep spawned after the cancel outlived the run"
        );
        assert_eq!(result.expect("run_task"), Some(130));
    }

    /// After `wait()` the pid may belong to someone else: a signal goes nowhere.
    #[cfg(unix)]
    #[test]
    fn a_signal_after_the_child_was_reaped_is_a_no_op() {
        let result = crate::test::eval(
            r#"
def _impl(ctx):
    c = ctx.std.process.command("true").spawn()
    c.wait()
    c.interrupt()
    c.terminate()
    c.kill()
    return 0

t = task(implementation = _impl)
"#,
        )
        .run_task(0);
        assert_eq!(result.expect("run_task"), Some(0));
    }

    #[test]
    fn a_pure_loop_is_ended_at_the_deadline() {
        let (result, trace, _) = run_signalled(
            "n = 0\nfor _ in range(1000000000):\n    n += 1\nreturn 0",
            Kind::Interrupt,
            SOON,
            DEADLINE,
        );
        assert_eq!(result.expect("run_task"), Some(130));
        assert_eq!(trace, "post:130\ndefer\n");
    }

    #[test]
    fn a_post_hook_can_still_block_after_the_deadline() {
        let (result, trace, _) = run_signalled(
            r#"ctx.hooks.post_task(lambda c, o: sleep(100))
for _tick in sleep_iter(20):
    pass"#,
            Kind::Interrupt,
            SOON,
            DEADLINE,
        );
        assert_eq!(result.expect("run_task"), Some(130));
        assert_eq!(trace, "post:130\ndefer\n");
    }

    #[cfg(unix)]
    #[test]
    fn a_child_token_stops_only_what_is_bound_to_it() {
        let result = crate::test::eval(
            r#"
def _impl(ctx):
    sub = ctx.cancellation.root.child()
    c = ctx.std.process.command("sleep").arg("30").spawn(cancellation = sub)
    sub.cancel()
    status = c.wait()
    if status.signal != 2:
        return 2
    if ctx.cancellation.root.cancelled:
        return 3
    return 0

t = task(implementation = _impl)
"#,
        )
        .run_task(0);
        assert_eq!(result.expect("run_task"), Some(0));
    }

    #[cfg(unix)]
    #[test]
    fn a_handle_token_stops_that_child_alone() {
        let result = crate::test::eval(
            r#"
def _impl(ctx):
    a = ctx.std.process.command("sleep").arg("30").spawn()
    b = ctx.std.process.command("sleep").arg("30").spawn()
    a.cancellation.cancel()
    if a.wait().signal != 2:
        return 2
    if b.try_wait() != None:
        return 3
    b.kill()
    b.wait()
    return 0

t = task(implementation = _impl)
"#,
        )
        .run_task(0);
        assert_eq!(result.expect("run_task"), Some(0));
    }

    #[cfg(unix)]
    #[test]
    fn a_child_bound_to_a_new_token_survives_the_cancel() {
        let pidfile = Trace::new();
        let (result, _, _) = run_signalled(
            &format!(
                r#"tok = ctx.cancellation.new()
c = ctx.std.process.command("sleep").arg("30").spawn(cancellation = tok)
ctx.std.fs.try_append("{}", str(c.id))
for _tick in sleep_iter(20):
    if ctx.cancellation.root.cancelled:
        return 0"#,
                pidfile.path
            ),
            Kind::Interrupt,
            SOON,
            None,
        );
        assert_eq!(result.expect("run_task"), Some(0));
        let pid: i32 = pidfile.read().trim().parse().expect("pid");
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(
            unsafe { nix::libc::kill(pid, 0) },
            0,
            "the detached child was stopped"
        );
        unsafe { nix::libc::kill(pid, nix::libc::SIGKILL) };
    }

    #[test]
    fn cancelled_evaluation_maps_to_the_exit_only_once_forced() {
        let signals = Signals::new();
        let err = starlark::Error::new_other(anyhow::anyhow!("Evaluation cancelled"));
        signals.record(Kind::Terminate, Origin::Process);
        assert!(!is_cancelled_error(&err, &signals), "not forced yet");
        signals.force();
        assert!(is_cancelled_error(&err, &signals));
        assert_eq!(
            TaskExit::from_starlark(&err, &signals),
            Some(TaskExit::new(143, Some("terminated".into())))
        );
    }
}
