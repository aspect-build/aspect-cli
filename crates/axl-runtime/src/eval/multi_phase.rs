use crate::engine::history::TaskStart as HistoryTaskStart;
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::anyhow;
use starlark::environment::{FrozenModule, Module};
use starlark::eval::Evaluator;
use starlark::values::{Heap, Value, ValueLike};
use uuid::Uuid;

use crate::banner;
use crate::ci::on_recognized_ci;
use crate::console::{Console, Host, Slot, TaskIdentity};
use crate::diag;
use crate::engine::arguments::Arguments;
use crate::engine::bazel::{Bazel, ClaimCheck};
use crate::engine::cancellation::Signals;
use crate::engine::cell_width;
use crate::engine::config_context::ConfigContext;
use crate::engine::console as console_value;
use crate::engine::feature::{Feature, FeatureLike, FrozenFeature};
use crate::engine::feature_context::FeatureContext;
use crate::engine::feature_map::FeatureMap;
use crate::engine::passthrough;
use crate::engine::task::{FrozenTask, Registration, Task, TaskLike};
use crate::engine::task_context::TaskContext;
use crate::engine::task_group::TaskGroupInfo;
use crate::engine::task_hooks::{self, TaskHooks};
use crate::engine::task_info::PhaseRecord;
use crate::engine::task_info::TaskInfo;
use crate::engine::task_map::TaskMap;
use crate::engine::telemetry::{self, ExporterSpec, Telemetry};
use crate::engine::r#trait::TraitInstance;
use crate::engine::trait_map::TraitMap;
use crate::eval::error::EvalError;
use crate::eval::exit::TaskExit;
use crate::eval::load::AxlLoader;
use crate::eval::outcome::{Ending, Outcome};
use crate::eval::task::FrozenTaskModuleLike;
use crate::module::{AXL_BUILTIN_MODULE_NAME, AXL_MODULE_FILE, Mod, UseKind};

/// Where in the CLI's own module its internal tasks are defined: run by the
/// CLI itself, never by name (`TaskMap::insert_internal`).
const INTERNAL_TASKS_DIR: &str = "private/task/";

/// Whether `label`, a `use_task` of `scope`, defines internal tasks: the
/// builtin module's, under [`INTERNAL_TASKS_DIR`].
fn internal_task_file(scope: &Mod, label: &str) -> bool {
    !scope.is_root()
        && scope.name == AXL_BUILTIN_MODULE_NAME
        && label.starts_with(INTERNAL_TASKS_DIR)
}

/// `(open, reset)` for `role` of `palette` on a console line, both empty when
/// color is off or the role has no styling. The opening "Running" line takes
/// `highlight`, as AXL's phase lines do, and the closing verdict
/// `label.success`, `label.warning` or `label.error`. `color` is
/// [`crate::console::Console::color`].
fn role_style(palette: &aspect_theme::Palette, role: &str, color: bool) -> (String, &'static str) {
    let open = if color {
        palette.sgr(role)
    } else {
        String::new()
    };
    let reset = if open.is_empty() {
        ""
    } else {
        aspect_theme::RESET
    };
    (open, reset)
}

/// The task label for the runtime's opening "Running …" and closing
/// "Passed/Failed …" bookend lines. Reads the CI environment; see
/// [`task_label_for`] for the pure decision.
fn task_label(group: &[String], kind: &str, name: &str, name_meaningful: bool) -> String {
    task_label_for(group, kind, name, name_meaningful, on_recognized_ci())
}

/// The command path shown to the user: the task's group(s) and kind joined by
/// spaces, matching the CLI invocation (`aspect auth configure`). A top-level
/// task (no group) is just its kind (`build`).
fn task_command_path(group: &[String], kind: &str) -> String {
    if group.is_empty() {
        kind.to_string()
    } else {
        format!("{} {}", group.join(" "), kind)
    }
}

/// CLI prefix of the builtin feature whose args select the terminal surface.
const CONSOLE_FEATURE: &str = "console";

/// Pure core of [`task_label`], env-injected for testing.
///
/// The task is identified by its command path (`<group…> <kind>`, space-joined
/// to match what the user typed — `auth configure`). When the name carries
/// information beyond the kind, mirror the CI status surfaces: lead with the name
/// and bracket the path as extra context (`<name> [<path>]`). That's the case
/// when the name differs from the kind AND either it's meaningful (an explicit
/// `--task:name` / CI-job-derived name) or we're on CI (where the name is part of
/// the status-check identity). For a bare local run the name is a
/// `<kind>-<random-suffix>` placeholder that reads as noise, so show just
/// `<path> task`.
fn task_label_for(
    group: &[String],
    kind: &str,
    name: &str,
    name_meaningful: bool,
    on_ci: bool,
) -> String {
    let path = task_command_path(group, kind);
    if name != kind && (name_meaningful || on_ci) {
        format!("{name} [{path}]")
    } else {
        format!("{path} task")
    }
}

/// What a startup phase was loading an AXL file for, and so what its failure
/// costs. Carried on [`AxlFileFailure`] because the phase is the only thing
/// that knows: the file itself looks the same whichever way it was reached.
///
/// The wording shown to the user is the caller's — `aspect-cli`'s `main` turns
/// a role into the clause its `warning:` line ends with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AxlFileRole {
    /// A discovered `.aspect/*.axl` script, or a `use_task(...)` reference.
    /// Either way only tasks are registered out of it.
    Tasks,
    /// A `use_feature(...)` reference.
    Feature,
    /// One file reached both ways, so its absence costs both.
    TasksAndFeature,
    /// A `config.axl`.
    Config,
}

impl AxlFileRole {
    /// The role of a file reached two ways, both of which its failure costs.
    ///
    /// Collapsing every disagreement to [`Self::TasksAndFeature`] is exact
    /// because that is the only disagreement reachable: phase 1 records
    /// [`Self::Tasks`] and [`Self::Feature`], phase 2 only [`Self::Config`],
    /// and each phase accumulates into its own list — so `Config` never meets
    /// either of the others, however many modules name the same path.
    fn merged(self, other: Self) -> Self {
        if self == other {
            self
        } else {
            Self::TasksAndFeature
        }
    }
}

/// An AXL file that failed during startup evaluation, recorded instead of
/// raised.
///
/// Phases 1 and 2 collect these so one unloadable file costs only what that
/// file defines. Whoever drove the phase decides what a non-empty list means,
/// but ignoring a non-empty one hides a real error — it is never "empty and
/// fine".
///
/// A [`TaskExit`] is deliberately *not* one of these; see
/// [`MultiPhaseEval::ends_the_run`].
#[derive(Debug)]
pub struct AxlFileFailure {
    /// Absolute path of the `.axl` file that failed.
    pub path: PathBuf,
    /// What the file was being loaded for when it failed.
    pub role: AxlFileRole,
    pub error: EvalError,
}

/// What a tolerant startup phase came back with.
///
/// The two fields travel together because both have to be reported. `ended`
/// is what the run must end on whatever the command; `files` is what the
/// phase had already recorded on the way to it, and a typo recorded before a
/// `ctx.std.process.exit()` gate fired is still a typo the user needs to
/// hear about. Raising `ended` on its own would drop those, which is the
/// silence this whole tolerance exists to avoid.
#[derive(Debug, Default)]
pub struct PhaseFailures {
    /// Files that failed without ending the run.
    pub files: Vec<AxlFileFailure>,
    /// The error that ended the phase early, if one did. Nothing after it in
    /// the phase ran, so `files` is only what came before.
    pub ended: Option<EvalError>,
}

impl PhaseFailures {
    /// Whether the phase came back with nothing to report.
    pub fn is_empty(&self) -> bool {
        self.files.is_empty() && self.ended.is_none()
    }
}

/// Wrapper around a live Starlark Module heap.
///
/// All three evaluation phases share this heap so `Value<'v>` references
/// are valid across phase boundaries without freeze/thaw cycles.
pub struct ModuleEnv<'v>(pub(crate) Module<'v>);

impl<'v> ModuleEnv<'v> {
    /// Run a closure with a fresh module heap, hiding the heap lifetime from the caller.
    pub fn with<R, E>(func: impl for<'a> FnOnce(&ModuleEnv<'a>) -> Result<R, E>) -> Result<R, E> {
        Module::with_temp_heap(|m| func(&ModuleEnv(m)))
    }

    pub fn heap(&self) -> Heap<'v> {
        self.0.heap()
    }
}

/// Multi-phase Starlark evaluator with one shared Module heap.
///
/// Phases:
/// 1. `eval`                        — load task and feature scripts; inserts
///                                    discovered `Task` and `Feature` values
///                                    into `self.tasks` / `self.features` on
///                                    the shared heap.
/// 2. `execute_configs`             — run config.axl files; mutations visible
///                                    via shared heap.
/// 3. `execute_features_with_args`  — run enabled feature implementations.
/// 4. `execute_tasks_with_args`     — call the selected task implementation.
///
/// Phases 1 and 2 report an unloadable file as an [`AxlFileFailure`] rather
/// than stopping, so one bad `.aspect/*.axl` costs only what that file
/// defines; every later phase still fails outright. Phase 2 therefore runs
/// even when Phase 1 recorded a failure — the tolerance is per file, not per
/// phase.
pub struct MultiPhaseEval<'v, 'l, 'm> {
    env: &'l ModuleEnv<'v>,
    loader: &'l AxlLoader<'m>,
    /// Global task map on the shared heap. Eagerly allocated empty in `new()`;
    /// Phase 1 inserts each discovered task; `ctx.tasks.add(...)` may insert more
    /// during Phase 2.
    tasks: Value<'v>,
    /// Global feature map on the shared heap. Eagerly allocated empty in `new()`;
    /// Phase 1 inserts each discovered feature.
    features: Value<'v>,
    /// The run's one trait map on the shared heap, eagerly allocated empty
    /// in `new()`: `ctx.traits` for configs, features and the task. Any
    /// trait type's instance is created in it on first access.
    trait_map_value: Value<'v>,
    /// Telemetry handle allocated on the heap and shared between
    /// ConfigContext and FeatureContext as `ctx.telemetry`. The runtime
    /// drains exporter specs out of it (via `drain_exporters`) after phase 3.
    telemetry_value: Value<'v>,
    /// The run's `TaskHooks`, shared by ConfigContext, FeatureContext, and
    /// TaskContext as `ctx.hooks`; phase 4 runs what was registered into it.
    hooks_value: Value<'v>,
    /// The `task_group()` declarations Phases 1 and 2 discovered, in
    /// discovery order.
    task_groups: RefCell<Vec<TaskGroupInfo>>,
    /// Whether phase 1 loads the CLI's internal task files
    /// ([`Self::load_internal_tasks`]).
    internal_tasks: bool,
}

impl<'v, 'l, 'm> MultiPhaseEval<'v, 'l, 'm> {
    pub fn new(env: &'l ModuleEnv<'v>, loader: &'l AxlLoader<'m>) -> Self {
        let heap = env.heap();
        MultiPhaseEval {
            env,
            loader,
            tasks: heap.alloc(TaskMap::new()),
            features: heap.alloc(FeatureMap::new()),
            trait_map_value: heap.alloc(TraitMap::new()),
            telemetry_value: Telemetry::alloc(heap, loader.env.telemetry.clone()),
            hooks_value: TaskHooks::alloc(heap),
            task_groups: RefCell::new(Vec::new()),
            internal_tasks: true,
        }
    }

    /// Whether phase 1 loads the CLI's internal task files (those under
    /// [`INTERNAL_TASKS_DIR`] of the builtin module, [`internal_task_file`]):
    /// loaded unless told otherwise, and best left out by a caller that knows
    /// it will not run them, as their files (and all they load) cost the
    /// start of every command. Set before [`Self::eval`].
    pub fn load_internal_tasks(&mut self, load: bool) {
        self.internal_tasks = load;
    }

    /// Whether `label`, a `use_task` of `scope`, is a file
    /// [`Self::eval`] leaves out ([`Self::load_internal_tasks`]).
    fn skips(&self, scope: &Mod, label: &str) -> bool {
        !self.internal_tasks && internal_task_file(scope, label)
    }

    /// Drain exporter specs collected from `ctx.telemetry.exporters.add(...)`
    /// during phases 2-3. Intended to be called once, after
    /// `execute_features_with_args` completes and before phase 4 begins.
    pub fn drain_exporters(&self) -> Vec<ExporterSpec> {
        let specs = telemetry::drain_exporters(self.telemetry_value);
        self.loader.env.telemetry.set_exported(&specs);
        specs
    }

    fn heap(&self) -> Heap<'v> {
        self.env.0.heap()
    }

    /// Load and evaluate an AXL file via AxlLoader (per-file frozen module).
    /// The loader manages caching, cycle detection, and the module-scope stack.
    #[tracing::instrument(level = "debug", skip_all, fields(path = %abs_path.display()))]
    fn eval_file(&self, scope: &'m Mod, abs_path: &Path) -> Result<FrozenModule, EvalError> {
        self.loader.eval_module(scope, abs_path)
    }

    /// Phase 1: evaluate the modules' `use_task` and `use_feature` files,
    /// then the workspace's discovered scripts and its own entries.
    ///
    /// Each file is loaded into its own frozen module (via `AxlLoader::eval_module`).
    /// `FrozenTask` and `FrozenFeature` values discovered in those modules are
    /// inserted into `self.tasks` and `self.features` on the shared heap.
    ///
    /// `modules`, in the order given (`aspect-cli` passes the builtin
    /// `@aspect` module first, then the dependencies), load before the
    /// workspace's own files: its discovered `scripts`, then the root
    /// module's `use_task` and `use_feature` entries. So `ctx.tasks` lists
    /// the builtin tasks first, a task that clashes with one of a module's
    /// is the later definition, the workspace's, and a stop while a
    /// workspace file loads finds every module's tasks already registered.
    ///
    /// Files are read and parsed ahead of their evaluation on worker threads
    /// (see `eval::prefetch`); evaluation itself stays on this thread.
    /// Phase 2 does not do this: a config can write a file a later one
    /// loads.
    ///
    /// A file that cannot be loaded does not stop the phase: it comes back as
    /// an [`AxlFileFailure`] and only the tasks and features *it* declares are
    /// missing, so the rest of the surface is still discovered. That is what
    /// keeps a typo in one `.aspect/*.axl` file from costing the user every
    /// `aspect` command, `aspect help` included. A file registers its tasks
    /// only once every symbol it was asked for has checked out, so a file that
    /// fails contributes nothing to the shared heap — not even the symbols
    /// that were fine.
    ///
    /// An error that must end the run whatever the command comes back as
    /// [`PhaseFailures::ended`] — see [`Self::ends_the_run`]. It does not cut
    /// this phase short: every script is still loaded, so one pass reports
    /// every typo, not just those in files that load before the ending one.
    ///
    /// A caller that needs the whole surface must treat a non-empty return as
    /// the failure it is — `aspect-cli`'s `main` holds the policy for which
    /// commands may run degraded, and [`crate::test::EvalBuilder`] raises the
    /// first failure so an AXL test still fails on a bad snippet.
    #[tracing::instrument(skip_all)]
    pub fn eval(
        &mut self,
        scripts: &[PathBuf],
        root_mod: &'m Mod,
        modules: &'m Vec<Mod>,
    ) -> PhaseFailures {
        let mut out = PhaseFailures::default();

        let this = &*self;
        let prefetch_roots = |r#mod: &'m Mod| {
            r#mod
                .uses
                .iter()
                .filter(move |u| match u.kind {
                    UseKind::Task => !this.skips(r#mod, &u.label),
                    UseKind::Feature => true,
                    UseKind::GenerateLanguage => false,
                })
                .map(move |u| (r#mod, u.path.clone()))
        };
        let roots = modules
            .iter()
            .flat_map(prefetch_roots)
            .chain(scripts.iter().map(|path| (root_mod, path.clone())))
            .chain(prefetch_roots(root_mod))
            .collect();
        let loader = self.loader;
        loader.with_prefetch(roots, || {
            for r#mod in modules {
                self.eval_module_uses(r#mod, &mut out);
            }
            for path in scripts {
                if let Err(error) = self.eval_script_tasks(root_mod, path) {
                    self.record(&mut out, path, AxlFileRole::Tasks, error);
                }
            }
            self.eval_module_uses(root_mod, &mut out);
        });

        out
    }

    /// Register what `r#mod`'s `use_task` and `use_feature` entries name,
    /// recording each file that fails into `out`. The `use_task` files load
    /// in declaration order, then the `use_feature` files.
    fn eval_module_uses(&self, r#mod: &'m Mod, out: &mut PhaseFailures) {
        for u in r#mod.uses(UseKind::Task) {
            if self.skips(r#mod, &u.label) {
                continue;
            }
            if let Err(error) = self.eval_used_tasks(r#mod, &u.path, &u.label, &u.symbols) {
                self.record(out, &u.path, AxlFileRole::Tasks, error);
            }
        }
        for u in r#mod.uses(UseKind::Feature) {
            if let Err(error) = self.eval_used_features(r#mod, &u.path, &u.symbols) {
                self.record(out, &u.path, AxlFileRole::Feature, error);
            }
        }
    }

    /// Record one file's failure: an error that [`Self::ends_the_run`] goes to
    /// [`PhaseFailures::ended`], first one winning, and anything else onto the
    /// file list under the `role` it was being loaded for.
    ///
    /// The file list holds one entry per path and diagnostic, not one per
    /// reference. A `MODULE.aspect` may name the same file twice — `use_task`
    /// and `use_feature` on one path — and a file that does not parse fails
    /// identically each time; the user needs to hear that once, with both
    /// roles folded into what its absence costs. A *different* diagnostic for
    /// the same path is a second thing to fix and is kept.
    ///
    /// Returns whether an ending error has now been seen, which is Phase 2's
    /// cue to stop. The two phases answer that differently on purpose. Phase 1
    /// keeps loading: the files it has yet to read may hold typos of their own,
    /// and reporting them all in one pass is the point of the tolerance.
    /// Phase 2 stops: a config body has a `ctx` and can write files and send
    /// requests, and running more of them after an author's `exit()` would be
    /// doing the work that exit exists to prevent.
    fn record(
        &self,
        out: &mut PhaseFailures,
        path: &Path,
        role: AxlFileRole,
        error: EvalError,
    ) -> bool {
        if self.ends_the_run(&error) {
            out.ended.get_or_insert(error);
        } else if let Some(seen) = out
            .files
            .iter_mut()
            .find(|f| f.path == path && f.error.to_string() == error.to_string())
        {
            seen.role = seen.role.merged(role);
        } else {
            out.files.push(AxlFileFailure {
                path: path.to_path_buf(),
                role,
                error,
            });
        }
        out.ended.is_some()
    }

    /// Whether `error` is somebody's decision to end the run rather than a
    /// file that would not load: `ctx.std.process.exit(code, message)`, an
    /// error value whose type was declared `traceback = False`, or a wait cut
    /// short by Ctrl-C.
    ///
    /// Such an error carries the code and message the run is meant to end
    /// with, so it keeps propagating past the per-file tolerance. Recording it
    /// instead would turn a deliberate gate — a `config.axl` that exits with
    /// "this repo requires a newer aspect CLI" — into a warning on exactly the
    /// commands someone runs to check their setup, and would print the
    /// traceback that [`TaskExit`] exists to suppress.
    fn ends_the_run(&self, error: &EvalError) -> bool {
        TaskExit::from_eval_error(error, &self.loader.env.signals).is_some()
    }

    /// Register every task and `task_group()` declaration a discovered script
    /// exports. One unit of Phase 1's per-file fault tolerance; see
    /// [`Self::eval`].
    fn eval_script_tasks(&self, scope: &'m Mod, path: &Path) -> Result<(), EvalError> {
        let frozen = self.eval_file(scope, path)?;
        let symbols: Vec<String> = frozen
            .tasks()
            .into_iter()
            .chain(frozen.task_groups())
            .collect();
        self.register_tasks(
            scope,
            Registration::Exported(path.to_path_buf()),
            &frozen,
            symbols.iter().map(String::as_str),
        )
    }

    /// Register the tasks and `task_group()` declarations one
    /// `use_task(label, symbols)` entry names.
    fn eval_used_tasks(
        &self,
        scope: &'m Mod,
        abs_path: &Path,
        label: &str,
        symbols: &[String],
    ) -> Result<(), EvalError> {
        let frozen = self.eval_file(scope, abs_path)?;
        for symbol in symbols {
            if !frozen.has_name(symbol) {
                return Err(EvalError::UnknownError(anyhow!(
                    "task symbol {:?} not found in @{} module use_task({:?})",
                    symbol,
                    scope.name,
                    label
                )));
            }
            if !frozen.has_task(symbol) && frozen.task_group(symbol).is_none() {
                return Err(EvalError::UnknownError(anyhow!(
                    "invalid use_task({:?}, {:?}) in @{} module",
                    label,
                    symbol,
                    scope.name
                )));
            }
        }
        let internal = internal_task_file(scope, label);
        let registration = if scope.is_root() {
            Registration::Used(scope.root.join(AXL_MODULE_FILE))
        } else {
            Registration::Exported(abs_path.to_path_buf())
        };
        self.register_tasks_as(
            scope,
            registration,
            &frozen,
            symbols.iter().map(String::as_str),
            internal,
        )
    }

    /// Thaw `symbols` out of `frozen` and insert them into the shared
    /// `TaskMap`, all of them or none, each recorded as registered by
    /// `registration`. A symbol naming a
    /// `task_group()` declaration is recorded in [`Self::task_groups`]
    /// instead, as `scope`'s, under the same all-or-nothing rule.
    ///
    /// Every task is thawed before the first is inserted, so a file whose
    /// later symbol is missing leaves no half of itself behind for `aspect
    /// help` to list and `aspect <task>` to then fail on. Phase 1's whole
    /// bargain is that an unloadable file costs exactly what that file
    /// defines, which only holds if registration is all-or-nothing.
    fn register_tasks<'s>(
        &self,
        scope: &Mod,
        registration: Registration,
        frozen: &FrozenModule,
        symbols: impl IntoIterator<Item = &'s str>,
    ) -> Result<(), EvalError> {
        self.register_tasks_as(scope, registration, frozen, symbols, false)
    }

    /// [`Self::register_tasks`], `internal` ones apart
    /// ([`TaskMap::insert_internal`]): the CLI's own under
    /// [`INTERNAL_TASKS_DIR`].
    fn register_tasks_as<'s>(
        &self,
        scope: &Mod,
        registration: Registration,
        frozen: &FrozenModule,
        symbols: impl IntoIterator<Item = &'s str>,
        internal: bool,
    ) -> Result<(), EvalError> {
        let heap = self.heap();
        let task_map = self
            .tasks
            .downcast_ref::<TaskMap>()
            .expect("self.tasks is a TaskMap");

        let mut thawed = vec![];
        let mut groups = vec![];
        for symbol in symbols {
            if let Some(group) = frozen.task_group(symbol) {
                groups.push(TaskGroupInfo {
                    module: scope.name.clone(),
                    ..group
                });
                continue;
            }
            let owned = frozen
                .get(symbol)
                .map_err(|_| EvalError::MissingSymbol(symbol.to_string()))?;
            let frozen_value = owned
                .value()
                .unpack_frozen()
                .expect("value from FrozenModule is always frozen");
            heap.access_owned_frozen_value(&owned);
            thawed.push(Task::from_frozen(frozen_value, heap));
        }
        for live_task in thawed {
            live_task.set_registration(registration.clone());
            if internal {
                live_task.mark_internal();
                task_map.insert_internal(heap.alloc(live_task));
            } else {
                task_map.insert(heap.alloc(live_task));
            }
        }
        self.task_groups.borrow_mut().extend(groups);
        Ok(())
    }

    /// Register the features one `use_feature` entry names, in order, all of
    /// them or none, as [`Self::register_tasks_as`] does for tasks.
    fn eval_used_features(
        &self,
        scope: &'m Mod,
        abs_path: &Path,
        symbols: &[String],
    ) -> Result<(), EvalError> {
        let heap = self.heap();
        let feature_map = self
            .features
            .downcast_ref::<FeatureMap>()
            .expect("self.features is a FeatureMap");

        let frozen = self.eval_file(scope, abs_path)?;
        let mut owned_features = Vec::with_capacity(symbols.len());
        for symbol in symbols {
            let owned = frozen
                .get(symbol)
                .map_err(|_| EvalError::MissingSymbol(symbol.to_string()))?;
            let frozen_value = owned.value().unpack_frozen().ok_or_else(|| {
                EvalError::UnknownError(anyhow!(
                    "symbol {:?} in {:?} did not freeze",
                    symbol,
                    abs_path
                ))
            })?;
            if frozen_value.downcast_ref::<FrozenFeature>().is_none() {
                return Err(EvalError::UnknownError(anyhow!(
                    "symbol {:?} in {:?} is not a feature",
                    symbol,
                    abs_path
                )));
            }
            owned_features.push((owned, frozen_value));
        }
        for (owned, frozen_value) in owned_features {
            // Register the frozen heap as a dependency of the live heap so the
            // FrozenValue back-pointer (kept on the thawed Feature) stays valid.
            heap.access_owned_frozen_value(&owned);
            let live_feature = Feature::from_frozen(frozen_value, heap);
            feature_map.insert(heap.alloc(live_feature));
        }
        Ok(())
    }

    /// Snapshot of all tasks discovered in Phase 1 (plus any added during Phase 2 via
    /// `ctx.tasks.add(...)`), borrowed as `&dyn TaskLike` so callers don't have to
    /// downcast `Value`s themselves.
    ///
    /// Every task: those `ctx.tasks` holds, then the CLI's internal ones
    /// ([`Self::internal_task_count`] of them, last).
    pub fn tasks(&self) -> Vec<&'v dyn TaskLike<'v>> {
        let map = self
            .tasks
            .downcast_ref::<TaskMap>()
            .expect("self.tasks is a TaskMap");
        map.values()
            .into_iter()
            .chain(map.internal_values())
            .map(|v| -> &'v dyn TaskLike<'v> {
                if let Some(t) = v.downcast_ref::<Task<'v>>() {
                    return t;
                }
                if let Some(t) = v.downcast_ref::<FrozenTask>() {
                    return t;
                }
                panic!("TaskMap entry is not a task: {}", v.get_type())
            })
            .collect()
    }

    /// The command path of every task in [`Self::tasks`], sorted: what a
    /// `task_presets` or `task_templates` key is checked against.
    pub fn task_paths(&self) -> Vec<String> {
        let visible = self.tasks().len() - self.internal_task_count();
        let mut paths: Vec<String> = self
            .tasks()
            .into_iter()
            .take(visible)
            .map(|t| task_command_path(t.group(), &t.kind()))
            .collect();
        paths.sort();
        paths.dedup();
        paths
    }

    /// The `task_group()` declarations Phases 1 and 2 discovered (a config
    /// may declare the groups of the tasks it adds), in discovery order.
    /// Matching them to groups, and choosing among several for one group, is
    /// the CLI's business.
    pub fn task_groups(&self) -> Vec<TaskGroupInfo> {
        self.task_groups.borrow().clone()
    }

    /// How many of [`Self::tasks`] are the CLI's internal ones, at its end.
    pub fn internal_task_count(&self) -> usize {
        self.tasks
            .downcast_ref::<TaskMap>()
            .expect("self.tasks is a TaskMap")
            .internal_values()
            .len()
    }

    /// Snapshot of all features discovered in Phase 1, borrowed as `&dyn FeatureLike`.
    pub fn features(&self) -> Vec<&'v dyn FeatureLike<'v>> {
        self.features
            .downcast_ref::<FeatureMap>()
            .expect("self.features is a FeatureMap")
            .values()
            .into_iter()
            .map(|v| -> &'v dyn FeatureLike<'v> {
                if let Some(f) = v.downcast_ref::<Feature<'v>>() {
                    return f;
                }
                if let Some(f) = v.downcast_ref::<FrozenFeature>() {
                    return f;
                }
                panic!("FeatureMap entry is not a feature: {}", v.get_type())
            })
            .collect()
    }

    /// Phase 2: evaluate config files against the task and feature values from Phase 1.
    ///
    /// Configs write trait instances into the run's shared `TraitMap`
    /// (`ctx.traits`), which features and the task read. Config functions
    /// mutate `Task` and `Feature` values in-place via `set_attr`: the same `Value<'v>` objects
    /// discovered in Phase 1 are reused, so subsequent phases see the updated state.
    /// `ctx.tasks.add(...)` may insert additional tasks into `self.tasks`,
    /// each recorded as added by the config that was running
    /// ([`Registration::Added`]), even when a file it loaded made the call.
    ///
    /// Each config is an absolute path paired with the module scope its `load()`
    /// statements resolve against. Files are evaluated in order, so a later
    /// file's writes win over an earlier one's — the user-global
    /// `~/.aspect/config.axl` is passed last, scoped to its own module so its
    /// relative loads resolve within `~/.aspect` rather than the project.
    ///
    /// As in Phase 1, a config that fails is recorded in
    /// [`PhaseFailures::files`] and the remaining ones still run, so a typo in
    /// one `config.axl` leaves the CLI usable enough to find it; one that
    /// [`Self::ends_the_run`] stops the phase as [`PhaseFailures::ended`]. So
    /// does the type check of task and feature args, then of trait fields, at
    /// the end, which is the one failure no single file owns — it judges the
    /// state all configs together were supposed to produce. It is skipped
    /// once any config failed, because it would then report the gap rather
    /// than the typo that caused it.
    ///
    /// Because the tolerance is per file, this phase runs even when Phase 1
    /// could not load every script. Three consequences. A config is evaluated
    /// against a task map that may be missing entries, so its own failure is
    /// often just that — `ctx.tasks["x"]` for an `x` whose file never loaded —
    /// and a caller should treat a config failure accompanying a script
    /// failure as derived from it rather than as a second, independent
    /// problem. Mutations a config made before failing stay on the shared
    /// heap, this phase's whole purpose being to mutate it. And a config's
    /// side effects — a file it writes, a request it sends — can happen in a
    /// workspace whose scripts did not all load.
    ///
    /// The policy a CLI builds on top of all this — which commands may run
    /// against a workspace that did not fully load, and what each failure is
    /// reported as — lives in `docs/design.md`, "When a file does not load".
    #[tracing::instrument(name = "execute.configs", skip_all)]
    pub fn execute_configs(&mut self, configs: &[(&Path, &'m Mod)]) -> PhaseFailures {
        let heap = self.heap();

        let context_value = heap.alloc(ConfigContext::new(
            self.tasks,
            self.trait_map_value,
            self.features,
            self.telemetry_value,
            self.hooks_value,
            self.loader.env.signals.clone(),
            self.loader.env.stream_color,
        ));

        let task_map = self
            .tasks
            .downcast_ref::<TaskMap>()
            .expect("self.tasks is a TaskMap");
        let mut out = PhaseFailures::default();
        for (config_path, scope) in configs {
            let before = task_map.values().len();
            let result = self.run_config(scope, config_path, context_value);
            // Whatever helper file called `ctx.tasks.add`, the config that
            // ran it is the one a user edits.
            for added in &task_map.values()[before..] {
                if let Some(task) = added.downcast_ref::<Task>() {
                    task.set_registration(Registration::Added(config_path.to_path_buf()));
                }
            }
            if let Err(error) = result {
                // Stop only once an ending error has been seen. An ordinary
                // failure is recorded and the remaining configs still run.
                if self.record(&mut out, config_path, AxlFileRole::Config, error) {
                    break;
                }
            }
        }
        // What the configs set through `ctx.theme`, even those that then
        // failed: a theme is never worth failing over.
        let env = &self.loader.env;
        if let Ok(layers) = env.theme_config.lock() {
            crate::theme::refresh(&env.theme_inputs, &layers, &env.theme);
        }
        if !out.is_empty() {
            return out;
        }

        // Assignment to a trait field or a task or feature arg is type-checked
        // as it happens, but a list mutated in place (`score_slot.append(5)`)
        // is not, so every instance and arg a config touched is checked once
        // they have all run.
        let arg_mismatches: Vec<String> = self
            .tasks()
            .into_iter()
            .map(|t| {
                (
                    format!("task {:?}", task_command_path(t.group(), &t.kind())),
                    t.overrides(),
                )
            })
            .chain(
                self.features()
                    .into_iter()
                    .map(|f| (format!("feature {:?}", f.name()), f.overrides())),
            )
            .filter_map(|(owner, overrides)| {
                overrides
                    .downcast_ref::<Arguments>()
                    .map(|args| (owner, args.type_mismatches()))
            })
            .flat_map(|(owner, mismatches)| {
                mismatches.into_iter().map(move |m| format!("{owner} {m}"))
            })
            .collect();
        if !arg_mismatches.is_empty() {
            out.ended = Some(EvalError::ArgTypeMismatch(arg_mismatches));
            return out;
        }
        let trait_map = self
            .trait_map_value
            .downcast_ref::<TraitMap>()
            .expect("self.trait_map_value is a TraitMap");
        let mismatches: Vec<String> = trait_map
            .instances()
            .into_iter()
            .filter_map(|instance| instance.downcast_ref::<TraitInstance>())
            .flat_map(|instance| instance.type_mismatches())
            .collect();
        if !mismatches.is_empty() {
            out.ended = Some(EvalError::TraitTypeMismatch(mismatches));
        }

        out
    }

    /// Call one config file's `config(ctx)`, then record the `task_group()`
    /// declarations it exports. One unit of Phase 2's per-file fault
    /// tolerance; see [`Self::execute_configs`].
    fn run_config(
        &self,
        scope: &'m Mod,
        config_path: &Path,
        context_value: Value<'v>,
    ) -> Result<(), EvalError> {
        let heap = self.heap();
        let frozen = self.eval_file(scope, config_path)?;

        let def = frozen
            .get("config")
            .map_err(|_| EvalError::MissingConfig(config_path.to_path_buf()))?;
        let func = heap.access_owned_frozen_value(&def);

        let mut eval = Evaluator::new(&self.env.0);
        eval.set_print_handler(&crate::out::TOLERANT_PRINT_HANDLER);
        eval.set_loader(self.loader);
        eval.extra = Some(&self.loader.env);
        arm_cancel_check(&mut eval, &self.loader.env.signals);
        eval.eval_function(func, &[context_value], &[])?;
        let groups: Vec<TaskGroupInfo> = frozen
            .task_groups()
            .iter()
            .filter_map(|symbol| frozen.task_group(symbol))
            .map(|group| TaskGroupInfo {
                module: scope.name.clone(),
                ..group
            })
            .collect();
        self.task_groups.borrow_mut().extend(groups);
        Ok(())
    }

    /// Resolve the terminal surface for the task at `task_index` from the
    /// builtin `Console` feature's merged args (`args_builder` applies the CLI
    /// and `config.axl` precedence, as for `execute_features_with_args`).
    ///
    /// Runs after `execute_configs` and before the header, so a config's
    /// templates frame the whole run. Without the feature the run gets the
    /// `full` layout, and links to files open as
    /// `ASPECT_FILE_HYPERLINK_FORMAT` or the `config.json` files'
    /// `console.editor` says, their URLs written out in Terminal.app as
    /// `ASPECT_WRITE_LINK_URLS` or the files' `console.write_link_urls` says
    /// (`crate::out::set_unconfigured_links`); see
    /// [`console_value::from_feature_args`] for the rest, including the
    /// `agent` layout a coding agent gets. Color, Buildkite, GitHub Actions
    /// and coding-agent detection and the environment's verbose level come
    /// from the run's `Env` ([`Host::of`], which fails on an invalid
    /// `ASPECT_VERBOSE`), the console's only view of its host; the
    /// `console.editor` of the `config.json` files comes from the `Env` too
    /// (`config_editor`). Also sets the verbose level for the rest of the
    /// run ([`diag::set_verbose`]) as the resolved console says.
    pub fn resolve_console(
        &self,
        task_index: usize,
        task_name: &str,
        args_builder: impl Fn(&dyn FeatureLike<'v>, Heap<'v>) -> Arguments<'v>,
    ) -> Result<Arc<Console>, EvalError> {
        let task = *self.tasks().get(task_index).ok_or_else(|| {
            EvalError::UnknownError(anyhow!("task index {} out of range", task_index))
        })?;
        let identity = TaskIdentity {
            kind: task.kind(),
            group: task.group().clone(),
            name: task_name.to_owned(),
            path: task_command_path(task.group(), &task.kind()),
        };
        let own = task.console_template_preset();
        let host = Host::of(&self.loader.env).map_err(|e| EvalError::UnknownError(anyhow!(e)))?;
        let internal = task_index >= self.tasks().len() - self.internal_task_count();
        if internal {
            // An internal task's own screen is all it shows, whatever the
            // `Console` feature's config says, or whether it can be read;
            // but what a link to a file opens is the user's, as for any task.
            let editor = (self.loader.env.config_editor)();
            match self
                .features()
                .into_iter()
                .find(|f| f.name() == CONSOLE_FEATURE)
            {
                Some(feature) => {
                    console_value::set_links_only(&args_builder(feature, self.heap()), editor)
                }
                None => crate::out::set_unconfigured_links(editor),
            }
            let console = Console::bare(identity, host).with_palette(&self.loader.env.theme.get());
            diag::set_verbose(console.verbosity());
            return Ok(Arc::new(console));
        }
        let console = match self
            .features()
            .into_iter()
            .find(|f| f.name() == CONSOLE_FEATURE)
        {
            None => {
                crate::out::set_unconfigured_links((self.loader.env.config_editor)());
                Console::builtin(identity, own, host)
            }
            Some(feature) => console_value::from_feature_args(
                &args_builder(feature, self.heap()),
                identity,
                own,
                host,
                &self.task_paths(),
                (self.loader.env.config_editor)(),
            )
            .map_err(|e| EvalError::UnknownError(anyhow!(e)))?,
        };
        let console = console.with_palette(&self.loader.env.theme.get());
        self.loader.env.builtin_marks.store(
            console.preset() == crate::console::AGENT_PRESET,
            std::sync::atomic::Ordering::Relaxed,
        );
        diag::set_verbose(console.verbosity());
        Ok(Arc::new(console))
    }

    /// Print the banner and the task's opening `header` slot through
    /// `console`, for the task at `task_index` in `self.tasks()`, then the
    /// console's own config warnings ([`Console::warnings`]). What is written
    /// from here on is this task's output, no earlier task's
    /// ([`crate::out::begin_early`]). The banner is the theme's logo card
    /// where [`banner::runtime_card`] gives one, `machine_output` being
    /// whether the run writes for a program (`--output=json`).
    ///
    /// Called from the CLI before `execute_features_with_args` so that any
    /// diagnostic output emitted during feature initialization (auth WARNINGs,
    /// tip blocks, etc.) is framed by the task header. Without this, the header
    /// would only appear after features finish — and feature-init output would
    /// look like it preceded any task running.
    pub fn print_running_task_header(
        &self,
        console: &Console,
        task_index: usize,
        task_name: &str,
        task_name_meaningful: bool,
        machine_output: bool,
    ) -> Result<(), EvalError> {
        let task = *self.tasks().get(task_index).ok_or_else(|| {
            EvalError::UnknownError(anyhow!("task index {} out of range", task_index))
        })?;
        crate::out::begin_early();
        let color = console.color();
        let (verb_seq, reset) = role_style(&self.loader.env.theme.get(), "highlight", color);
        let label = task_label(task.group(), &task.kind(), task_name, task_name_meaningful);
        // Identity banner above the task header — see `crate::banner`.
        if banner::show_runtime_banner() {
            let palette = self.loader.env.theme.get();
            let card = banner::runtime_card(
                &palette,
                color,
                console.preset(),
                self.loader.env.coding_agent,
                machine_output,
            );
            let palette = color.then_some(&*palette);
            console.emit(Slot::Banner, banner::console_context(palette, card));
        }
        console.emit(
            Slot::Header,
            minijinja::context! { label => label, highlight_style => verb_seq, highlight_reset => reset },
        );
        for warning in console.warnings() {
            crate::diag::warn(warning);
        }
        Ok(())
    }

    /// Phase 3: run enabled feature implementations.
    ///
    /// Must be called after [`Self::execute_configs`] so that config files have had
    /// the opportunity to enable or disable features. `args_builder` builds the
    /// fully-merged `Arguments` for each feature (callers handle CLI/override/default
    /// precedence). Features whose resolved `enabled` is `False` are skipped.
    ///
    /// A failing feature impl propagates as its own `starlark::Error` under a
    /// `Feature implementation failed` context, so a [`TaskExit`] raised inside it
    /// is still found by [`TaskExit::from_anyhow`].
    #[tracing::instrument(name = "execute.features", skip_all)]
    pub fn execute_features_with_args(
        &mut self,
        args_builder: impl Fn(&dyn FeatureLike<'v>, Heap<'v>) -> Arguments<'v>,
    ) -> Result<(), EvalError> {
        let heap = self.heap();

        let task_paths = Arc::new(self.task_paths());

        for feature in self.features() {
            let args = args_builder(feature, heap);

            let enabled = args
                .get("enabled")
                .and_then(|v| v.unpack_bool())
                .unwrap_or(true);
            if !enabled {
                continue;
            }

            let attrs_value = heap.alloc(args);
            let fctx = heap.alloc(FeatureContext::new(
                attrs_value,
                self.trait_map_value,
                self.telemetry_value,
                self.hooks_value,
                self.loader.env.signals.clone(),
                self.loader.env.stream_color,
                task_paths.clone(),
            ));
            let mut eval = Evaluator::new(&self.env.0);
            eval.set_print_handler(&crate::out::TOLERANT_PRINT_HANDLER);
            eval.set_loader(self.loader);
            eval.extra = Some(&self.loader.env);
            arm_cancel_check(&mut eval, &self.loader.env.signals);
            eval.eval_function(feature.implementation(), &[fctx], &[])
                .map_err(|e| {
                    EvalError::UnknownError(
                        anyhow::Error::from(EvalError::StarlarkError(e))
                            .context("Feature implementation failed"),
                    )
                })?;
        }

        Ok(())
    }

    /// Drop the hooks registered around the task so far (`ctx.hooks`, from
    /// config files and features), so phase 4 runs only those the task body
    /// registers itself. For an internal task (the TUI): a repository's
    /// hooks are for the tasks it runs, which run them in their own
    /// processes.
    pub fn drop_task_hooks(&self) {
        self.hooks_value
            .downcast_ref::<TaskHooks>()
            .expect("hooks_value is a TaskHooks")
            .clear();
    }

    /// Record the task `task_index` as stopped before it started (ended,
    /// cancelled, `exit_code`), without running anything of it: no hook, no
    /// body, no Bazel. For a run a stop reached during the CLI's start-up,
    /// with the start-up stage it came in (`stopped_in`), and for a bridged
    /// run whose TUI was gone before it began, so nothing would watch it.
    /// The record is written once, already ended
    /// ([`History::keep_unstarted_run`](crate::engine::history::History::keep_unstarted_run)),
    /// as started when this process did ([`crate::startup::process_start`])
    /// and lasting until now.
    /// Nothing for a task that keeps no history, nor for an explicit task ID
    /// an earlier run used ([`clashing_run`]), which the task would have
    /// been refused.
    pub fn record_unstarted(
        &mut self,
        task_index: usize,
        task_name: String,
        task_id: Option<String>,
        exit_code: u8,
        stopped_in: Option<&str>,
    ) -> Result<(), EvalError> {
        let task = *self.tasks().get(task_index).ok_or_else(|| {
            EvalError::UnknownError(anyhow!("task index {} out of range", task_index))
        })?;
        let env = &self.loader.env;
        if !task.keep_history() || clashing_run(env, task, task_id.as_deref()).is_some() {
            return Ok(());
        }
        let ran = crate::startup::process_start().elapsed();
        let now = std::time::SystemTime::now();
        env.history.keep_unstarted_run(
            &task_id.unwrap_or_else(|| Uuid::new_v4().to_string()),
            HistoryTaskStart {
                name: task_name,
                kind: task.kind(),
                group: task.group().clone(),
                cli_version: env.cli_version.clone(),
                workspace: Some(env.bazel_root_dir.clone()),
                git_root: env.git_root_dir.clone(),
            },
            now.checked_sub(ran).unwrap_or(now),
            ran,
            exit_code,
            stopped_in,
        );
        Ok(())
    }

    /// Phase 4: execute the task at the given index with pre-built args.
    ///
    /// The index refers to the position in `self.tasks()` (same Vec returned to
    /// the CLI when building the command tree). `args_builder` returns the
    /// fully-merged `Arguments` (callers handle CLI/override/default precedence).
    /// `console` is the surface from [`Self::resolve_console`]; it backs
    /// `ctx.console` and renders the bookend.
    ///
    /// Runs, in order: the pre-task hooks, `_impl`, the post-task hooks with
    /// the resolved conclusion, the `ctx.defer` callbacks, and the closing
    /// bookend, the console's `verdict` slot (see [`TaskHooks`]). Returns the
    /// task's exit code: what `_impl` returned, or the code of a [`TaskExit`]
    /// it or a pre-task hook raised,
    /// which is reported without a traceback. Any other error propagates once
    /// the hooks and defers have run, with no bookend.
    #[tracing::instrument(
        name = "execute.task",
        skip_all,
        err,
        fields(
            task_name = %task_name,
            task = tracing::field::Empty,
            task_id = tracing::field::Empty,
            exit_code = tracing::field::Empty,
        )
    )]
    pub fn execute_tasks_with_args(
        &mut self,
        task_index: usize,
        task_name: String,
        task_name_meaningful: bool,
        task_friendly_name: Option<String>,
        task_id: Option<String>,
        timing: TimingMode,
        console: Arc<Console>,
        args_builder: impl FnOnce(&dyn TaskLike<'v>, Heap<'v>) -> Arguments<'v>,
    ) -> Result<Option<u8>, EvalError> {
        let task = *self.tasks().get(task_index).ok_or_else(|| {
            EvalError::UnknownError(anyhow!("task index {} out of range", task_index))
        })?;

        let heap = self.heap();
        if let Some(id) = &task_id
            && let Some(earlier) = clashing_run(&self.loader.env, task, Some(id))
        {
            return Err(EvalError::UnknownError(anyhow!(
                "--task:id {id} was already used by an earlier run on this machine ({}); a \
                 task ID names one run, so pass a new one",
                earlier.display(),
            )));
        }
        let task_id = task_id.unwrap_or_else(|| Uuid::new_v4().to_string());
        let env = &self.loader.env;
        // A task that keeps no history (`keep_history = False`) writes
        // nothing there, its builds' logs going to the temp dir.
        if task.keep_history() {
            env.history.begin_task(
                &task_id,
                HistoryTaskStart {
                    name: task_name.clone(),
                    kind: task.kind(),
                    group: task.group().clone(),
                    cli_version: env.cli_version.clone(),
                    workspace: Some(env.bazel_root_dir.clone()),
                    git_root: env.git_root_dir.clone(),
                },
            );
        } else {
            env.history.keep_none();
        }
        crate::engine::bridge::send_task_start(
            &task_id,
            env.history.shown_command_line(),
            env.history.shown_typed_command_line(),
        );
        let task_args = args_builder(task, heap);

        let span = tracing::Span::current();
        span.record("task", task.kind());
        span.record("task_id", task_id.as_str());

        // Resolve the per-invocation friendly name: explicit --task:friendly-name,
        // else the task name verbatim.
        let task_friendly_name = task_friendly_name.unwrap_or_else(|| task_name.clone());

        // Capture the kind + group early — `task_info` is moved into TaskContext
        // below and is no longer accessible from the closing announcement after
        // the eval returns.
        let task_kind = task.kind();
        let task_group = task.group().clone();
        let task_info = TaskInfo::new(
            task.kind(),
            task.friendly_kind(),
            task.group().clone(),
            task_name.clone(),
            task_friendly_name,
            task_id,
        );

        // The header printed before the features ran; only the verdict is
        // rendered here, in colors matching the header's.
        let color = console.color();
        let palette = self.loader.env.theme.get();
        let (success_style, _) = role_style(&palette, "label.success", color);
        let (warning_style, _) = role_style(&palette, "label.warning", color);
        let (error_style, _) = role_style(&palette, "label.error", color);
        let reset = if color { aspect_theme::RESET } else { "" };

        let console_trait = crate::engine::bazel::console_trait(self.loader)
            .map(|owned| heap.access_owned_frozen_value(&owned).to_value());

        // Allocate `task_info` on the heap and keep the resulting Value
        // so we can read back timing + phases after `_impl` returns.
        // `TaskInfo::started_at` is the authoritative task start (stamped
        // in `TaskInfo::new`), so we don't need a stack-local `task_start`.
        let task_info_val = heap.alloc(task_info);
        // Keep the args Value: the claim record is read back off it before every
        // Bazel invocation and once more after `_impl` returns.
        let task_args_val = heap.alloc(task_args);
        let bazel = heap.alloc(Bazel {
            active_rc: RefCell::new(None),
            claims: ClaimCheck {
                task_kind: task_kind.clone(),
                buckets: passthrough::bucket_names(task),
                args: task_args_val,
            },
        });
        let context = heap.alloc(TaskContext::new(
            task_args_val,
            self.trait_map_value,
            console_trait,
            task_info_val,
            bazel,
            self.hooks_value,
            self.loader.env.signals.clone(),
            self.loader.env.stream_color,
            console.clone(),
        ));

        let mut eval = Evaluator::new(&self.env.0);
        eval.set_print_handler(&crate::out::TOLERANT_PRINT_HANDLER);
        eval.set_loader(self.loader);
        eval.extra = Some(&self.loader.env);
        arm_cancel_check(&mut eval, &self.loader.env.signals);
        crate::engine::module_values::set_task_context(&eval, context);

        let hooks = self
            .hooks_value
            .downcast_ref::<TaskHooks>()
            .expect("hooks_value is a TaskHooks");
        // The screen's waits for its reader before this task, which its
        // duration leaves out from here on (`reader_wait`).
        let reader_before = crate::engine::reader_wait();
        // What readers found wrong with the `config.json` files, before the
        // task's own output (`crate::config_json::flush_warnings`).
        crate::config_json::flush_warnings();
        hooks.start();
        let body_result = match hooks.run_pre(context, &mut eval) {
            Ok(()) => eval.eval_function(task.implementation(), &[context], &[]),
            Err(e) => Err(e),
        };
        let (mut outcome, ending) = Outcome::resolve(body_result, &self.loader.env.signals);
        // Whether the run was cancelled: as its last terminal status update
        // went out, so the verdict agrees with what that update told its
        // surfaces, or now if none did or a surface is still open (the
        // post-task hook concludes it with this reading). A later cancel
        // cannot turn a run that failed on its own into a cancelled one; the
        // hooks' conclusion, the history record and the verdict all read
        // this.
        let root_cancelled = task_info_val
            .downcast_ref::<TaskInfo>()
            .expect("task_info_val downcasts to TaskInfo")
            .cancelled_reading(&self.loader.env.signals);
        // The body has ended: from here the post-task hooks, defers and
        // bookend run to completion whatever the root token says. Starlark
        // runs the cancel check after every `eval_function`, so an armed
        // check would fail each hook as it returned; and blocking builtins
        // must block normally so cleanup can wait on things.
        eval.set_check_cancelled(Box::new(|| false));
        self.loader.env.signals.enter_unwind();
        // Whether the task failed on its own (a hard error or a non-zero
        // exit) and the Console feature shows its last phase's group
        // expanded ([`Console::expand_last_phase_group_on_failure`]). A failure from
        // unclaimed flags, judged below, belongs to no phase.
        let expand_last = console.expand_last_phase_group_on_failure()
            && (matches!(ending, Ending::Failed(_))
                || matches!(outcome.exit_code, Some(code) if code != 0));
        // The outcome is settled here: unclaimed flags are the last thing that
        // can change it, as post-task hooks and defers cannot. A task that
        // declared a passthrough bucket promised to act on what the CLI routed
        // into it, so unclaimed flags fail an otherwise-successful run; one
        // that failed on its own keeps its code, the flags only warned about.
        // An early exit is treated like the return it stands in for.
        let unclaimed = if matches!(ending, Ending::Failed(_)) {
            Vec::new()
        } else {
            passthrough::unclaimed(&passthrough::bucket_names(task), task_args_val)
        };
        let own_exit_code = outcome.exit_code;
        let failed_on_its_own = matches!(own_exit_code, Some(code) if code != 0);
        if !unclaimed.is_empty() && !failed_on_its_own {
            outcome.exit_code = Some(passthrough::EXIT_UNCLAIMED);
        }
        let cancelled = outcome.cancelled(root_cancelled);
        let label = task_label(&task_group, &task_kind, &task_name, task_name_meaningful);
        let verdict = Verdict::pick(
            &console,
            outcome.exit_code,
            outcome.flagged,
            cancelled,
            &success_style,
            &warning_style,
            &error_style,
        );
        let exit_suffix = match outcome.exit_code {
            Some(code) if code != 0 => format!(" (exit {})", code),
            _ => String::new(),
        };
        // Everything from here prints in the outcome's log group, after the
        // phases': a `+++ ✓ Passed` section on Buildkite, in view on GitHub
        // Actions; or, to expand a failed task's last group, in that group.
        console.open_outcome_group(
            expand_last,
            minijinja::context! {
                verdict => verdict.name,
                cancelled => cancelled,
                glyph => verdict.glyph,
                shortcode => verdict.bk_shortcode,
                verb => verdict.verb,
                highlight_style => verdict.color,
                highlight_reset => reset,
                label => &label,
                exit_code => outcome.exit_code.unwrap_or(0),
                exit => &exit_suffix,
                conclusion => &outcome.text,
            },
        );
        // A hard error prints itself, traceback and all, once it propagates
        // below; an exit or return is reported here like a conclusion.
        if !matches!(ending, Ending::Failed(_)) {
            // At the severity of the code the task ended on: its message is
            // no error for flags it left unclaimed, reported after it.
            let settled = std::mem::replace(&mut outcome.exit_code, own_exit_code);
            outcome.report_message();
            outcome.exit_code = settled;
            if let Ending::Exited(e) = &ending {
                TaskExit::debug_traceback(e);
            }
            report_unclaimed_flags(&task_kind, &unclaimed, failed_on_its_own);
        }
        // What the verdict line will render with, as it stands now, for
        // `ctx.console.shows_verdict` in the post-task hooks.
        {
            let info = task_info_val
                .downcast_ref::<TaskInfo>()
                .expect("task_info_val downcasts to TaskInfo");
            let held = crate::engine::reader_wait().saturating_sub(reader_before);
            let elapsed = info.started_at.elapsed().saturating_sub(held);
            let phases = themed_phases(&console, &info.phases.borrow());
            console.set_closing_context(
                Closing {
                    verdict: &verdict,
                    cancelled,
                    reset: &reset,
                    label: &label,
                    exit_code: outcome.exit_code,
                    exit: &exit_suffix,
                    conclusion: &outcome.text,
                    icons: console.shows_icons(),
                }
                .context(elapsed, &phases, timing),
            );
        }
        let conclusion = heap.alloc(outcome.to_conclusion(root_cancelled));
        hooks.run_post(context, conclusion, &mut eval);
        run_deferred(context, &mut eval);

        // How long the task ran, for its record and its closing line alike:
        // to here, its post-task hooks and defers in, but for the time a
        // screen waited for its reader (a finished screen held until left).
        // Reads the phases off the heap-allocated TaskInfo too, any phase
        // still active when `_impl` returned closed so the breakdown is whole.
        let (elapsed, phases) = {
            let info = task_info_val
                .downcast_ref::<TaskInfo>()
                .expect("task_info_val downcasts to TaskInfo");
            info.close_active_phase();
            let held = crate::engine::reader_wait().saturating_sub(reader_before);
            (
                info.started_at.elapsed().saturating_sub(held),
                themed_phases(&console, &info.phases.borrow()),
            )
        };
        if let Ending::Failed(e) = ending {
            let error = e.to_string();
            self.loader.env.history.end_task(
                elapsed,
                None,
                String::new(),
                crate::engine::task_record::error_line(&error),
                root_cancelled,
            );
            return Err(e.into());
        }
        self.loader.env.history.end_task(
            elapsed,
            Some(outcome.exit_code.unwrap_or(0)),
            outcome.text.clone(),
            String::new(),
            root_cancelled,
        );
        let Outcome {
            exit_code,
            text: conclusion,
            ..
        } = outcome;

        tracing::Span::current().record("exit_code", exit_code.unwrap_or(0) as i64);
        if let Some(code) = exit_code
            && code != 0
        {
            tracing::error!(exit_code = code as i64, "task exited with non-zero status");
        }

        let context = Closing {
            verdict: &verdict,
            cancelled,
            reset: &reset,
            label: &label,
            exit_code,
            exit: &exit_suffix,
            conclusion: &conclusion,
            icons: console.shows_icons(),
        }
        .context(elapsed, &phases, timing);
        console.emit(Slot::Verdict, context);

        Ok(exit_code)
    }

    /// The command line the task runs with, as typed, the spellings of its
    /// flags whose values are secrets, and its other short flags that take a
    /// value, for its history record.
    pub fn set_task_command_line(
        &self,
        argv: Vec<String>,
        secret_flags: Vec<String>,
        value_shorts: Vec<String>,
    ) {
        self.loader
            .env
            .history
            .set_command_line(argv, secret_flags, value_shorts);
    }

    /// The task's secret values, its secret flags' and its typed
    /// variables', once its command line and how it was typed are set
    /// ([`History::secret_values`](crate::engine::history::History::secret_values)).
    pub fn task_secret_values(&self) -> Vec<String> {
        self.loader.env.history.secret_values()
    }

    /// How the task was typed with variables, for its history record
    /// ([`History::set_typed`](crate::engine::history::History::set_typed)).
    pub fn set_task_typed(&self, typed: crate::engine::task_record::TypedLine) {
        self.loader.env.history.set_typed(typed);
    }

    pub fn finish(self) -> FinishedEval {
        FinishedEval
    }
}

/// The entry of the earlier run an explicit `task_id` clashes with, which
/// refuses it to `task`. A task ID names one run in the history, so one
/// already there is refused to a task that keeps a history. A task that
/// keeps none makes no entry for an ID to clash with, so its ID is not
/// checked, and a generated one is fresh by construction.
fn clashing_run(
    env: &crate::engine::store::Env,
    task: &dyn TaskLike<'_>,
    task_id: Option<&str>,
) -> Option<std::path::PathBuf> {
    task_id
        .filter(|_| task.keep_history())
        .and_then(|id| env.history.earlier_run(id))
}

/// Report the flags a task left unclaimed in its `args.passthrough()`
/// buckets: an error that fails a task that passed (its exit code is then
/// [`passthrough::EXIT_UNCLAIMED`]), a warning beside the failure of one that
/// failed on its own.
fn report_unclaimed_flags(
    task_kind: &str,
    unclaimed: &[(String, Vec<String>)],
    failed_on_its_own: bool,
) {
    for (bucket, flags) in unclaimed {
        let message = passthrough::message(task_kind, "return", bucket, flags);
        if failed_on_its_own {
            diag::warn(&message);
        } else {
            diag::error(&message);
        }
    }
}

/// Make the evaluator end at the next loop iteration once the root token is
/// cancelled, as `ctx.std.process.exit(130, "interrupted")` would: the safe
/// point for pure Starlark loops. Blocking builtins have their own.
fn arm_cancel_check<'a>(eval: &mut Evaluator<'_, 'a, '_>, signals: &'a Signals) {
    eval.set_check_cancelled(Box::new(|| signals.should_unwind()));
}

fn run_deferred<'v>(context: Value<'v>, eval: &mut Evaluator<'v, '_, '_>) {
    let Some(ctx) = context.downcast_ref::<TaskContext>() else {
        return;
    };
    let defers = ctx.drain_defers();
    for defer in defers {
        if let Err(e) = eval.eval_function(defer.callable, &defer.args, &defer.kwargs) {
            task_hooks::report_callback_failure("ctx.defer callback", &e);
        }
    }
}

/// Verdict rendered on the closing bookend line. Selected from the task's
/// exit code, its `flagged` bit and whether it reads as cancelled
/// ([`crate::eval::outcome::Outcome::cancelled`]):
///
///   exit 0, !flagged       → Passed     (✓)
///   exit 0,  flagged       → Flagged    (✓)
///   exit non-0, cancelled  → Cancelled  (■)
///   exit non-0             → Failed     (✗)
///
/// A cancelled run keeps the `failed` name, so a template that branches on
/// `verdict` still treats it as a failure; the template context's
/// `cancelled` key tells the two apart.
///
/// On BK the closing line prints under the outcome's `+++` (expanded)
/// section ([`crate::console::Console::open_outcome_group`]), whose heading
/// is the verdict's icon and verb.
struct Verdict<'a> {
    /// `passed` | `flagged` | `failed` (a cancelled run's too), the
    /// `verdict` key of the template context.
    name: &'a str,
    /// Buildkite emoji shortcode (e.g. `:white_check_mark:`): the `shortcode`
    /// key of the verdict and outcome context, for a user's template; no
    /// built-in preset prints it.
    bk_shortcode: &'a str,
    /// The verdict's mark, the `glyph` key: `✓` passed or flagged, `✗`
    /// failed, `■` cancelled, or the theme's ([`Console::plain_mark`]), as the
    /// built-in presets draw it.
    glyph: &'a str,
    verb: &'a str,
    /// The escape opening the verdict's `label.*` role. Empty when the console's
    /// [`crate::console::Console::color`] is off. Paired with `reset` at the
    /// call site.
    color: &'a str,
}

impl<'a> Verdict<'a> {
    fn pick(
        console: &'a Console,
        exit_code: Option<u8>,
        flagged: bool,
        cancelled: bool,
        success_style: &'a str,
        warning_style: &'a str,
        error_style: &'a str,
    ) -> Self {
        let name = crate::engine::task_info::verdict_name(
            matches!(exit_code, Some(code) if code != 0),
            flagged,
            cancelled,
        );
        if cancelled {
            return Self {
                name,
                bk_shortcode: ":no_entry:",
                glyph: console.plain_mark("cancelled"),
                verb: "Cancelled",
                color: warning_style,
            };
        }
        match name {
            "passed" => Self {
                name,
                bk_shortcode: ":white_check_mark:",
                glyph: console.plain_mark("passed"),
                verb: "Passed",
                color: success_style,
            },
            "flagged" => Self {
                name,
                bk_shortcode: ":warning:",
                glyph: console.plain_mark("flagged"),
                verb: "Flagged",
                color: warning_style,
            },
            _ => Self {
                name,
                bk_shortcode: ":x:",
                glyph: console.plain_mark("failed"),
                verb: "Failed",
                color: error_style,
            },
        }
    }
}

/// What the closing `verdict` line says of a run, before its timing: the
/// one source of the slot's context, for the line itself and for
/// `ctx.console.shows_verdict` in a post-task hook.
struct Closing<'a> {
    verdict: &'a Verdict<'a>,
    cancelled: bool,
    reset: &'a str,
    label: &'a str,
    exit_code: Option<u8>,
    exit: &'a str,
    conclusion: &'a str,
    /// Whether `timings` leads each phase with its emoji: the console shows
    /// icons ([`Console::shows_icons`]).
    icons: bool,
}

impl Closing<'_> {
    /// The `verdict` slot's context, timed at `elapsed` with `phases`, as
    /// [`Slot::Verdict`] documents it.
    fn context(
        &self,
        elapsed: std::time::Duration,
        phases: &[PhaseRecord],
        timing: TimingMode,
    ) -> minijinja::Value {
        let failed = matches!(self.exit_code, Some(code) if code != 0);
        let plain_breakdown = render_phase_breakdown(phases, timing, failed, self.cancelled, false);
        let breakdown = render_phase_breakdown(phases, timing, failed, self.cancelled, true);
        let timings = if self.icons {
            &breakdown
        } else {
            &plain_breakdown
        };
        minijinja::context! {
            verdict => self.verdict.name,
            cancelled => self.cancelled,
            glyph => self.verdict.glyph,
            shortcode => self.verdict.bk_shortcode,
            verb => self.verdict.verb,
            highlight_style => self.verdict.color,
            highlight_reset => self.reset,
            label => self.label,
            exit_code => self.exit_code.unwrap_or(0),
            exit => self.exit,
            elapsed => format_duration(elapsed),
            elapsed_ms => elapsed.as_millis() as u64,
            timing => render_timing_segment(timing, elapsed),
            conclusion => self.conclusion,
            breakdown => &breakdown,
            timings => dotted(timings),
            plain_breakdown => plain_breakdown,
            phases => phases.iter().map(phase_context).collect::<Vec<_>>(),
        }
    }
}

/// `phases` with each one's emoji as `console` shows it: the theme's
/// `phase.<id>` icon, else the phase's own ([`Console::phase_emoji`]).
fn themed_phases(console: &Console, phases: &[PhaseRecord]) -> Vec<PhaseRecord> {
    phases
        .iter()
        .map(|p| PhaseRecord {
            emoji: console
                .phase_emoji(&p.name, &p.retry_of, &p.emoji)
                .to_owned(),
            ..p.clone()
        })
        .collect()
}

/// A phase's display label: its `display_name`, else its title-cased name.
fn phase_title(p: &PhaseRecord) -> String {
    if p.display_name.is_empty() {
        titlecase(&p.name)
    } else {
        p.display_name.clone()
    }
}

/// One entry of the `verdict` slot's `phases` list.
fn phase_context(p: &PhaseRecord) -> minijinja::Value {
    minijinja::context! {
        name => p.name,
        title => phase_title(p),
        emoji => p.emoji,
        description => p.description,
        duration => format_duration(p.duration),
        duration_ms => p.duration.as_millis() as u64,
        interrupted => p.interrupted,
    }
}

/// Format an elapsed `Duration` as a short human-readable string.
///
/// Three regimes for legibility:
///   < 1s     → `"500ms"`, `"5ms"`     — millisecond precision so tiny
///                                       phases don't all read as "0.0s"
///   < 1m     → `"4.2s"`, `"59.9s"`    — tenth-of-a-second precision
///   ≥ 1m     → `"1m 5s"`, `"61m 1s"`  — whole seconds inside minutes
///
/// Mirrors AXL's `bazel_results.format_duration_ms` so the closing
/// CLI marker reads the same as durations rendered inside per-task
/// summaries.
fn format_duration(d: std::time::Duration) -> String {
    let total_ms = d.as_millis();
    if total_ms < 1_000 {
        format!("{}ms", total_ms)
    } else if total_ms < 60_000 {
        let secs = total_ms / 1000;
        let tenths = (total_ms % 1000) / 100;
        format!("{}.{}s", secs, tenths)
    } else {
        let total_s = (total_ms / 1000) as u64;
        format!("{}m {}s", total_s / 60, total_s % 60)
    }
}

/// Threshold below which the synthetic `init` phase is hidden from
/// the breakdown. The init phase covers Aspect runtime startup +
/// trait setup before the task's first explicit `phase()` mark; on
/// a fast path that's a few ms of work and not worth a row in the
/// breakdown. Above this threshold, init surfaces as a real entry
/// the user might want to investigate (cold-start anomalies, slow
/// trait construction, etc.). Caller-named phases always render
/// even at 0ms — those are intentional boundaries.
const INIT_PHASE_HIDE_THRESHOLD_MS: u128 = 50;

/// Verbosity for the timing summary trailing the runtime's
/// "✓ Passed" / "✓ Flagged" / "✗ Failed" / "■ Cancelled" line. Driven by the
/// top-level `--task:timing-summary` CLI flag.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimingMode {
    /// No timing summary at all — not even the total.
    /// `✓ Passed lint task`
    None,
    /// Total only.
    /// `✓ Passed lint task in 46.8s`
    Total,
    /// Total + inline phase breakdown.
    /// `✓ Passed lint task in 46.8s · Init 0.2s · Detect 1.2s · ...`
    Short,
    /// Total + multi-line breakdown with descriptions. Default.
    Detailed,
}

impl Default for TimingMode {
    fn default() -> Self {
        TimingMode::Detailed
    }
}

impl std::str::FromStr for TimingMode {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "none" => Ok(TimingMode::None),
            "total" => Ok(TimingMode::Total),
            "short" => Ok(TimingMode::Short),
            "detailed" => Ok(TimingMode::Detailed),
            other => Err(format!(
                "invalid timing mode {:?}{}",
                other,
                crate::suggest::did_you_mean_then(
                    other,
                    ["none", "total", "short", "detailed"],
                    "; ",
                    "expected one of: none, total, short, detailed"
                )
            )),
        }
    }
}

/// Render the `" in <duration>"` segment of the task completion line.
///
/// Empty for `TimingMode::None` (no timing summary at all); every other
/// level keeps the total. The leading space lets it concatenate after the
/// `task` token.
fn render_timing_segment(mode: TimingMode, elapsed: std::time::Duration) -> String {
    if mode == TimingMode::None {
        String::new()
    } else {
        format!(" in {}", format_duration(elapsed))
    }
}

/// `breakdown`, a [`render_phase_breakdown`] in `Short` mode, led by ` · `
/// rather than ` — `; any other form as it is.
fn dotted(breakdown: &str) -> String {
    match breakdown.strip_prefix(" — ") {
        Some(rest) => format!(" · {rest}"),
        None => breakdown.to_owned(),
    }
}

/// Render the phase breakdown that trails the runtime's closing verdict
/// line.
///
/// Returns `""` for `None`/`Total` mode, or for any mode when `phases`
/// is empty (task didn't opt into phases).
///
/// `Short` returns a leading-space-and-em-dash inline form so it
/// concatenates cleanly after the duration. `Detailed` returns a
/// leading newline plus indented per-phase lines.
///
/// When `failed` is true, an `interrupted` phase entry (recorded by
/// `close_active_phase()` on `_impl` return) renders with a
/// `(failed after <duration>)` suffix instead of a bare duration —
/// it's the phase that was active when the task hit a non-zero exit.
/// With `cancelled` too (the verdict reads `Cancelled`), the suffix is
/// `(cancelled after <duration>)`, and `(cancelled)` in `Detailed`.
/// On success or a non-failed exit, `interrupted` is treated as a
/// normal completed entry.
///
/// `emoji` prefixes each phase with its `Phase(emoji=...)`; without it the
/// rows carry the bare titles, still aligned.
fn render_phase_breakdown(
    phases: &[PhaseRecord],
    mode: TimingMode,
    failed: bool,
    cancelled: bool,
    emoji: bool,
) -> String {
    if phases.is_empty() || mode == TimingMode::None || mode == TimingMode::Total {
        return String::new();
    }
    // Suppress the synthetic `init` phase when it's negligible. The
    // synthetic init covers the setup time before the task's first
    // explicit `phase()` call; a few ms of that is just statement
    // overhead, not signal. Caller-named phases (everything else)
    // always render, even at 0ms — those are intentional boundaries.
    let visible: Vec<&PhaseRecord> = phases
        .iter()
        .filter(|p| !(p.name == "init" && p.duration.as_millis() < INIT_PHASE_HIDE_THRESHOLD_MS))
        .collect();
    if visible.is_empty() {
        return String::new();
    }
    // The Detailed branch aligns columns by the cells a terminal draws each
    // label in (`cell_width`); Short mode has no columns.
    let phase_label = |p: &PhaseRecord| -> String {
        let name = phase_title(p);
        if !emoji || p.emoji.is_empty() {
            name
        } else {
            format!("{} {}", p.emoji, name)
        }
    };
    let ended = if cancelled { "cancelled" } else { "failed" };
    let format_phase = |p: &PhaseRecord| -> String {
        let label = phase_label(p);
        let dur = format_duration(p.duration);
        if failed && p.interrupted {
            format!("{} ({} after {})", label, ended, dur)
        } else {
            format!("{} {}", label, dur)
        }
    };
    match mode {
        TimingMode::None | TimingMode::Total => unreachable!(),
        TimingMode::Short => {
            let parts: Vec<String> = visible.iter().map(|p| format_phase(p)).collect();
            format!(" — {}", parts.join(" · "))
        }
        TimingMode::Detailed => {
            // Pad the label column to align the duration column, by terminal
            // cells: a phase's emoji or a theme's icon is one or two cells
            // whatever its code point count.
            let labels: Vec<String> = visible.iter().map(|p| phase_label(p)).collect();
            let name_w = labels.iter().map(|s| cell_width(s)).max().unwrap_or(0);
            let dur_strs: Vec<String> = visible
                .iter()
                .map(|p| format_duration(p.duration))
                .collect();
            let dur_w = dur_strs.iter().map(|s| s.len()).max().unwrap_or(0);
            let mut out = String::new();
            for ((p, dur), label) in visible.iter().zip(dur_strs.iter()).zip(labels.iter()) {
                let desc_base = if p.description.is_empty() {
                    "—"
                } else {
                    p.description.as_str()
                };
                let failure_marker = if failed && p.interrupted {
                    format!(" ({ended})")
                } else {
                    String::new()
                };
                let pad = name_w.saturating_sub(cell_width(label));
                out.push_str(&format!(
                    "\n    {}{}  {:>dw$}  {}{}",
                    label,
                    " ".repeat(pad),
                    dur,
                    desc_base,
                    failure_marker,
                    dw = dur_w,
                ));
            }
            out
        }
    }
}

/// Title-case the first ASCII letter, convert underscores to spaces.
///
/// Phase names are lowercase identifiers (`detect`, `build`,
/// `bazel_query`, `init`); this renders them as `Detect`, `Build`,
/// `Bazel query`, `Init` for display. Callers that need a non-naive
/// display label pass an explicit `display_name` to
/// `ctx.task.phase(...)`; renderers prefer that over this helper.
fn titlecase(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) => {
            let mut out = String::with_capacity(s.len());
            out.extend(c.to_uppercase());
            for ch in chars {
                if ch == '_' {
                    out.push(' ');
                } else {
                    out.push(ch);
                }
            }
            out
        }
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        AXL_BUILTIN_MODULE_NAME, ModuleEnv, MultiPhaseEval, TimingMode, format_duration,
        render_phase_breakdown, render_timing_segment, task_label_for,
    };
    use crate::engine::arguments::Arguments;
    use crate::engine::cell_width;
    use crate::engine::passthrough;
    use crate::engine::task::Registration;
    use crate::engine::task_info::PhaseRecord;
    use crate::eval::Loader;
    use crate::module::{
        AXL_MODULE_FILE, AXL_ROOT_MODULE_NAME, DiskStore, Mod, ModEvaluator, UseKind,
    };
    use starlark::values::ValueLike;
    use std::path::PathBuf;
    use std::time::Duration;

    #[test]
    fn a_near_miss_timing_mode_is_suggested() {
        let err = "shrot".parse::<TimingMode>().unwrap_err();
        assert!(
            err.ends_with(
                r#"; did you mean "short"? Expected one of: none, total, short, detailed"#
            ),
            "{err}"
        );
        let err = "verbose".parse::<TimingMode>().unwrap_err();
        assert!(!err.contains("did you mean"), "{err}");
    }

    /// A task declaring an `args.passthrough()` bucket promises to act on what
    /// the CLI routes into it. These four pin the whole contract: the task gets
    /// to run first (it may want to inspect the flags), a claim satisfies the
    /// promise, a bare read does not, and an empty bucket is never a complaint.
    /// Anything that reaches a Bazel server must be stopped *before* it does:
    /// the flags are missing from the command line we would run, and an
    /// unclaimed startup option means we would even be talking to the wrong
    /// server. Finding that out after a build costs the whole build.
    #[test]
    fn reaching_bazel_without_claiming_fails_before_the_spawn() {
        for call in [
            r#"ctx.bazel.build("//...", stdout = None, stderr = None).wait()"#,
            r#"ctx.bazel.query("//...")"#,
            r#"ctx.bazel.info()"#,
            "ctx.bazel.shutdown()",
            "ctx.bazel.health_check()",
            "ctx.bazel.recover_poisoned_sandbox()",
            "ctx.bazel.version()",
        ] {
            let code = format!(
                r#"
def _impl(ctx):
    {call}
    return 0

t = task(implementation = _impl, args = {{"rest": args.passthrough(position = "post_command")}})
"#
            );
            let err = crate::test::eval(&code)
                .with_fake_bazel()
                .with_string_list_args([("rest", vec!["--jobs=8"])])
                .run_task(0)
                .expect_err("the invocation must be refused");
            let message = format!("{err:?}");
            assert!(
                message.contains("--jobs=8") && message.contains("about to run bazel"),
                "{call}: expected the claim diagnostic, got: {message}",
            );
        }
    }

    /// Claiming first lets the same task through to the spawn.
    #[test]
    fn spawning_bazel_after_claiming_is_allowed() {
        let code = r#"
def _impl(ctx):
    _ = ctx.args.claim("rest")
    ctx.bazel.build("//...", stdout = None, stderr = None).wait()
    return 0

t = task(implementation = _impl, args = {"rest": args.passthrough(position = "post_command")})
"#;
        crate::test::eval(code)
            .with_fake_bazel()
            .with_string_list_args([("rest", vec!["--jobs=8"])])
            .run_task(0)
            .expect("a claimed bucket lets the invocation run");
    }

    const PASSTHROUGH_TASK: &str = r#"
def _claims(ctx):
    _ = ctx.args.claim("rest")
    return 0

def _reads(ctx):
    _ = ctx.args.rest
    return 0

def _fails(ctx):
    return 1

claims = task(implementation = _claims, args = {"rest": args.passthrough(position = "post_command")})
reads = task(implementation = _reads, args = {"rest": args.passthrough(position = "post_command")})
fails = task(implementation = _fails, args = {"rest": args.passthrough(position = "post_command")})
"#;

    fn run_passthrough_task(index: usize, routed: Vec<&str>) -> Option<u8> {
        crate::test::eval(PASSTHROUGH_TASK)
            .with_string_list_args([("rest", routed)])
            .run_task(index)
            .expect("task runs")
    }

    #[test]
    fn claiming_routed_flags_satisfies_the_contract() {
        assert_eq!(run_passthrough_task(0, vec!["--jobs=8"]), Some(0));
    }

    /// Reading is inspecting, not forwarding — the flags still went nowhere.
    #[test]
    fn reading_routed_flags_without_claiming_fails_the_task() {
        assert_eq!(
            run_passthrough_task(1, vec!["--jobs=8"]),
            Some(passthrough::EXIT_UNCLAIMED)
        );
    }

    /// The common case: a task declares a bucket, the user routed nothing into
    /// it, and nobody had to claim anything.
    #[test]
    fn an_empty_bucket_is_not_a_failure() {
        assert_eq!(run_passthrough_task(1, vec![]), Some(0));
    }

    /// A task that concluded with its own non-zero code keeps it: its failure is
    /// the more useful story, so the dropped flags are reported as a warning
    /// rather than replacing the exit code. (A task that hard-errors never
    /// reaches the check at all.)
    #[test]
    fn a_failing_task_keeps_its_own_exit_code() {
        assert_eq!(run_passthrough_task(2, vec!["--jobs=8"]), Some(1));
    }

    #[test]
    fn task_label_brackets_kind_when_name_carries_info() {
        let no_group: &[String] = &[];
        // Meaningful name (explicit --task:name or CI-derived) → `<name> [<kind>]`,
        // on or off CI.
        assert_eq!(
            task_label_for(no_group, "format", "format-repeat-2", true, false),
            "format-repeat-2 [format]"
        );
        // On CI, any distinct name is bracketed even if not flagged meaningful.
        assert_eq!(
            task_label_for(no_group, "test", "test-ci-linux", false, true),
            "test-ci-linux [test]"
        );
        // Local autogenerated placeholder (not meaningful, off CI) → just the kind.
        assert_eq!(
            task_label_for(no_group, "format", "format-brash-cherries", false, false),
            "format task"
        );
        // name == kind → no redundant bracket, even meaningful or on CI.
        assert_eq!(
            task_label_for(no_group, "lint", "lint", true, true),
            "lint task"
        );
    }

    #[test]
    fn task_label_prefixes_group_as_command_path() {
        let auth: &[String] = &["auth".to_string()];
        // A grouped task shows its full command path (space-joined), matching the
        // CLI invocation `aspect auth configure`.
        assert_eq!(
            task_label_for(auth, "configure", "configure-brash-cherries", false, false),
            "auth configure task"
        );
        // The bracketed-name form brackets the whole path.
        assert_eq!(
            task_label_for(auth, "configure", "my-run", true, false),
            "my-run [auth configure]"
        );
        // A top-level task (no group) is unchanged.
        assert_eq!(
            task_label_for(&[], "build", "build", false, false),
            "build task"
        );
    }

    fn phase(name: &str, emoji: &str, secs: u64) -> PhaseRecord {
        PhaseRecord {
            name: name.to_string(),
            description: format!("{name} desc"),
            duration: Duration::from_secs(secs),
            interrupted: false,
            emoji: emoji.to_string(),
            display_name: String::new(),
            retry_of: String::new(),
        }
    }

    #[test]
    fn timing_mode_from_str_parses_all_levels() {
        assert_eq!("none".parse::<TimingMode>(), Ok(TimingMode::None));
        assert_eq!("total".parse::<TimingMode>(), Ok(TimingMode::Total));
        assert_eq!("short".parse::<TimingMode>(), Ok(TimingMode::Short));
        assert_eq!("detailed".parse::<TimingMode>(), Ok(TimingMode::Detailed));
    }

    #[test]
    fn timing_mode_from_str_rejects_invalid() {
        let err = "verbose".parse::<TimingMode>().unwrap_err();
        assert!(
            err.contains("none, total, short, detailed"),
            "error should list valid levels, got: {err}"
        );
    }

    #[test]
    fn timing_segment_suppressed_for_none() {
        let d = Duration::from_secs(5);
        assert_eq!(render_timing_segment(TimingMode::None, d), "");
        for mode in [TimingMode::Total, TimingMode::Short, TimingMode::Detailed] {
            assert_eq!(
                render_timing_segment(mode, d),
                format!(" in {}", format_duration(d)),
                "{mode:?} should keep the total"
            );
        }
    }

    #[test]
    fn phase_breakdown_empty_for_none_and_total() {
        let phases = [phase("setup", "🔧", 2), phase("build", "🔨", 3)];
        assert_eq!(
            render_phase_breakdown(&phases, TimingMode::None, false, false, true),
            ""
        );
        assert_eq!(
            render_phase_breakdown(&phases, TimingMode::Total, false, false, true),
            ""
        );
    }

    #[test]
    fn phase_breakdown_without_emoji_keeps_bare_titles() {
        let phases = [phase("setup", "🔧", 2), phase("build", "🔨", 3)];
        let short = render_phase_breakdown(&phases, TimingMode::Short, false, false, false);
        assert!(short.starts_with(" — Setup "), "{short}");
        assert!(!short.contains('🔧') && !short.contains('🔨'), "{short}");
        let detailed = render_phase_breakdown(&phases, TimingMode::Detailed, false, false, false);
        let rows: Vec<&str> = detailed.lines().filter(|l| !l.is_empty()).collect();
        assert!(rows[0].trim_start().starts_with("Setup "), "{detailed}");
        assert!(rows[1].trim_start().starts_with("Build "), "{detailed}");
    }

    /// The phase a task was in when it ended non-zero says how the task
    /// ended: `failed`, or `cancelled` where the verdict reads `Cancelled`.
    #[test]
    fn phase_breakdown_names_how_the_interrupted_phase_ended() {
        let build = PhaseRecord {
            interrupted: true,
            ..phase("build", "", 3)
        };
        let phases = [phase("setup", "", 2), build];
        for (cancelled, ended) in [(false, "failed"), (true, "cancelled")] {
            let short = render_phase_breakdown(&phases, TimingMode::Short, true, cancelled, false);
            assert_eq!(short, format!(" — Setup 2.0s · Build ({ended} after 3.0s)"));
            let detailed =
                render_phase_breakdown(&phases, TimingMode::Detailed, true, cancelled, false);
            let rows: Vec<&str> = detailed.lines().filter(|l| !l.is_empty()).collect();
            assert!(rows[0].ends_with("setup desc"), "{detailed}");
            assert!(
                rows[1].ends_with(&format!("build desc ({ended})")),
                "{detailed}"
            );
        }
    }

    #[test]
    fn phase_breakdown_short_is_inline() {
        let phases = [phase("setup", "🔧", 2), phase("build", "🔨", 3)];
        let out = render_phase_breakdown(&phases, TimingMode::Short, false, false, true);
        assert!(out.starts_with(" — "), "Short form is inline; got: {out}");
        assert!(
            out.contains(" · "),
            "Short form joins phases with ·; got: {out}"
        );
    }

    /// The verdict's breakdown draws the theme's icon for a phase's id, and
    /// for a retry with none of its own, the icon of the phase it retries.
    #[test]
    fn themed_phases_take_a_retried_phases_icon() {
        let library = aspect_theme::Library {
            config: [(
                "t".to_owned(),
                serde_json::json!({"extends": "aspect-dark", "icons": {"phase.build": "🎁"}}),
            )]
            .into(),
            ..Default::default()
        };
        let palette = aspect_theme::Palette::new(library.load("t").unwrap(), None, false);
        let identity = crate::console::TaskIdentity {
            kind: "t".into(),
            group: vec![],
            name: "t".into(),
            path: "t".into(),
        };
        let console = crate::console::Console::bare(identity, crate::console::Host::default())
            .with_palette(&palette);
        let retry = PhaseRecord {
            retry_of: "build".into(),
            ..phase("build_retry_2", "🔨", 1)
        };
        let themed = super::themed_phases(
            &console,
            &[phase("build", "🔨", 1), retry, phase("test", "🧪", 1)],
        );
        let emoji: Vec<&str> = themed.iter().map(|p| p.emoji.as_str()).collect();
        assert_eq!(emoji, ["🎁", "🎁", "🧪"]);
    }

    /// The detailed breakdown aligns its columns by terminal cells, as
    /// `std.term.width` counts them, whatever the icon: a one-cell symbol
    /// (`★`), a two-cell emoji, an emoji with its presentation selector
    /// (`⚠️`) and a ZWJ sequence, beside a bare name.
    #[test]
    fn detailed_breakdown_aligns_any_icon_by_terminal_cells() {
        let out = render_phase_breakdown(
            &[
                phase("one", "★", 1),
                phase("two", "🔨", 1),
                phase("selected", "⚠\u{fe0f}", 1),
                phase("joined", "🧑\u{200d}🎄", 1),
                phase("bare", "", 1),
            ],
            TimingMode::Detailed,
            false,
            false,
            true,
        );
        let duration_cols: Vec<usize> = out
            .lines()
            .filter(|l| !l.is_empty())
            .map(|l| cell_width(&l[..l.find("1.0s").unwrap()]))
            .collect();
        assert_eq!(duration_cols.len(), 5, "{out}");
        assert!(
            duration_cols.windows(2).all(|w| w[0] == w[1]),
            "durations misaligned: {duration_cols:?}\n{out}"
        );
        assert_eq!(cell_width("★"), 1);
        assert_eq!(cell_width("⚠\u{fe0f}"), 2);
    }

    #[test]
    fn detailed_breakdown_aligns_description_column_across_rows() {
        // Mix an emoji-prefixed phase with a bare-ASCII phase of a different
        // name length, so codepoint-count and cell-count diverge between rows
        // — the exact case the old `chars().count()` padding misaligned. The
        // description column (after the fixed-width duration field) must land
        // at the same display cell on every row.
        let out = render_phase_breakdown(
            &[phase("setup", "🔧", 2), phase("compute_digests", "", 1)],
            TimingMode::Detailed,
            false,
            false,
            true,
        );
        let desc_cols: Vec<usize> = out
            .lines()
            .filter(|l| !l.is_empty())
            .map(|l| {
                // Description is the last column; it starts after the final
                // run of 2+ spaces separating it from the duration field.
                let gap = l.rfind("  ").unwrap();
                cell_width(&l[..gap + 2])
            })
            .collect();
        assert_eq!(desc_cols.len(), 2);
        assert_eq!(
            desc_cols[0], desc_cols[1],
            "description columns misaligned: {out:?}"
        );
    }

    /// A user-global config outside the project evaluates under its own
    /// module scope: its relative `load()` resolves within the user config
    /// dir, and because it runs last, its writes win over the project config.
    #[test]
    fn user_scoped_config_loads_locally_and_wins_over_project_config() {
        let proj = tempfile::tempdir().unwrap();
        let user_dir = tempfile::tempdir().unwrap();

        let script = proj.path().join("hello.axl");
        std::fs::write(
            &script,
            r#"
def _impl(ctx):
    pass

hello = task(
    implementation = _impl,
    args = {"greeting": args.string(default = "default")},
)
"#,
        )
        .unwrap();
        let proj_config = proj.path().join("config.axl");
        std::fs::write(
            &proj_config,
            r#"
def config(ctx):
    ctx.tasks["hello"].args.greeting = "project"
"#,
        )
        .unwrap();

        let user_config = user_dir.path().join("config.axl");
        std::fs::write(
            user_dir.path().join("greeting.axl"),
            r#"USER_GREETING = "user""#,
        )
        .unwrap();
        std::fs::write(
            &user_config,
            r#"
load("./greeting.axl", "USER_GREETING")

def config(ctx):
    ctx.tasks["hello"].args.greeting = USER_GREETING
"#,
        )
        .unwrap();

        let rt = tokio::runtime::Runtime::new().unwrap();
        let _g = rt.enter();

        let modules: Vec<Mod> = vec![];
        let root_mod = Mod::new(
            proj.path().to_path_buf(),
            "_root".to_string(),
            proj.path().to_path_buf(),
        );
        let user_mod = Mod::user_config_scope(user_dir.path().to_path_buf());

        ModuleEnv::with(|env| -> anyhow::Result<()> {
            let loader = Loader::new(
                "test".to_string(),
                proj.path().to_path_buf(),
                proj.path().to_path_buf(),
                None,
                &modules,
            );
            let mut mpe = MultiPhaseEval::new(env, &loader);
            assert!(mpe.eval(&[script], &root_mod, &modules).is_empty());
            assert!(
                mpe.execute_configs(&[
                    (proj_config.as_path(), &root_mod),
                    (user_config.as_path(), &user_mod),
                ])
                .is_empty()
            );

            let tasks = mpe.tasks();
            assert_eq!(tasks.len(), 1);
            let overrides = tasks[0]
                .overrides()
                .downcast_ref::<Arguments>()
                .expect("overrides is an Arguments");
            assert_eq!(
                overrides
                    .get("greeting")
                    .expect("greeting override set")
                    .to_repr(),
                r#""user""#
            );
            Ok(())
        })
        .unwrap();
    }

    /// Phase 1 registers the modules' tasks, the builtin module's first,
    /// before the workspace's own: its discovered scripts, then its
    /// `use_task` files. `ctx.tasks` lists them in that order.
    #[test]
    fn modules_load_before_the_workspace_files() {
        let task = |name: &str| {
            format!(
                "def _impl(ctx):\n    pass\n\n{name} = task(implementation = _impl, args = {{}})\n"
            )
        };
        let dir = tempfile::tempdir().unwrap();
        let module = |name: &str, kind: &str| {
            let root = dir.path().join(name);
            std::fs::create_dir_all(&root).unwrap();
            std::fs::write(root.join(format!("{kind}.axl")), task(kind)).unwrap();
            let mut r#mod = Mod::new(root.clone(), name.to_string(), root.clone());
            r#mod
                .declare(UseKind::Task, format!("{kind}.axl"), vec![kind.to_string()])
                .unwrap();
            r#mod
        };
        let modules = vec![
            module(AXL_BUILTIN_MODULE_NAME, "builtin"),
            module("dep", "dep"),
        ];
        let root_mod = module("_root", "used");
        let script = root_mod.root.join("script.axl");
        std::fs::write(&script, task("script")).unwrap();

        let rt = tokio::runtime::Runtime::new().unwrap();
        let _g = rt.enter();
        ModuleEnv::with(|env| -> anyhow::Result<()> {
            let loader = Loader::new(
                "test".to_string(),
                root_mod.root.clone(),
                root_mod.root.clone(),
                None,
                &modules,
            );
            let mut mpe = MultiPhaseEval::new(env, &loader);
            let failures = mpe.eval(std::slice::from_ref(&script), &root_mod, &modules);
            assert!(failures.is_empty(), "{:?}", failures.files);
            let kinds: Vec<String> = mpe.tasks().iter().map(|t| t.kind()).collect();
            assert_eq!(kinds, ["builtin", "dep", "script", "used"]);
            Ok(())
        })
        .unwrap();
    }

    /// Phase 1 registers the dependencies' tasks and features in the order
    /// the workspace's `MODULE.aspect` declares the dependencies, and each
    /// dependency's in the order its own `MODULE.aspect` declares them,
    /// whatever their names and paths sort as.
    #[test]
    fn dependencies_register_in_declaration_order() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("repo");
        std::fs::create_dir_all(&ws).unwrap();
        let flags = "auto_use_tasks = True, auto_use_features = True";
        std::fs::write(
            ws.join(AXL_MODULE_FILE),
            format!(
                "axl_local_dep(name = \"zed\", path = \"zed\", {flags})\n\
                 axl_local_dep(name = \"abc\", path = \"abc\", {flags})\n"
            ),
        )
        .unwrap();
        for (dep, title) in [("zed", "Zed"), ("abc", "Abc")] {
            let root = ws.join(dep);
            std::fs::create_dir_all(&root).unwrap();
            for file in ["z", "a"] {
                std::fs::write(
                    root.join(format!("{file}.axl")),
                    format!(
                        "def _impl(ctx):\n    pass\n\n\
                         {dep}_{file} = task(implementation = _impl, args = {{}})\n"
                    ),
                )
                .unwrap();
            }
            for file in ["y", "b"] {
                std::fs::write(
                    root.join(format!("{file}.axl")),
                    format!(
                        "def _impl(ctx):\n    pass\n\n\
                         {title}{} = feature(implementation = _impl)\n",
                        file.to_uppercase()
                    ),
                )
                .unwrap();
            }
            std::fs::write(
                root.join(AXL_MODULE_FILE),
                format!(
                    "use_feature(\"y.axl\", \"{title}Y\")\n\
                     use_task(\"z.axl\", \"{dep}_z\")\n\
                     use_feature(\"b.axl\", \"{title}B\")\n\
                     use_task(\"a.axl\", \"{dep}_a\")\n"
                ),
            )
            .unwrap();
        }

        let rt = tokio::runtime::Runtime::new().unwrap();
        let _g = rt.enter();
        let evaluator = ModEvaluator::new(ws.clone());
        let root_mod = evaluator
            .evaluate(AXL_ROOT_MODULE_NAME.to_string(), ws.clone())
            .unwrap();
        let store = DiskStore::with_cache_root(ws.clone(), dir.path().join("cache"));
        let modules: Vec<Mod> = rt
            .block_on(store.expand_store(&root_mod, vec![]))
            .unwrap()
            .into_iter()
            .map(|(name, root, auto_use)| evaluator.evaluate_dep(name, root, auto_use).unwrap())
            .collect();
        ModuleEnv::with(|env| -> anyhow::Result<()> {
            let loader = Loader::new("test".to_string(), ws.clone(), ws.clone(), None, &modules);
            let mut mpe = MultiPhaseEval::new(env, &loader);
            let failures = mpe.eval(&[], &root_mod, &modules);
            assert!(failures.is_empty(), "{:?}", failures.files);
            let tasks: Vec<String> = mpe.tasks().iter().map(|t| t.kind()).collect();
            assert_eq!(tasks, ["zed-z", "zed-a", "abc-z", "abc-a"]);
            let features: Vec<String> = mpe
                .features()
                .iter()
                .map(|f| f.export_name().unwrap_or_default())
                .collect();
            assert_eq!(features, ["ZedY", "ZedB", "AbcY", "AbcB"]);
            Ok(())
        })
        .unwrap();
    }

    /// A `use_feature` declaration registers every symbol it names, in
    /// order, and one naming none registers nothing. A declaration with a
    /// symbol the file lacks registers none of its symbols.
    #[test]
    fn a_feature_declaration_registers_each_of_its_symbols() {
        let proj = tempfile::tempdir().unwrap();
        std::fs::write(
            proj.path().join("f.axl"),
            "def _impl(ctx):\n    pass\n\n\
             A = feature(implementation = _impl)\n\
             B = feature(implementation = _impl)\n\
             C = feature(implementation = _impl)\n",
        )
        .unwrap();
        let mut root_mod = Mod::new(
            proj.path().to_path_buf(),
            AXL_ROOT_MODULE_NAME.to_string(),
            proj.path().to_path_buf(),
        );
        let symbols = |names: &[&str]| names.iter().map(|n| n.to_string()).collect();
        for names in [&["B", "A"][..], &[], &["C", "Missing"]] {
            root_mod
                .declare(UseKind::Feature, "f.axl".to_string(), symbols(names))
                .unwrap();
        }

        let rt = tokio::runtime::Runtime::new().unwrap();
        let _g = rt.enter();
        let modules = vec![];
        ModuleEnv::with(|env| -> anyhow::Result<()> {
            let loader = Loader::new(
                "test".to_string(),
                proj.path().to_path_buf(),
                proj.path().to_path_buf(),
                None,
                &modules,
            );
            let mut mpe = MultiPhaseEval::new(env, &loader);
            let failures = mpe.eval(&[], &root_mod, &modules);
            let failed: Vec<String> = failures.files.iter().map(|f| f.error.to_string()).collect();
            assert_eq!(failed.len(), 1, "{failed:?}");
            assert!(failed[0].contains("Missing"), "{failed:?}");
            let features: Vec<String> = mpe
                .features()
                .iter()
                .map(|f| f.export_name().unwrap_or_default())
                .collect();
            assert_eq!(features, ["B", "A"]);
            Ok(())
        })
        .unwrap();
    }

    /// Each task records the file that registered it: in phase 1 the file
    /// exporting it, its own or one that loaded it from elsewhere, or the
    /// workspace's `MODULE.aspect` for its own `use_task`; in phase 2 the
    /// config that ran `ctx.tasks.add`, even through a helper of the
    /// workspace's or of a dependency, and even when the config then
    /// failed.
    #[test]
    fn a_task_records_the_file_that_registered_it() {
        let dir = tempfile::tempdir().unwrap();
        let builtin_root = dir.path().join("aspect");
        std::fs::create_dir_all(&builtin_root).unwrap();
        let defined = builtin_root.join("b.axl");
        std::fs::write(
            &defined,
            "def _impl(ctx):\n    pass\n\nb = task(implementation = _impl, args = {})\n\
             c = task(group = [\"g\"], implementation = _impl, args = {})\n\
             d = task(group = [\"h\"], implementation = _impl, args = {})\n\
             e = task(group = [\"i\"], implementation = _impl, args = {})\n",
        )
        .unwrap();
        let mut aspect = Mod::new(
            builtin_root.clone(),
            AXL_BUILTIN_MODULE_NAME.to_string(),
            builtin_root.clone(),
        );
        aspect
            .declare(UseKind::Task, "b.axl".to_string(), vec!["b".to_string()])
            .unwrap();
        let dep_root = dir.path().join("dep");
        std::fs::create_dir_all(&dep_root).unwrap();
        std::fs::write(
            dep_root.join("helper.axl"),
            "def add_there(ctx, t):\n    ctx.tasks.add(t)\n",
        )
        .unwrap();
        let dep = Mod::new(dep_root.clone(), "dep".to_string(), dep_root.clone());
        let modules = vec![aspect, dep];
        let proj = dir.path().join("proj");
        std::fs::create_dir_all(proj.join("lib")).unwrap();
        std::fs::write(
            proj.join("lib/helper.axl"),
            "def add_here(ctx, t):\n    ctx.tasks.add(t)\n",
        )
        .unwrap();
        let used = proj.join("tools/u.axl");
        std::fs::create_dir_all(proj.join("tools")).unwrap();
        std::fs::write(
            &used,
            "def _impl(ctx):\n    pass\n\nu = task(implementation = _impl, args = {})\n",
        )
        .unwrap();
        let mut root_mod = Mod::new(proj.clone(), AXL_ROOT_MODULE_NAME.to_string(), proj.clone());
        root_mod
            .declare(
                UseKind::Task,
                "tools/u.axl".to_string(),
                vec!["u".to_string()],
            )
            .unwrap();
        let script = proj.join("again.axl");
        std::fs::write(&script, "load(\"@aspect//b.axl\", _b = \"b\")\n\nb = _b\n").unwrap();
        let config = proj.join("config.axl");
        std::fs::write(
            &config,
            "load(\"@aspect//b.axl\", \"c\", \"d\")\n\
             load(\"./lib/helper.axl\", \"add_here\")\n\
             load(\"@dep//helper.axl\", \"add_there\")\n\n\
             def config(ctx):\n    add_here(ctx, c)\n    add_there(ctx, d)\n",
        )
        .unwrap();
        let failing = proj.join("failing/config.axl");
        std::fs::create_dir_all(proj.join("failing")).unwrap();
        std::fs::write(
            &failing,
            "load(\"@aspect//b.axl\", \"e\")\n\n\
             def config(ctx):\n    ctx.tasks.add(e)\n    fail(\"after adding\")\n",
        )
        .unwrap();

        let rt = tokio::runtime::Runtime::new().unwrap();
        let _g = rt.enter();
        ModuleEnv::with(|env| -> anyhow::Result<()> {
            let loader = Loader::new(
                "test".to_string(),
                proj.clone(),
                proj.clone(),
                None,
                &modules,
            );
            let mut mpe = MultiPhaseEval::new(env, &loader);
            let failures = mpe.eval(std::slice::from_ref(&script), &root_mod, &modules);
            assert!(failures.is_empty(), "{:?}", failures.files);
            let failures = mpe.execute_configs(&[
                (config.as_path(), &root_mod),
                (failing.as_path(), &root_mod),
            ]);
            let failed: Vec<&std::path::Path> =
                failures.files.iter().map(|f| f.path.as_path()).collect();
            assert_eq!(failed, [failing.as_path()], "{:?}", failures.files);
            let seen: Vec<(PathBuf, Option<Registration>)> = mpe
                .tasks()
                .iter()
                .map(|t| (t.path().clone(), t.registration()))
                .collect();
            assert_eq!(
                seen,
                [
                    (
                        defined.clone(),
                        Some(Registration::Exported(defined.clone()))
                    ),
                    (
                        defined.clone(),
                        Some(Registration::Exported(script.clone()))
                    ),
                    (
                        used.clone(),
                        Some(Registration::Used(proj.join("MODULE.aspect")))
                    ),
                    (defined.clone(), Some(Registration::Added(config.clone()))),
                    (defined.clone(), Some(Registration::Added(config.clone()))),
                    (defined.clone(), Some(Registration::Added(failing.clone()))),
                ]
            );
            Ok(())
        })
        .unwrap();
    }

    /// Phase 1 leaves the builtin module's internal task files unloaded when
    /// told to, nothing of them evaluated (not even a load that would
    /// fail), and loads them by default; a repository's own `private/task/`
    /// file is no internal one and always loads.
    #[test]
    fn internal_task_files_load_only_when_wanted() {
        let builtin = tempfile::tempdir().unwrap();
        let task = "def _impl(ctx):\n    pass\n\nt = task(implementation = _impl, args = {})\n";
        std::fs::create_dir_all(builtin.path().join("private/task")).unwrap();
        std::fs::write(
            builtin.path().join("private/task/t.axl"),
            format!("load(\"./helper.axl\", \"HELPER\")\n{task}"),
        )
        .unwrap();
        std::fs::write(
            builtin.path().join("private/task/helper.axl"),
            "HELPER = 1\n",
        )
        .unwrap();
        let proj = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(proj.path().join("private/task")).unwrap();
        std::fs::write(
            proj.path().join("private/task/mine.axl"),
            task.replace("t = task", "mine = task"),
        )
        .unwrap();

        let rt = tokio::runtime::Runtime::new().unwrap();
        let _g = rt.enter();
        let mut aspect = Mod::new(
            builtin.path().to_path_buf(),
            AXL_BUILTIN_MODULE_NAME.to_string(),
            builtin.path().to_path_buf(),
        );
        aspect
            .declare(
                UseKind::Task,
                "private/task/t.axl".to_string(),
                vec!["t".to_string()],
            )
            .unwrap();
        let modules = vec![aspect];
        let mut root_mod = Mod::new(
            proj.path().to_path_buf(),
            "_root".to_string(),
            proj.path().to_path_buf(),
        );
        root_mod
            .declare(
                UseKind::Task,
                "private/task/mine.axl".to_string(),
                vec!["mine".to_string()],
            )
            .unwrap();
        for load in [false, true] {
            // Broken unless left out: what it loads is gone.
            if !load {
                std::fs::remove_file(builtin.path().join("private/task/helper.axl")).ok();
            } else {
                std::fs::write(
                    builtin.path().join("private/task/helper.axl"),
                    "HELPER = 1\n",
                )
                .unwrap();
            }
            ModuleEnv::with(|env| -> anyhow::Result<()> {
                let loader = Loader::new(
                    "test".to_string(),
                    proj.path().to_path_buf(),
                    proj.path().to_path_buf(),
                    None,
                    &modules,
                );
                let mut mpe = MultiPhaseEval::new(env, &loader);
                mpe.load_internal_tasks(load);
                let failures = mpe.eval(&[], &root_mod, &modules);
                assert!(failures.is_empty(), "load {load}: {:?}", failures.files);
                assert_eq!(mpe.internal_task_count(), usize::from(load), "load {load}");
                assert_eq!(mpe.tasks().len(), 1 + usize::from(load), "load {load}");
                Ok(())
            })
            .unwrap();
        }
    }

    /// Runs a project config that loads `GREETING` through `facade.axl` and
    /// returns the config errors. `facade.axl` itself loads `GREETING` from
    /// `greeting.axl`; `facade` is the rest of its source.
    fn config_errors_loading_through(facade: &str) -> Vec<String> {
        let proj = tempfile::tempdir().unwrap();
        let script = proj.path().join("hello.axl");
        std::fs::write(
            &script,
            "def _impl(ctx):\n    pass\n\nhello = task(implementation = _impl, args = {})\n",
        )
        .unwrap();
        std::fs::write(proj.path().join("greeting.axl"), r#"GREETING = "hi""#).unwrap();
        std::fs::write(proj.path().join("facade.axl"), facade).unwrap();
        let config = proj.path().join("config.axl");
        std::fs::write(
            &config,
            "load(\"./facade.axl\", \"GREETING\")\n\ndef config(ctx):\n    print(GREETING)\n",
        )
        .unwrap();

        let rt = tokio::runtime::Runtime::new().unwrap();
        let _g = rt.enter();
        let modules: Vec<Mod> = vec![];
        let root_mod = Mod::new(
            proj.path().to_path_buf(),
            "_root".to_string(),
            proj.path().to_path_buf(),
        );
        ModuleEnv::with(|env| -> anyhow::Result<Vec<String>> {
            let loader = Loader::new(
                "test".to_string(),
                proj.path().to_path_buf(),
                proj.path().to_path_buf(),
                None,
                &modules,
            );
            let mut mpe = MultiPhaseEval::new(env, &loader);
            assert!(mpe.eval(&[script], &root_mod, &modules).is_empty());
            let failures = mpe.execute_configs(&[(config.as_path(), &root_mod)]);
            let mut errors: Vec<String> = failures.files.iter().map(|f| format!("{f:?}")).collect();
            errors.extend(failures.ended.iter().map(|e| format!("{e:?}")));
            Ok(errors)
        })
        .unwrap()
    }

    /// A discovered script's `task_group()` declarations are recorded with
    /// its tasks, keyed by their command path.
    #[test]
    fn a_discovered_script_registers_its_group_declarations() {
        let proj = tempfile::tempdir().unwrap();
        let script = proj.path().join("deploy.axl");
        std::fs::write(
            &script,
            r#"
def _impl(ctx):
    pass

deploy = task_group(description = "Ship it", category = "Release")
canary = task_group(group = ["deploy"])
rollout = task(group = ["deploy", "canary"], implementation = _impl)
"#,
        )
        .unwrap();

        let rt = tokio::runtime::Runtime::new().unwrap();
        let _g = rt.enter();
        let modules: Vec<Mod> = vec![];
        let root_mod = Mod::new(
            proj.path().to_path_buf(),
            "_root".to_string(),
            proj.path().to_path_buf(),
        );
        let (groups, tasks) = ModuleEnv::with(|env| -> anyhow::Result<_> {
            let loader = Loader::new(
                "test".to_string(),
                proj.path().to_path_buf(),
                proj.path().to_path_buf(),
                None,
                &modules,
            );
            let mut mpe = MultiPhaseEval::new(env, &loader);
            assert!(mpe.eval(&[script.clone()], &root_mod, &modules).is_empty());
            Ok((mpe.task_groups(), mpe.task_paths()))
        })
        .unwrap();
        assert_eq!(tasks, ["deploy canary rollout"]);
        let registered: Vec<String> = groups.iter().map(|g| g.module.clone()).collect();
        let mut groups: Vec<_> = groups
            .into_iter()
            .map(|g| (g.path, g.description, g.category))
            .collect();
        groups.sort();
        assert!(registered.iter().all(|m| m == "_root"), "{registered:?}");
        assert_eq!(
            groups,
            [
                (
                    vec!["deploy".to_string()],
                    "Ship it".to_string(),
                    "Release".to_string()
                ),
                (
                    vec!["deploy".to_string(), "canary".to_string()],
                    String::new(),
                    String::new()
                ),
            ]
        );
    }

    /// A `load` binds privately, as in Bazel and Buck2: a name a file only
    /// loads cannot be loaded from it.
    #[test]
    fn a_loaded_name_is_not_reexported() {
        let errors = config_errors_loading_through(r#"load("./greeting.axl", "GREETING")"#);
        assert!(
            errors.iter().any(|e| e.contains("GREETING")),
            "expected a load error naming GREETING, got {errors:?}"
        );
    }

    /// Re-exporting takes an explicit top-level binding of a private alias.
    #[test]
    fn an_explicit_binding_reexports_a_loaded_name() {
        let errors = config_errors_loading_through(
            "load(\"./greeting.axl\", _GREETING = \"GREETING\")\n\nGREETING = _GREETING\n",
        );
        assert!(errors.is_empty(), "{errors:?}");
    }
}

pub struct FinishedEval;
