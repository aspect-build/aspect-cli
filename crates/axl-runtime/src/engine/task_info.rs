use std::cell::Cell;
use std::cell::RefCell;
use std::time::Duration;
use std::time::Instant;

use allocative::Allocative;
use derive_more::Display;
use starlark::environment::Methods;
use starlark::environment::MethodsBuilder;
use starlark::environment::MethodsStatic;
use starlark::starlark_module;
use starlark::starlark_simple_value;
use starlark::values::AllocValue;
use starlark::values::Heap;
use starlark::values::NoSerialize;
use starlark::values::ProvidesStaticType;
use starlark::values::StarlarkValue;
use starlark::values::Trace;
use starlark::values::Tracer;
use starlark::values::Value;
use starlark::values::ValueLike;
use starlark::values::list::AllocList;
use starlark::values::none::NoneOr;
use starlark::values::none::NoneType;
use starlark::values::starlark_value;

/// One closed phase entry in the task's phase log.
///
/// `interrupted` is `true` only for the entry created by
/// `close_active_phase()` when the runtime auto-closes the still-open
/// phase at task exit. Renderers use it (in combination with the
/// task's terminal status) to render a `(failed after <duration>)`
/// suffix on the phase that was active when the task failed, instead
/// of a bare duration. Phases closed by an explicit `phase()`
/// transition leave `interrupted = false`.
///
/// `emoji` is an optional per-phase decoration string. When the
/// caller passed `emoji=...` to `ctx.task.phase(...)`, it lands here
/// verbatim; rendering surfaces (BK section headers, Task timing
/// table, CLI phase entry) read it via the per-entry dict from
/// `phases()`. Empty string when no emoji was supplied.
///
/// `display_name` is an optional caller-supplied override for the
/// phase's display label. When non-empty, renderers use it verbatim;
/// when empty, they titlecase `name` themselves (`build` → `Build`,
/// `bazel_query` → `Bazel query`). Set it only when naive titlecase
/// reads oddly for a given phase id.
///
/// `retry_of` is the id of the phase this one retries (`build` for
/// `build_retry_2`), or empty: a theme's `phase.<id>` icon for the phase it
/// retries reaches it too.
#[derive(Debug, Clone)]
pub struct PhaseRecord {
    pub name: String,
    pub description: String,
    pub duration: Duration,
    pub interrupted: bool,
    pub emoji: String,
    pub display_name: String,
    pub retry_of: String,
}

/// The currently-active phase, if any.
#[derive(Debug, Clone)]
pub struct CurrentPhase {
    pub name: String,
    pub description: String,
    pub started_at: Instant,
    pub emoji: String,
    pub display_name: String,
    pub retry_of: String,
}

/// Starlark-facing snapshot of one task phase, returned from
/// `ctx.task.phases()` (closed phases) and `ctx.task.current_phase()`
/// (the live phase, if any).
///
/// `duration_ms` is captured at construction time. For closed phases
/// this is the phase's fixed duration; for the live phase it's
/// `now - started_at` at the moment `current_phase()` was called.
/// Callers that want a refreshed live elapsed call `current_phase()`
/// again — `TaskPhase` values are intentionally snapshots, not live
/// views.
///
/// `interrupted` is `True` only for the entry the runtime auto-closes
/// at task exit (the phase that was active when `_impl` returned).
/// Always `False` for the live phase.
#[derive(Debug, Clone, ProvidesStaticType, Display, NoSerialize, Allocative)]
#[display("<TaskPhase {}>", name)]
pub struct TaskPhase {
    pub name: String,
    pub description: String,
    pub duration_ms: i64,
    pub interrupted: bool,
    pub emoji: String,
    pub display_name: String,
    pub retry_of: String,
}

starlark_simple_value!(TaskPhase);

#[starlark_value(type = "TaskPhase")]
impl<'v> StarlarkValue<'v> for TaskPhase {
    fn get_methods() -> Option<&'static Methods> {
        static RES: MethodsStatic = MethodsStatic::new("task_phase_methods", task_phase_methods);
        Some(RES.methods())
    }
}

#[starlark_module]
fn task_phase_methods(registry: &mut MethodsBuilder) {
    /// Phase id (`setup`, `build`, `test`, `init`, …) — the
    /// lowercase identifier callers passed as `Phase(name=...)`.
    #[starlark(attribute)]
    fn name<'v>(this: Value<'v>) -> anyhow::Result<String> {
        Ok(this.downcast_ref::<TaskPhase>().unwrap().name.clone())
    }

    /// Human-readable description (e.g. `"Build delivery targets"`),
    /// or `""` if unset.
    #[starlark(attribute)]
    fn description<'v>(this: Value<'v>) -> anyhow::Result<String> {
        Ok(this
            .downcast_ref::<TaskPhase>()
            .unwrap()
            .description
            .clone())
    }

    /// Duration in milliseconds. For closed phases this is the fixed
    /// recorded duration; for the live phase it's the elapsed time
    /// at the moment `current_phase()` was called.
    #[starlark(attribute)]
    fn duration_ms<'v>(this: Value<'v>) -> anyhow::Result<i64> {
        Ok(this.downcast_ref::<TaskPhase>().unwrap().duration_ms)
    }

    /// `True` only for the phase that was active when the runtime
    /// auto-closed it at task exit. Always `False` for the live
    /// phase and for phases closed via a normal `phase()` transition.
    #[starlark(attribute)]
    fn interrupted<'v>(this: Value<'v>) -> anyhow::Result<bool> {
        Ok(this.downcast_ref::<TaskPhase>().unwrap().interrupted)
    }

    /// Producer-supplied phase icon (e.g. `"🔨"`) from the input
    /// `Phase(emoji=...)`. `""` when unset.
    #[starlark(attribute)]
    fn emoji<'v>(this: Value<'v>) -> anyhow::Result<String> {
        Ok(this.downcast_ref::<TaskPhase>().unwrap().emoji.clone())
    }

    /// Producer-supplied display-label override from the input
    /// `Phase(display_name=...)`. Renderers use this verbatim when
    /// non-empty; when empty, they titlecase `name`.
    #[starlark(attribute)]
    fn display_name<'v>(this: Value<'v>) -> anyhow::Result<String> {
        Ok(this
            .downcast_ref::<TaskPhase>()
            .unwrap()
            .display_name
            .clone())
    }

    /// The id of the phase this one retries, from the input
    /// `Phase(retry_of=...)` (`build` for `build_retry_2`); empty for a
    /// phase that retries none.
    #[starlark(attribute)]
    fn retry_of<'v>(this: Value<'v>) -> anyhow::Result<String> {
        Ok(this.downcast_ref::<TaskPhase>().unwrap().retry_of.clone())
    }
}

impl TaskPhase {
    /// Construct a `TaskPhase` snapshot from a closed `PhaseRecord`.
    pub fn from_record(r: &PhaseRecord) -> Self {
        Self {
            name: r.name.clone(),
            description: r.description.clone(),
            duration_ms: r.duration.as_millis() as i64,
            interrupted: r.interrupted,
            emoji: r.emoji.clone(),
            display_name: r.display_name.clone(),
            retry_of: r.retry_of.clone(),
        }
    }

    /// Construct a `TaskPhase` snapshot from the live `CurrentPhase`,
    /// computing `duration_ms` against `now`.
    pub fn from_current(c: &CurrentPhase, now: Instant) -> Self {
        Self {
            name: c.name.clone(),
            description: c.description.clone(),
            duration_ms: now.duration_since(c.started_at).as_millis() as i64,
            interrupted: false,
            emoji: c.emoji.clone(),
            display_name: c.display_name.clone(),
            retry_of: c.retry_of.clone(),
        }
    }
}

/// Per-invocation task metadata exposed to AXL as `ctx.task`.
///
/// In addition to identity fields (kind, friendly_kind, group, name,
/// friendly_name, id), `TaskInfo` owns the task's timing state and a phase
/// log. The `kind` is the command being run (`build`, `test`, …) and
/// `friendly_kind` its human label (from `task(friendly_kind=...)`); the
/// `name` is the unique identity of *this* invocation (set via
/// `--task:name`, else auto-named) and `friendly_name` its human label
/// (from `--task:friendly-name`). AXL marks phase
/// boundaries via `ctx.task.phase(name, description=, emoji=,
/// display_name=, retry_of=)` (or via the higher-level `task_update(...,
/// phase=Phase(...))` wrapper in `lib/lifecycle.axl`); the runtime
/// reads `phases` and `started_at` after `_impl` returns to render
/// the "→ Completed" / "→ Failed" line with a phase breakdown.
///
/// A complex (`alloc_complex`) value because of the interior-mutable
/// `RefCell` fields holding `phases` and `current_phase`.
#[derive(Debug, ProvidesStaticType, Display, NoSerialize, Allocative)]
#[display("<TaskInfo>")]
pub struct TaskInfo {
    pub kind: String,
    pub friendly_kind: String,
    pub group: Vec<String>,
    pub name: String,
    pub friendly_name: String,
    pub task_id: String,

    #[allocative(skip)]
    pub started_at: Instant,
    #[allocative(skip)]
    pub phases: RefCell<Vec<PhaseRecord>>,
    #[allocative(skip)]
    pub current_phase: RefCell<Option<CurrentPhase>>,
    /// Whether the run was cancelled as the latest terminal status update
    /// went out: see [`Self::cancelled_reading`].
    #[allocative(skip)]
    terminal_cancelled: Cell<Option<bool>>,
    /// Status surfaces opened and not yet concluded by a terminal update.
    #[allocative(skip)]
    open_surfaces: Cell<u32>,
}

impl TaskInfo {
    /// Construct a fresh TaskInfo, stamping `started_at` to now. The
    /// `started_at` field is the authoritative bookend for total task
    /// wall time and the "init" phase synthesis on first `phase()` call.
    pub fn new(
        kind: String,
        friendly_kind: String,
        group: Vec<String>,
        name: String,
        friendly_name: String,
        task_id: String,
    ) -> Self {
        Self {
            kind,
            friendly_kind,
            group,
            name,
            friendly_name,
            task_id,
            started_at: Instant::now(),
            phases: RefCell::new(Vec::new()),
            current_phase: RefCell::new(None),
            terminal_cancelled: Cell::new(None),
            open_surfaces: Cell::new(0),
        }
    }

    /// Record that a phases handle opened a status surface, which its first
    /// terminal update concludes ([`Self::record_surface_concluded`]) or the
    /// handle's post-task hook does once the body has ended. Only the phases
    /// handle records one, through [`TaskInternals`].
    pub fn record_surface_opened(&self) {
        self.open_surfaces.set(self.open_surfaces.get() + 1);
    }

    /// Record that a surface's first terminal update concluded it.
    pub fn record_surface_concluded(&self) {
        self.open_surfaces
            .set(self.open_surfaces.get().saturating_sub(1));
    }

    /// Record whether the run was cancelled as a terminal status update went
    /// out: the reading that update carries to its surfaces. Every terminal
    /// update records one, a repeat on a concluded surface included, and a
    /// later reading replaces an earlier one. Only the phases handle records
    /// one, through [`TaskInternals`].
    pub fn record_terminal_reading(&self, cancelled: bool) {
        self.terminal_cancelled.set(Some(cancelled));
    }

    /// Whether the run reads as cancelled, as the runtime reads it once the
    /// body has ended. While a surface is still open, the root token in
    /// `signals` now: the post-task hook concludes that surface with this
    /// reading. Otherwise the reading of the last terminal status update, so
    /// the verdict agrees with what it told its surfaces, or the token now
    /// if no surface was ever opened. The token is read once a stop the
    /// signal handler already noted has reached it
    /// ([`crate::engine::cancellation::settle_noted_stop`]): a SIGTERM or
    /// Ctrl+C that also ended the child the body waited on can end the body
    /// before the watcher, on another thread, cancels the root.
    pub fn cancelled_reading(&self, signals: &crate::engine::cancellation::Signals) -> bool {
        let root = || {
            crate::engine::cancellation::settle_noted_stop(signals);
            signals.root().is_cancelled()
        };
        if self.open_surfaces.get() > 0 {
            return root();
        }
        self.terminal_cancelled.get().unwrap_or_else(root)
    }

    /// Close the active phase, if any. Idempotent — safe to call after
    /// `_impl` returns whether or not the task left a phase open.
    /// Records the entry with `interrupted = true` so renderers can
    /// distinguish "phase ended at task exit" (typically the failure
    /// phase on a non-zero exit) from "phase ended via a normal
    /// `phase()` transition".
    pub fn close_active_phase(&self) {
        let mut current = self.current_phase.borrow_mut();
        if let Some(active) = current.take() {
            self.phases.borrow_mut().push(PhaseRecord {
                name: active.name,
                description: active.description,
                duration: active.started_at.elapsed(),
                interrupted: true,
                emoji: active.emoji,
                display_name: active.display_name,
                retry_of: active.retry_of,
            });
        }
    }
}

unsafe impl<'v> Trace<'v> for TaskInfo {
    fn trace(&mut self, _tracer: &Tracer<'v>) {
        // No `Value<'v>` references stored — nothing to trace.
    }
}

impl<'v> AllocValue<'v> for TaskInfo {
    fn alloc_value(self, heap: Heap<'v>) -> Value<'v> {
        // `alloc_complex_no_freeze` is the right shape: TaskInfo's
        // RefCell fields aren't Sync (and don't need to be — Starlark
        // execution is single-threaded per task), and the value is
        // never frozen during its lifecycle.
        heap.alloc_complex_no_freeze(self)
    }
}

#[starlark_value(type = "TaskInfo")]
impl<'v> StarlarkValue<'v> for TaskInfo {
    fn get_methods() -> Option<&'static Methods> {
        static RES: MethodsStatic = MethodsStatic::new("task_info_methods", task_info_methods);
        Some(RES.methods())
    }
}

#[starlark_module]
fn task_info_methods(registry: &mut MethodsBuilder) {
    /// The kind of task — the command being run (e.g. `build`, `test`, `lint`).
    /// Derived from the snake_case export variable (or the `task(kind=...)`
    /// kwarg). Use `name` for the unique identity of this particular invocation.
    #[starlark(attribute)]
    fn kind<'v>(this: Value<'v>) -> anyhow::Result<String> {
        let info = this
            .downcast_ref::<TaskInfo>()
            .ok_or_else(|| anyhow::anyhow!("kind: receiver is not a TaskInfo"))?;
        Ok(info.kind.clone())
    }

    /// The human-readable display label for the task kind. Set via
    /// `task(friendly_kind=...)`; defaults to a Title-Cased form of `kind`.
    #[starlark(attribute)]
    fn friendly_kind<'v>(this: Value<'v>) -> anyhow::Result<String> {
        let info = this
            .downcast_ref::<TaskInfo>()
            .ok_or_else(|| anyhow::anyhow!("friendly_kind: receiver is not a TaskInfo"))?;
        Ok(info.friendly_kind.clone())
    }

    /// A short name uniquely identifying this task invocation. Set via
    /// `--task:name` on the CLI; defaults to `<kind>-<suffix>` so repeated
    /// invocations of the same kind in one pipeline stay distinct.
    #[starlark(attribute)]
    fn name<'v>(this: Value<'v>) -> anyhow::Result<String> {
        let info = this
            .downcast_ref::<TaskInfo>()
            .ok_or_else(|| anyhow::anyhow!("name: receiver is not a TaskInfo"))?;
        Ok(info.name.clone())
    }

    /// The human-readable label for this invocation. Set via
    /// `--task:friendly-name`; defaults to `name` verbatim.
    #[starlark(attribute)]
    fn friendly_name<'v>(this: Value<'v>) -> anyhow::Result<String> {
        let info = this
            .downcast_ref::<TaskInfo>()
            .ok_or_else(|| anyhow::anyhow!("friendly_name: receiver is not a TaskInfo"))?;
        Ok(info.friendly_name.clone())
    }

    /// The group(s) this task belongs to.
    #[starlark(attribute)]
    fn group<'v>(this: Value<'v>) -> anyhow::Result<Vec<String>> {
        let info = this
            .downcast_ref::<TaskInfo>()
            .ok_or_else(|| anyhow::anyhow!("group: receiver is not a TaskInfo"))?;
        Ok(info.group.clone())
    }

    /// A globally unique UUID v4 for this task invocation.
    /// Always auto-generated; use name for a short human-readable discriminator.
    #[starlark(attribute)]
    fn id<'v>(this: Value<'v>) -> anyhow::Result<String> {
        let info = this
            .downcast_ref::<TaskInfo>()
            .ok_or_else(|| anyhow::anyhow!("id: receiver is not a TaskInfo"))?;
        Ok(info.task_id.clone())
    }

    /// Task wall time so far in milliseconds (now - task spawn).
    /// Refreshed on every read; surface renderers use this for the
    /// "Task time" item in the status surface header.
    #[starlark(attribute)]
    fn elapsed_ms<'v>(this: Value<'v>) -> anyhow::Result<i64> {
        let info = this
            .downcast_ref::<TaskInfo>()
            .ok_or_else(|| anyhow::anyhow!("elapsed_ms: receiver is not a TaskInfo"))?;
        Ok(info.started_at.elapsed().as_millis() as i64)
    }

    /// Snapshot of closed phases as a `list[TaskPhase]`. The
    /// currently-active phase is NOT included — use `current_phase()`
    /// for that.
    ///
    /// Each `TaskPhase` is a snapshot (not a live view):
    /// `duration_ms`, `interrupted`, `emoji`, `display_name`, and
    /// `description` are captured at the moment `phases()` is called.
    ///
    /// Called as a method rather than an attribute because the list
    /// is freshly allocated on each call (Starlark attributes don't
    /// expose the heap).
    fn phases<'v>(this: Value<'v>, heap: Heap<'v>) -> anyhow::Result<Value<'v>> {
        let info = this
            .downcast_ref::<TaskInfo>()
            .ok_or_else(|| anyhow::anyhow!("phases: receiver is not a TaskInfo"))?;
        let phases = info.phases.borrow();
        let items: Vec<Value<'v>> = phases
            .iter()
            .map(|p| heap.alloc(TaskPhase::from_record(p)))
            .collect();
        Ok(heap.alloc(AllocList(items)))
    }

    /// The currently-active `TaskPhase`, or `None` if no phase is
    /// open (tasks that never called `task_update(..., phase=...)`
    /// see `None`).
    ///
    /// Returns a fresh snapshot per call — `duration_ms` is computed
    /// against `now`. Callers wanting a refreshed elapsed re-invoke
    /// the method.
    fn current_phase<'v>(this: Value<'v>, heap: Heap<'v>) -> anyhow::Result<NoneOr<Value<'v>>> {
        let info = this
            .downcast_ref::<TaskInfo>()
            .ok_or_else(|| anyhow::anyhow!("current_phase: receiver is not a TaskInfo"))?;
        let now = Instant::now();
        Ok(match info.current_phase.borrow().as_ref() {
            Some(c) => NoneOr::Other(heap.alloc(TaskPhase::from_current(c, now))),
            None => NoneOr::None,
        })
    }

    /// Mark a phase boundary.
    ///
    /// First call: synthesizes an "init" phase covering task spawn to
    /// now (so phase durations reconcile to total task time), then
    /// opens phase `name`.
    ///
    /// Subsequent call with a different name: closes the active phase
    /// (records its duration), opens a new one.
    ///
    /// Subsequent call with the same name (incl. the active phase): no-op.
    /// This makes it safe to pass `phase=` on bare data-refresh
    /// `task_update()` emits inside a streaming loop.
    ///
    /// `emoji` is an optional decoration string carried on the phase
    /// record. Surface renderers prefix it onto the phase label when
    /// non-empty (`🔨 Build`). Empty string when unset.
    ///
    /// `display_name` is an optional display-label override. When
    /// non-empty, renderers use it verbatim; when empty, they
    /// titlecase `name`. Use it when naive titlecasing reads oddly;
    /// regular underscore-separated identifiers (`bazel_query` →
    /// `Bazel query`) don't need it.
    ///
    /// `retry_of` is the id of the phase this one retries, or empty: the
    /// console then draws the theme's icon for that phase on this one's
    /// row of the verdict's breakdown, when the theme has none for this
    /// id.
    ///
    /// Same-name no-op calls don't update emoji, display_name or
    /// retry_of on the already-open phase: set them on the call that
    /// opens the phase.
    fn phase<'v>(
        this: Value<'v>,
        #[starlark(require = pos)] name: String,
        #[starlark(default = String::new())] description: String,
        #[starlark(default = String::new())] emoji: String,
        #[starlark(default = String::new())] display_name: String,
        #[starlark(default = String::new())] retry_of: String,
    ) -> anyhow::Result<NoneType> {
        let this = this
            .downcast_ref::<TaskInfo>()
            .ok_or_else(|| anyhow::anyhow!("phase: receiver is not a TaskInfo"))?;
        let mut current = this.current_phase.borrow_mut();
        let mut phases = this.phases.borrow_mut();
        let now = Instant::now();

        if current.is_none() && phases.is_empty() {
            // Synthetic "init" phase covers task spawn to now —
            // Aspect runtime startup, AXL eval, trait construction,
            // and any pre-first-phase task code in `_impl`. 🌱 is the
            // "sprout / first moment" cue; no display-name override —
            // renderers titlecase `init` to `Init`.
            phases.push(PhaseRecord {
                name: "init".to_string(),
                description: "Aspect runtime startup".to_string(),
                duration: now.duration_since(this.started_at),
                interrupted: false,
                emoji: "🌱".to_string(),
                display_name: String::new(),
                retry_of: String::new(),
            });
        } else if let Some(prev) = current.as_ref() {
            if prev.name == name {
                return Ok(NoneType);
            }
            phases.push(PhaseRecord {
                name: prev.name.clone(),
                description: prev.description.clone(),
                duration: now.duration_since(prev.started_at),
                interrupted: false,
                emoji: prev.emoji.clone(),
                display_name: prev.display_name.clone(),
                retry_of: prev.retry_of.clone(),
            });
        }
        *current = Some(CurrentPhase {
            name,
            description,
            started_at: now,
            emoji,
            display_name,
            retry_of,
        });
        Ok(NoneType)
    }
}

/// Terminal state returned by a task's `_impl` function. The runtime
/// reads it after `_impl` returns to render the closing bookend:
///
/// - `exit_code`  — the task's exit code (0 = pass, non-zero = fail).
/// - `text`       — short, plain-text conclusion appended to the
///                  bookend as `· <text>`. Omitted when empty.
/// - `flagged`    — when `True` and `exit_code == 0`, the bookend
///                  reads `✓ Flagged` instead of `✓ Passed`. Ignored
///                  on non-zero exit (failure dominates).
/// - `message`    — why the task ended, printed on its own line before
///                  the bookend: `ERROR:` on a non-zero exit, `WARNING:`
///                  when flagged, `INFO:` otherwise. The same rendering
///                  `ctx.std.process.exit(code, message)` gets, so a
///                  refusal reads the same whether `_impl` returns it or
///                  a nested helper raises it.
/// - `cancelled`  - set by the runtime on the conclusion post-task hooks
///                  get: the run was cancelled by the time its last
///                  terminal status update went out (or its body ended, if
///                  none did or a status surface was still open) and it
///                  failed, other than by an error, which
///                  the verdict reads as `Cancelled`. Always `False` on one
///                  a task constructs.
/// - `verdict`    - read-only: `passed`, `flagged` or `failed` (a cancelled
///                  run's too), as the closing verdict's template context
///                  has it ([`verdict_name`]).
///
/// Tasks may instead return a bare `int` (treated as `TaskConclusion(
/// exit_code=int)`) when they have nothing more to say than the
/// numeric exit. `int` and `TaskConclusion` are the only accepted
/// return types.
#[derive(Debug, Clone, ProvidesStaticType, Display, NoSerialize, Allocative)]
#[display(
    "<TaskConclusion exit_code={} text={:?} flagged={} message={:?} cancelled={}>",
    exit_code,
    text,
    flagged,
    message,
    cancelled
)]
pub struct TaskConclusion {
    pub exit_code: i32,
    pub text: String,
    pub flagged: bool,
    pub message: Option<String>,
    pub cancelled: bool,
}

/// The closing verdict's name for a run that exited non-zero (`failed`) or
/// not, was `flagged` and `cancelled`: `failed` for a cancelled run or a
/// non-zero exit, else `flagged` or `passed`. The one mapping the closing
/// line, its template context and `TaskConclusion.verdict` share.
pub fn verdict_name(failed: bool, flagged: bool, cancelled: bool) -> &'static str {
    match (cancelled || failed, flagged) {
        (true, _) => "failed",
        (false, true) => "flagged",
        (false, false) => "passed",
    }
}

impl TaskConclusion {
    /// `passed`, `flagged` or `failed` (a cancelled run's too), as the
    /// runtime's closing verdict reads it ([`verdict_name`]).
    pub fn verdict(&self) -> &'static str {
        verdict_name(self.exit_code != 0, self.flagged, self.cancelled)
    }
}

starlark_simple_value!(TaskConclusion);

#[starlark_value(type = "TaskConclusion")]
impl<'v> StarlarkValue<'v> for TaskConclusion {
    fn get_methods() -> Option<&'static Methods> {
        static RES: MethodsStatic =
            MethodsStatic::new("task_conclusion_methods", task_conclusion_methods);
        Some(RES.methods())
    }
}

#[starlark_module]
fn task_conclusion_methods(registry: &mut MethodsBuilder) {
    /// The task's exit code (0 = pass, non-zero = fail).
    #[starlark(attribute)]
    fn exit_code<'v>(this: Value<'v>) -> anyhow::Result<i32> {
        Ok(this.downcast_ref::<TaskConclusion>().unwrap().exit_code)
    }

    /// Short, plain-text terminal summary appended to the bookend as
    /// `· <text>`. `""` when no conclusion was supplied.
    #[starlark(attribute)]
    fn text<'v>(this: Value<'v>) -> anyhow::Result<String> {
        Ok(this.downcast_ref::<TaskConclusion>().unwrap().text.clone())
    }

    /// `True` when this task should render as `✓ Flagged` instead of
    /// `✓ Passed` (only when `exit_code == 0`; ignored otherwise).
    #[starlark(attribute)]
    fn flagged<'v>(this: Value<'v>) -> anyhow::Result<bool> {
        Ok(this.downcast_ref::<TaskConclusion>().unwrap().flagged)
    }

    /// Why the task ended, or `None`. Printed on its own line before the
    /// bookend with a severity matching the exit code.
    #[starlark(attribute)]
    fn message<'v>(this: Value<'v>) -> anyhow::Result<NoneOr<String>> {
        Ok(NoneOr::from_option(
            this.downcast_ref::<TaskConclusion>()
                .unwrap()
                .message
                .clone(),
        ))
    }

    /// `True` on the conclusion post-task hooks get when the run was
    /// cancelled (Ctrl+C, a signal, or AXL) by the time its last terminal
    /// status update went out, or its body ended if none did or a status
    /// surface was still open, and it failed, other than by an error: the
    /// verdict reads `Cancelled`. A cancelled run that exits 0 is not. Read
    /// this rather than `ctx.cancellation.root.cancelled`, which a later
    /// cancel can still change.
    #[starlark(attribute)]
    fn cancelled<'v>(this: Value<'v>) -> anyhow::Result<bool> {
        Ok(this.downcast_ref::<TaskConclusion>().unwrap().cancelled)
    }

    /// `"passed"`, `"flagged"` or `"failed"` (a cancelled run's too), as
    /// the closing verdict's template context has it.
    #[starlark(attribute)]
    fn verdict<'v>(this: Value<'v>) -> anyhow::Result<&'static str> {
        Ok(this.downcast_ref::<TaskConclusion>().unwrap().verdict())
    }
}

/// What only the `@aspect` builtins may do to the running task, handed out
/// by `__builtins__.task_internals()` to a module the runtime loaded from
/// them. The phases handle keeps it in a private global, so a task, hook
/// or config can never record a reading of its own.
#[derive(Debug, Display, ProvidesStaticType, NoSerialize, Allocative)]
#[display("<TaskInternals>")]
pub struct TaskInternals;

starlark_simple_value!(TaskInternals);

#[starlark_value(type = "TaskInternals")]
impl<'v> StarlarkValue<'v> for TaskInternals {
    fn get_methods() -> Option<&'static Methods> {
        static RES: MethodsStatic =
            MethodsStatic::new("task_internals_methods", task_internals_methods);
        Some(RES.methods())
    }
}

#[starlark_module]
fn task_internals_methods(registry: &mut MethodsBuilder) {
    /// Record that a phases handle opened a status surface on the running
    /// task ([`TaskInfo::record_surface_opened`]). Does nothing outside a
    /// task body.
    fn record_surface_opened<'v>(
        #[allow(unused)] this: Value<'v>,
        eval: &mut starlark::eval::Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<NoneType> {
        if let Some(info) = running_task(eval) {
            info.record_surface_opened();
        }
        Ok(NoneType)
    }

    /// Record that a surface's first terminal update concluded it, on the
    /// running task ([`TaskInfo::record_surface_concluded`]). Does nothing
    /// outside a task body.
    fn record_surface_concluded<'v>(
        #[allow(unused)] this: Value<'v>,
        eval: &mut starlark::eval::Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<NoneType> {
        if let Some(info) = running_task(eval) {
            info.record_surface_concluded();
        }
        Ok(NoneType)
    }

    /// Record `cancelled`, whether the run was cancelled as a terminal status
    /// update went out, on the running task
    /// ([`TaskInfo::record_terminal_reading`]). Does nothing outside a task
    /// body.
    fn record_terminal_update<'v>(
        #[allow(unused)] this: Value<'v>,
        #[starlark(require = pos)] cancelled: bool,
        eval: &mut starlark::eval::Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<NoneType> {
        if let Some(info) = running_task(eval) {
            info.record_terminal_reading(cancelled);
        }
        Ok(NoneType)
    }
}

/// The `TaskInfo` of the task `eval` runs, if it runs one.
fn running_task<'v, 'a>(eval: &'a starlark::eval::Evaluator<'v, '_, '_>) -> Option<&'a TaskInfo> {
    crate::engine::module_values::task_context(eval)
        .and_then(|ctx| ctx.downcast_ref::<crate::engine::task_context::TaskContext>())
        .and_then(|ctx| ctx.task.downcast_ref::<TaskInfo>())
}

#[starlark_module]
pub fn register_globals(globals: &mut starlark::environment::GlobalsBuilder) {
    /// Construct a `TaskConclusion` to return from `_impl`. Carries the
    /// task's terminal state to the runtime: exit code, optional
    /// conclusion text (rendered as `· <text>` on the bookend), optional
    /// `flagged` flag (passing-with-warning), and an optional `message`
    /// saying why the task ended, printed before the bookend as an
    /// `ERROR:` line on a non-zero exit (`WARNING:` when flagged, `INFO:`
    /// otherwise). `return TaskConclusion(exit_code = 1, message = ...)`
    /// renders exactly like `ctx.std.process.exit(1, ...)`.
    ///
    /// `_impl` may return either a bare `int` (treated as
    /// `TaskConclusion(exit_code=int)`) or a `TaskConclusion`.
    #[starlark(as_type = TaskConclusion)]
    fn TaskConclusion(
        #[starlark(require = named)] exit_code: i32,
        #[starlark(require = named, default = String::new())] text: String,
        #[starlark(require = named, default = false)] flagged: bool,
        #[starlark(require = named, default = NoneOr::None)] message: NoneOr<String>,
    ) -> anyhow::Result<TaskConclusion> {
        Ok(TaskConclusion {
            exit_code,
            text,
            flagged,
            message: message.into_option(),
            cancelled: false,
        })
    }
}

#[cfg(test)]
mod tests {
    /// The runtime reads the last terminal update's reading, whatever the
    /// token says by then, and the token itself when no update went out.
    #[test]
    fn the_last_terminal_reading_decides() {
        let signals = crate::engine::cancellation::Signals::new();
        let info = super::TaskInfo::new(
            "t".into(),
            "t".into(),
            vec![],
            "t".into(),
            "t".into(),
            "id".into(),
        );
        assert!(!info.cancelled_reading(&signals), "no update, no cancel");
        signals.root().cancel();
        assert!(info.cancelled_reading(&signals), "no update: the token now");
        info.record_terminal_reading(false);
        assert!(
            !info.cancelled_reading(&signals),
            "an update before the cancel"
        );
        info.record_terminal_reading(true);
        assert!(
            info.cancelled_reading(&signals),
            "a later update replaces it"
        );
    }

    /// While a surface is still open at body end, the token decides, as the
    /// post-task hook concludes that surface with the same reading.
    #[test]
    fn an_open_surface_takes_the_token_at_body_end() {
        let signals = crate::engine::cancellation::Signals::new();
        let info = super::TaskInfo::new(
            "t".into(),
            "t".into(),
            vec![],
            "t".into(),
            "t".into(),
            "id".into(),
        );
        info.record_surface_opened();
        info.record_terminal_reading(false);
        info.record_surface_concluded();
        info.record_surface_opened();
        signals.root().cancel();
        assert!(
            info.cancelled_reading(&signals),
            "the second surface is open"
        );
        info.record_terminal_reading(false);
        info.record_surface_concluded();
        assert!(!info.cancelled_reading(&signals), "every surface concluded");
        info.record_terminal_reading(true);
        assert!(
            info.cancelled_reading(&signals),
            "a repeat update's reading"
        );
    }

    /// Only the `@aspect` builtins can record a reading: user code reaches
    /// neither `__builtins__.task_internals()` as its module loads nor from a
    /// task body.
    #[test]
    fn user_code_cannot_reach_task_internals() {
        let want = "only available to the @aspect builtins";
        let err = crate::test::eval("__builtins__.task_internals()")
            .check()
            .expect_err("a user module is refused");
        assert!(err.to_string().contains(want), "{err}");
        let err = crate::test::eval(
            r#"
def _impl(ctx):
    __builtins__.task_internals().record_terminal_update(False)
    return 1

t = task(implementation = _impl)
"#,
        )
        .run_task(0)
        .expect_err("a task body is refused");
        assert!(format!("{err:#}").contains(want), "{err:#}");
    }

    /// The verdict reads as the runtime's closing line does: a cancel over
    /// everything, then a non-zero exit, then `flagged`.
    #[test]
    fn verdict_follows_the_closing_line() {
        let conclusion = |exit_code, flagged, cancelled| super::TaskConclusion {
            exit_code,
            text: String::new(),
            flagged,
            message: None,
            cancelled,
        };
        for (exit, flagged, cancelled, verdict) in [
            (0, false, false, "passed"),
            (0, true, false, "flagged"),
            (1, true, false, "failed"),
            (1, false, false, "failed"),
            (130, false, true, "failed"),
        ] {
            let c = conclusion(exit, flagged, cancelled);
            assert_eq!(c.verdict(), verdict, "{exit} {flagged} {cancelled}");
        }
    }

    #[test]
    fn return_int_runs_to_completion() {
        let exit = crate::test::eval(
            r#"
def _impl(ctx):
    return 0

Test = task(implementation = _impl)
"#,
        )
        .run_task(0)
        .expect("run_task");
        assert_eq!(exit, Some(0));
    }

    #[test]
    fn return_task_conclusion_passed() {
        let exit = crate::test::eval(
            r#"
def _impl(ctx):
    return TaskConclusion(exit_code = 0, text = "12 files processed")

Test = task(implementation = _impl)
"#,
        )
        .run_task(0)
        .expect("run_task");
        assert_eq!(exit, Some(0));
    }

    #[test]
    fn return_task_conclusion_flagged() {
        let exit = crate::test::eval(
            r#"
def _impl(ctx):
    return TaskConclusion(
        exit_code = 0,
        text = "reformatted 12 files",
        flagged = True,
    )

Test = task(implementation = _impl)
"#,
        )
        .run_task(0)
        .expect("run_task");
        assert_eq!(exit, Some(0));
    }

    #[test]
    fn return_task_conclusion_with_message() {
        let exit = crate::test::eval(
            r#"
def _impl(ctx):
    conclusion = TaskConclusion(exit_code = 1, message = "Provide a target.")
    if conclusion.message != "Provide a target.":
        fail("message attribute did not round-trip")
    if TaskConclusion(exit_code = 0).message != None:
        fail("message should default to None")
    return conclusion

Test = task(implementation = _impl)
"#,
        )
        .run_task(0)
        .expect("run_task");
        assert_eq!(exit, Some(1));
    }

    #[test]
    fn return_task_conclusion_failed() {
        let exit = crate::test::eval(
            r#"
def _impl(ctx):
    return TaskConclusion(exit_code = 1, text = "3 errors, 8 warnings")

Test = task(implementation = _impl)
"#,
        )
        .run_task(0)
        .expect("run_task");
        assert_eq!(exit, Some(1));
    }

    #[test]
    fn return_task_conclusion_empty_text_with_flag() {
        let exit = crate::test::eval(
            r#"
def _impl(ctx):
    return TaskConclusion(exit_code = 0, flagged = True)

Test = task(implementation = _impl)
"#,
        )
        .run_task(0)
        .expect("run_task");
        assert_eq!(exit, Some(0));
    }

    // Sanity-check that the starlark `enum()` builtin (used by
    // `lifecycle.Status` to validate task_update's `status` arg) is
    // wired into the runtime and raises on invalid values with a
    // useful error message.
    #[test]
    fn enum_builtin_validates_values() {
        let err = crate::test::eval(
            r#"
Status = enum("running", "warning", "passed", "failed")
def _impl(ctx):
    Status("warned")  # typo — not a member; should raise
    return 0

Test = task(implementation = _impl)
"#,
        )
        .run_task(0)
        .expect_err("expected invalid enum value to raise");
        let msg = err.to_string();
        assert!(
            msg.contains("warned"),
            "error should mention the bad value, got: {msg}",
        );
    }
}
