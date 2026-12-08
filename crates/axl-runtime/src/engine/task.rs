use std::cell::RefCell;
use std::path::PathBuf;

use allocative::Allocative;
use derive_more::Display;
use starlark::collections::SmallMap;
use starlark::environment::GlobalsBuilder;
use starlark::environment::Methods;
use starlark::environment::MethodsBuilder;
use starlark::environment::MethodsStatic;
use starlark::starlark_module;
use starlark::starlark_simple_value;
use starlark::typing::ParamIsRequired;
use starlark::typing::ParamSpec;
use starlark::values;
use starlark::values::FrozenValue;
use starlark::values::Heap;
use starlark::values::NoSerialize;
use starlark::values::ProvidesStaticType;
use starlark::values::StarlarkValue;
use starlark::values::Trace;
use starlark::values::Value;
use starlark::values::ValueLike;
use starlark::values::dict::UnpackDictEntries;
use starlark::values::list::UnpackList;
use starlark::values::none::NoneType;
use starlark::values::starlark_value;
use starlark::values::typing::StarlarkCallableParamSpec;

use crate::console::{AUDIENCES, DeclaredPreset, check_preset_name};

use super::arg::Arg;
use super::arguments::Arguments;
use super::category;
use super::names::{to_command_name, to_display_name, validate_arg_name, validate_command_name};
use super::store::Env;
use super::task_context::TaskContext;

pub const MAX_TASK_GROUPS: usize = 5;

/// The long flag no task or feature arg may take: `--tui` is the CLI's
/// own, taken off the command line before Clap sees it, so such an arg
/// could never be set there.
pub const TUI_LONG: &str = "tui";

/// How the TUI shows a task's runs (the `display=` kwarg).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Allocative)]
pub enum TaskDisplay {
    /// In the TUI's pane, until the run starts a Bazel build, which moves it
    /// to its run view (`"pane"`, the default).
    #[default]
    Pane,
    /// In its run view from its start (`"view"`).
    View,
    /// With the terminal to itself (`"terminal"`): it prompts its user, or
    /// hands the terminal to a program it runs (`aspect run`), so it never
    /// runs as a child of a screen that holds the terminal (the TUI); the
    /// TUI gives it the terminal instead.
    Terminal,
}

impl TaskDisplay {
    /// The `display=` value `text` names; an error listing the three
    /// otherwise.
    pub fn parse(text: &str) -> anyhow::Result<TaskDisplay> {
        match text {
            "pane" => Ok(TaskDisplay::Pane),
            "view" => Ok(TaskDisplay::View),
            "terminal" => Ok(TaskDisplay::Terminal),
            other => Err(anyhow::anyhow!(
                "task display must be \"pane\", \"view\" or \"terminal\", got {other:?}"
            )),
        }
    }

    /// The `display=` value for it.
    pub fn as_str(self) -> &'static str {
        match self {
            TaskDisplay::Pane => "pane",
            TaskDisplay::View => "view",
            TaskDisplay::Terminal => "terminal",
        }
    }
}

pub trait TaskLike<'v> {
    /// Full arg map (CLI-exposed + Custom).
    fn args(&self) -> &SmallMap<String, Arg>;
    /// One-line summary shown in the task list. Empty means use the "defined in" fallback.
    fn summary(&self) -> &String;
    /// Extended description shown only in `--help`, after the summary. Empty means omit.
    fn description(&self) -> &String;
    /// Which section of `aspect --help` lists the task (the `category=`
    /// kwarg), as [`category::normalize`] stores it: a known category id or
    /// a section title of its own. Empty means uncategorised. A task in a
    /// group is listed under its group, and this counts toward the group's.
    fn category(&self) -> &String;
    /// The task kind's display label (Title-Cased kind, or the `friendly_kind=`
    /// kwarg). Distinct from the per-invocation display name set at runtime.
    fn friendly_kind(&self) -> String;
    /// Whether `--help` lists the `--task:*` flags and the features footer
    /// (the `show_task_options=` kwarg). The flags parse either way.
    fn show_task_options(&self) -> bool;
    /// Whether a run keeps an entry in the task history (the
    /// `keep_history=` kwarg).
    fn keep_history(&self) -> bool;
    /// How the TUI shows its runs (the `display=` kwarg): in its pane, in
    /// their run view from their start, or with the terminal to
    /// themselves ([`TaskDisplay`]).
    fn display(&self) -> TaskDisplay;
    /// The console preset it declares, per audience, and whether it is
    /// pinned (the `console_template_preset=` kwarg, `pinned(...)` for a pin).
    fn console_template_preset(&self) -> &DeclaredPreset;
    /// Whether it is one of the CLI's internal tasks, as registered
    /// (`TaskMap::insert_internal`): run by the CLI itself, never by name.
    fn internal(&self) -> bool {
        false
    }
    fn group(&self) -> &Vec<String>;
    /// The task kind — the command being run (e.g. `build`, `test`, `lint`),
    /// derived from the snake_case export variable (or the `kind=` kwarg).
    fn kind(&self) -> String;
    /// Absolute path to the .axl file the task was defined in.
    fn path(&self) -> &PathBuf;
    /// How the task was registered into `ctx.tasks`, and by which file
    /// ([`Registration`]); `None` for one never registered.
    fn registration(&self) -> Option<Registration> {
        None
    }
    /// `Arguments` value carrying config.axl overrides for this task.
    /// Live tasks return their mutable store directly; frozen tasks return
    /// the frozen variant lifted to the live heap via `to_value()`.
    fn overrides(&self) -> Value<'v>;
    /// Implementation function lifted to the live heap via `to_value()`.
    fn implementation(&self) -> Value<'v>;

    /// Returns only the CLI-exposed args (non-Custom entries), as (name, &Arg) pairs.
    fn cli_args(&self) -> Vec<(&str, &Arg)> {
        self.args()
            .iter()
            .filter(|(_, v)| v.is_cli_exposed())
            .map(|(k, v)| (k.as_str(), v))
            .collect()
    }

    /// Returns the args only config.axl can set (`args.custom` and
    /// `config_only = True`): the complement of [`Self::cli_args`].
    fn config_args(&self) -> Vec<(&str, &Arg)> {
        self.args()
            .iter()
            .filter(|(_, v)| !v.is_cli_exposed())
            .map(|(k, v)| (k.as_str(), v))
            .collect()
    }
}

/// Cast helper: borrow anything carrying a task as `&dyn TaskLike<'v>`.
///
/// Implemented for `Task` / `FrozenTask` (trivial upcast) and for `Value<'v>`
/// (downcasts to whichever variant the value holds). Lets callers iterate
/// `TaskMap` entries without caring whether they are live or frozen. The
/// `Value<'v>` impl panics on type mismatch — use `try_as_task` when the
/// value's type is not statically guaranteed.
pub trait AsTaskLike<'v> {
    fn as_task(&self) -> &dyn TaskLike<'v>;
}

impl<'v> AsTaskLike<'v> for Task<'v> {
    fn as_task(&self) -> &dyn TaskLike<'v> {
        self
    }
}

impl<'v> AsTaskLike<'v> for FrozenTask {
    fn as_task(&self) -> &dyn TaskLike<'v> {
        self
    }
}

impl<'v> AsTaskLike<'v> for Value<'v> {
    fn as_task(&self) -> &dyn TaskLike<'v> {
        try_as_task(*self).unwrap_or_else(|| {
            panic!("expected a task value, got '{}'", self.get_type());
        })
    }
}

/// Non-panicking variant of `AsTaskLike::as_task`. Returns `None` when the
/// value is neither a `Task` nor a `FrozenTask`.
pub fn try_as_task<'v>(value: Value<'v>) -> Option<&'v dyn TaskLike<'v>> {
    if let Some(t) = value.downcast_ref::<Task<'v>>() {
        return Some(t);
    }
    if let Some(t) = value.downcast_ref::<FrozenTask>() {
        return Some(t);
    }
    None
}

/// How a task came into `ctx.tasks`, and the file that put it there,
/// which is not the file that defines it when that file exports, or a
/// config adds, a task loaded from elsewhere, or when the workspace's own
/// `MODULE.aspect` names it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Registration {
    /// Exported by a discovered `.aspect/*.axl` script, or by a file a
    /// dependency's or the built-in module's `use_task` names; the path is
    /// that file.
    Exported(PathBuf),
    /// Named by a `use_task` in the workspace's own `MODULE.aspect`; the
    /// path is that file.
    Used(PathBuf),
    /// Added by `ctx.tasks.add(...)` while a config ran, whichever file it
    /// loaded made the call; the path is that config.
    Added(PathBuf),
}

impl Registration {
    /// The file that registered the task.
    pub fn path(&self) -> &PathBuf {
        match self {
            Registration::Exported(path) | Registration::Used(path) | Registration::Added(path) => {
                path
            }
        }
    }
}

#[derive(Debug, Clone, ProvidesStaticType, Display, Trace, NoSerialize, Allocative)]
#[display("<Task>")]
pub struct Task<'v> {
    r#impl: values::Value<'v>,
    #[allocative(skip)]
    pub(super) args: SmallMap<String, Arg>,
    pub(super) summary: String,
    pub(super) description: String,
    pub(super) category: String,
    pub(super) friendly_kind: RefCell<String>,
    pub(super) show_task_options: bool,
    pub(super) keep_history: bool,
    #[trace(static)]
    pub(super) display: TaskDisplay,
    #[trace(static)]
    pub(super) console_template_preset: DeclaredPreset,
    pub(super) group: Vec<String>,
    pub(super) kind: RefCell<String>,
    pub(super) path: PathBuf,
    /// Mutable override store for `ctx.tasks["k"].args.foo = ...`.
    /// Always points to an `Arguments` value on the same heap.
    pub(super) overrides: Value<'v>,
    /// Registered as one of the CLI's internal tasks ([`TaskLike::internal`]).
    #[allocative(skip)]
    pub(super) internal: std::cell::Cell<bool>,
    /// How it was registered ([`TaskLike::registration`]).
    #[allocative(skip)]
    #[trace(static)]
    pub(super) registration: RefCell<Option<Registration>>,
}

impl<'v> Task<'v> {
    /// Mark it one of the CLI's internal tasks ([`TaskLike::internal`]).
    pub fn mark_internal(&self) {
        self.internal.set(true);
    }
    /// Record how it was registered ([`TaskLike::registration`]).
    pub fn set_registration(&self, registration: Registration) {
        *self.registration.borrow_mut() = Some(registration);
    }
    pub fn implementation(&self) -> values::Value<'v> {
        self.r#impl
    }
    pub fn args(&self) -> &SmallMap<String, Arg> {
        &self.args
    }
    pub fn summary(&self) -> &String {
        &self.summary
    }
    pub fn description(&self) -> &String {
        &self.description
    }
    pub fn friendly_kind(&self) -> String {
        self.friendly_kind.borrow().clone()
    }
    pub fn group(&self) -> &Vec<String> {
        &self.group
    }
    pub fn kind(&self) -> String {
        self.kind.borrow().clone()
    }
    pub fn path(&self) -> &PathBuf {
        &self.path
    }
    /// `Arguments` value carrying config.axl overrides for this task.
    pub fn overrides(&self) -> Value<'v> {
        self.overrides
    }

    /// Allocate a live `Task` on `heap` from a `FrozenTask` reference.
    ///
    /// Used by `MultiPhaseEval` to lift a task out of its per-file frozen
    /// module and onto the shared heap, where config.axl can mutate its
    /// args via `ctx.tasks["k"].args.foo = ...`. A fresh empty `Arguments`
    /// override store is allocated.
    pub fn from_frozen(frozen_value: FrozenValue, heap: Heap<'v>) -> Self {
        let frozen = frozen_value
            .downcast_ref::<FrozenTask>()
            .expect("from_frozen called with non-FrozenTask value");
        let overrides = heap.alloc(Arguments::with_schema(&frozen.args));
        Task {
            r#impl: frozen.r#impl.to_value(),
            args: frozen.args.clone(),
            summary: frozen.summary.clone(),
            description: frozen.description.clone(),
            category: frozen.category.clone(),
            friendly_kind: RefCell::new(frozen.friendly_kind.clone()),
            show_task_options: frozen.show_task_options,
            keep_history: frozen.keep_history,
            display: frozen.display,
            console_template_preset: frozen.console_template_preset.clone(),
            group: frozen.group.clone(),
            kind: RefCell::new(frozen.kind.clone()),
            path: frozen.path.clone(),
            overrides,
            internal: std::cell::Cell::new(false),
            registration: RefCell::new(None),
        }
    }
}

impl<'v> TaskLike<'v> for Task<'v> {
    fn internal(&self) -> bool {
        self.internal.get()
    }
    fn registration(&self) -> Option<Registration> {
        self.registration.borrow().clone()
    }
    fn args(&self) -> &SmallMap<String, Arg> {
        &self.args
    }
    fn summary(&self) -> &String {
        &self.summary
    }
    fn description(&self) -> &String {
        &self.description
    }
    fn category(&self) -> &String {
        &self.category
    }
    fn friendly_kind(&self) -> String {
        self.friendly_kind.borrow().clone()
    }
    fn show_task_options(&self) -> bool {
        self.show_task_options
    }
    fn keep_history(&self) -> bool {
        self.keep_history
    }
    fn display(&self) -> TaskDisplay {
        self.display
    }
    fn console_template_preset(&self) -> &DeclaredPreset {
        &self.console_template_preset
    }
    fn group(&self) -> &Vec<String> {
        &self.group
    }
    fn kind(&self) -> String {
        self.kind.borrow().clone()
    }
    fn path(&self) -> &PathBuf {
        &self.path
    }
    fn implementation(&self) -> Value<'v> {
        self.r#impl
    }
    fn overrides(&self) -> Value<'v> {
        self.overrides
    }
}

#[starlark_value(type = "Task")]
impl<'v> StarlarkValue<'v> for Task<'v> {
    fn export_as(
        &self,
        variable_name: &str,
        _eval: &mut starlark::eval::Evaluator<'v, '_, '_>,
    ) -> starlark::Result<()> {
        // Snake_case Starlark variables are normalized to kebab-case command names.
        // Tasks are addressed by `ctx.tasks["group/name"]`, mirroring how Bazel
        // identifies build targets — string-keyed by their canonical CLI path.
        let kebab = to_command_name(variable_name);
        validate_command_name(&kebab, "task")
            .map_err(|e| starlark::Error::new_other(anyhow::anyhow!(e)))?;
        let mut kind = self.kind.borrow_mut();
        if kind.is_empty() {
            *kind = kebab;
        }
        let mut friendly_kind = self.friendly_kind.borrow_mut();
        if friendly_kind.is_empty() {
            *friendly_kind = to_display_name(&kind);
        }
        Ok(())
    }

    fn get_attr(&self, attribute: &str, _heap: Heap<'v>) -> Option<Value<'v>> {
        match attribute {
            "args" => Some(self.overrides),
            _ => None,
        }
    }

    fn has_attr(&self, attribute: &str, _heap: Heap<'v>) -> bool {
        attribute == "args"
    }

    fn dir_attr(&self) -> Vec<String> {
        vec!["args".to_owned()]
    }

    fn get_methods() -> Option<&'static Methods> {
        static RES: MethodsStatic = MethodsStatic::new("task_methods", task_methods);
        Some(RES.methods())
    }
}

impl<'v> values::AllocValue<'v> for Task<'v> {
    fn alloc_value(self, heap: values::Heap<'v>) -> Value<'v> {
        heap.alloc_complex(self)
    }
}

impl<'v> values::Freeze for Task<'v> {
    type Frozen = FrozenTask;
    fn freeze(self, freezer: &values::Freezer) -> values::FreezeResult<Self::Frozen> {
        let frozen_impl = self.r#impl.freeze(freezer)?;
        Ok(FrozenTask {
            args: self.args,
            r#impl: frozen_impl,
            summary: self.summary,
            description: self.description,
            category: self.category,
            friendly_kind: self.friendly_kind.into_inner(),
            show_task_options: self.show_task_options,
            keep_history: self.keep_history,
            display: self.display,
            console_template_preset: self.console_template_preset,
            group: self.group,
            kind: self.kind.into_inner(),
            path: self.path,
            overrides: self.overrides.freeze(freezer)?,
        })
    }
}

#[derive(Debug, Display, Clone, ProvidesStaticType, Trace, NoSerialize, Allocative)]
#[display("<Task>")]
pub struct FrozenTask {
    pub(super) r#impl: values::FrozenValue,
    #[allocative(skip)]
    pub(super) args: SmallMap<String, Arg>,
    pub(super) summary: String,
    pub(super) description: String,
    pub(super) category: String,
    pub(super) friendly_kind: String,
    pub(super) show_task_options: bool,
    pub(super) keep_history: bool,
    #[trace(static)]
    pub(super) display: TaskDisplay,
    #[trace(static)]
    pub(super) console_template_preset: DeclaredPreset,
    pub(super) group: Vec<String>,
    pub(super) kind: String,
    pub(super) path: PathBuf,
    pub(super) overrides: values::FrozenValue,
}

starlark_simple_value!(FrozenTask);

#[starlark_value(type = "Task")]
impl<'v> StarlarkValue<'v> for FrozenTask {
    type Canonical = Task<'v>;

    fn get_methods() -> Option<&'static Methods> {
        static RES: MethodsStatic = MethodsStatic::new("task_methods", task_methods);
        Some(RES.methods())
    }
}

impl FrozenTask {
    pub fn implementation(&self) -> values::FrozenValue {
        self.r#impl
    }
    pub fn args(&self) -> &SmallMap<String, Arg> {
        &self.args
    }
    pub fn path(&self) -> &PathBuf {
        &self.path
    }
    pub fn overrides(&self) -> values::FrozenValue {
        self.overrides
    }
}

impl<'v> TaskLike<'v> for FrozenTask {
    fn args(&self) -> &SmallMap<String, Arg> {
        &self.args
    }
    fn summary(&self) -> &String {
        &self.summary
    }
    fn description(&self) -> &String {
        &self.description
    }
    fn category(&self) -> &String {
        &self.category
    }
    fn friendly_kind(&self) -> String {
        self.friendly_kind.clone()
    }
    fn show_task_options(&self) -> bool {
        self.show_task_options
    }
    fn keep_history(&self) -> bool {
        self.keep_history
    }
    fn display(&self) -> TaskDisplay {
        self.display
    }
    fn console_template_preset(&self) -> &DeclaredPreset {
        &self.console_template_preset
    }
    fn group(&self) -> &Vec<String> {
        &self.group
    }
    fn kind(&self) -> String {
        self.kind.clone()
    }
    fn path(&self) -> &PathBuf {
        &self.path
    }
    fn implementation(&self) -> Value<'v> {
        self.r#impl.to_value()
    }
    fn overrides(&self) -> Value<'v> {
        self.overrides.to_value()
    }
}

struct TaskImpl;

impl StarlarkCallableParamSpec for TaskImpl {
    fn params() -> ParamSpec {
        ParamSpec::new_parts(
            [(ParamIsRequired::Yes, TaskContext::get_type_starlark_repr())],
            [],
            None,
            [],
            None,
        )
        .unwrap()
    }
}

/// Validate `kind`/`group`, normalize `category` and resolve `friendly_kind`
/// per the rules shared by `task()` and `task.alias(...)`. Returns the
/// `friendly_kind` and the category.
///
/// - `group` length is capped at `MAX_TASK_GROUPS`.
/// - `category` follows [`category::normalize`].
/// - `kind`, when non-empty, must match `[a-z][a-z0-9-]*`. An empty `kind`
///   defers naming to `export_as` (which fills from the variable name).
/// - Each `group` element must match the same pattern as `kind`.
/// - The returned `friendly_kind` is `friendly_kind` verbatim if non-empty,
///   then a Title-Case derivation of `kind` if `kind` is non-empty, else
///   empty (deferred until `export_as` populates `kind`).
///
/// `context` is the user-facing identifier used in error messages — typically
/// `"task"` or `"task.alias"`.
fn resolve_task_metadata(
    context: &str,
    kind: &str,
    group: &[String],
    category: &str,
    friendly_kind: String,
) -> anyhow::Result<(String, String)> {
    let category = category::normalize(category, context).map_err(|e| anyhow::anyhow!(e))?;
    if group.len() > MAX_TASK_GROUPS {
        return Err(anyhow::anyhow!(
            "{} cannot have more than {} group levels",
            context,
            MAX_TASK_GROUPS,
        ));
    }
    if !kind.is_empty() {
        validate_command_name(kind, context).map_err(|e| anyhow::anyhow!(e))?;
    }
    for g in group {
        validate_command_name(g, "group").map_err(|e| anyhow::anyhow!(e))?;
    }
    let friendly_kind = if !friendly_kind.is_empty() {
        friendly_kind
    } else if !kind.is_empty() {
        to_display_name(kind)
    } else {
        String::new()
    };
    Ok((friendly_kind, category))
}

/// What `pinned(preset)` returns: a [`DeclaredPreset`] that is pinned, for
/// `task(console_template_preset = pinned(...))`, shown as the call that made it
/// (`pinned("bare")`).
#[derive(Debug, Clone, ProvidesStaticType, NoSerialize, Allocative, Display)]
#[display("pinned({repr})")]
pub struct PinnedPreset {
    preset: DeclaredPreset,
    /// `repr` of the argument `pinned` was called with.
    repr: String,
}

starlark_simple_value!(PinnedPreset);

#[starlark_value(type = "PinnedPreset")]
impl<'v> StarlarkValue<'v> for PinnedPreset {}

/// The [`DeclaredPreset`] `task(console_template_preset = ...)` declares: a preset
/// name for both audiences, a dict naming one per audience (`human`,
/// `agent`), each a built-in preset, or `pinned(...)` of either. Fails on
/// another shape and on an unknown audience or preset, naming the near miss.
fn task_preset(value: Option<Value<'_>>) -> anyhow::Result<DeclaredPreset> {
    match value {
        None => Ok(DeclaredPreset::default()),
        Some(v) if v.is_none() => Ok(DeclaredPreset::default()),
        Some(v) => match v.downcast_ref::<PinnedPreset>() {
            Some(pinned) => Ok(pinned.preset.clone()),
            None => preset_names(
                v,
                "task console_template_preset",
                "must be a preset name, a dict of audience to preset name or pinned(...) of either",
            ),
        },
    }
}

/// The presets `value`, a preset name or a dict of audience to preset name,
/// declares, as [`task_preset`] and `pinned` read them; an error starts with
/// `what`, where it was given (`task console_template_preset`, `pinned()`), and one
/// for another shape states its `requirement` (`must be ...`, `takes ...`).
fn preset_names(value: Value<'_>, what: &str, requirement: &str) -> anyhow::Result<DeclaredPreset> {
    let mut preset = DeclaredPreset::default();
    if let Some(name) = value.unpack_str() {
        check_preset_name(name, what).map_err(|e| anyhow::anyhow!(e))?;
        preset.human = Some(name.to_owned());
        preset.agent = Some(name.to_owned());
        return Ok(preset);
    }
    let Some(dict) = starlark::values::dict::DictRef::from_value(value) else {
        anyhow::bail!("{what} {requirement}, got {}", value.get_type());
    };
    for (audience, name) in dict.iter() {
        let audience = audience.unpack_str().ok_or_else(|| {
            anyhow::anyhow!(
                "{what}: an audience must be a string, got {}",
                audience.get_type()
            )
        })?;
        let name = name.unpack_str().ok_or_else(|| {
            anyhow::anyhow!(
                "{what}[{audience:?}] must be a preset name, got {}",
                name.get_type()
            )
        })?;
        let slot = match audience {
            "human" => &mut preset.human,
            "agent" => &mut preset.agent,
            _ => anyhow::bail!(
                "{what}: {audience:?} is not an audience{}",
                crate::suggest::did_you_mean_then(
                    audience,
                    AUDIENCES,
                    "; ",
                    &format!("expected {}", AUDIENCES.join(" or ")),
                )
            ),
        };
        check_preset_name(name, &format!("{what}[{audience:?}]"))
            .map_err(|e| anyhow::anyhow!(e))?;
        *slot = Some(name.to_owned());
    }
    Ok(preset)
}

/// Build a fresh `Task<'v>` that aliases `base`. The alias shares the base's
/// `implementation` callable and its `show_task_options`, `keep_history`,
/// `display` and console preset settings (all properties of the shared
/// implementation), and its
/// `category` unless `category` is given (`Some("")` makes it
/// uncategorised). It inherits nothing else: `kind`, `group`, `summary`,
/// `description` and `friendly_kind` come from the alias's own kwargs. An
/// empty `kind` defers naming to `export_as`.
///
/// `defaults` may overlay new defaults onto any arg present on `base`; see
/// `Arg::with_default` for the per-variant validation rules.
fn build_alias<'v>(
    base: &dyn TaskLike<'v>,
    defaults: UnpackDictEntries<String, Value<'v>>,
    summary: String,
    description: String,
    category: Option<String>,
    friendly_kind: String,
    group: Vec<String>,
    kind: String,
    eval: &mut starlark::eval::Evaluator<'v, '_, '_>,
) -> anyhow::Result<Task<'v>> {
    let category = category.unwrap_or_else(|| base.category().clone());
    let (friendly_kind, category) =
        resolve_task_metadata("task.alias", &kind, &group, &category, friendly_kind)?;

    let mut overlaid = base.args().clone();
    for (k, v) in defaults.entries {
        let Some(existing) = overlaid.get(&k) else {
            return Err(anyhow::anyhow!(
                "task.alias defaults[{:?}]: no such arg on aliased task `{}`{}",
                k,
                base.kind(),
                crate::suggest::did_you_mean(&k, overlaid.keys().map(String::as_str)),
            ));
        };
        let next = existing.with_default(&k, v)?;
        overlaid.insert(k, next);
    }

    // `(alias of `<base>`)` is appended to `description` so it shows up in
    // `<task> --help`. The compact `aspect --help` task list still reads from
    // `summary` and stays uncluttered. When the user supplied a `summary` but
    // no `description`, seed the description from the summary so the user's
    // text isn't displaced by the hint in the per-task help view.
    let alias_hint = format!("(alias of `{}`)", base.kind());
    let description = match (description.is_empty(), summary.is_empty()) {
        (true, true) => alias_hint,
        (true, false) => format!("{}\n\n{}", summary, alias_hint),
        (false, _) => format!("{}\n\n{}", description, alias_hint),
    };

    let overrides = eval.heap().alloc(Arguments::with_schema(&overlaid));
    Ok(Task {
        args: overlaid,
        r#impl: base.implementation(),
        summary,
        description,
        category,
        friendly_kind: RefCell::new(friendly_kind),
        show_task_options: base.show_task_options(),
        keep_history: base.keep_history(),
        display: base.display(),
        console_template_preset: base.console_template_preset().clone(),
        group,
        kind: RefCell::new(kind),
        path: Env::current_script_path(eval)?,
        overrides,
        internal: std::cell::Cell::new(false),
        registration: RefCell::new(None),
    })
}

#[starlark_module]
fn task_methods(builder: &mut MethodsBuilder) {
    /// Define an alias of this task with overridden arg defaults.
    ///
    /// The alias is a new top-level CLI command that shares this task's
    /// `implementation` and `show_task_options`, but exposes
    /// overridden defaults for one or more of its args. The base task is
    /// undisturbed — both commands coexist, and a CLI flag still wins over the
    /// alias's default (so `aspect buildifier --formatter-target=X` overrides
    /// the alias default). It is listed in the base task's `category` unless
    /// it gives its own (`category = ""` for none).
    ///
    /// ## Naming
    ///
    /// Assign the result to a **snake_case** variable; the task kind (CLI
    /// command name) is derived from the variable. The base task's kind is
    /// never inherited. Use `kind = "explicit-kind"` to override.
    ///
    /// ## Constraints
    ///
    /// - `defaults` keys must already exist on the base task.
    /// - The value type must match the base arg's variant (`args.string` →
    ///   `str`, `args.int` → `int`, `args.string_list` → `list[str]`, etc.).
    ///   `args.string(values = [...])` re-checks membership on the new default.
    /// - `args.trailing_var_args` carries no default in the schema and cannot
    ///   be overridden via `defaults`.
    /// - Aliases cannot add args beyond the base. Use `task()` if you need to.
    ///
    /// ## Example
    ///
    /// ```starlark
    /// load("@aspect//format.axl", "format")
    ///
    /// buildifier = format.alias(
    ///     defaults = {
    ///         "formatter_target": "@buildifier_prebuilt//buildifier",
    ///     },
    ///     summary = "Format Starlark files with buildifier.",
    /// )
    ///
    /// def config(ctx: ConfigContext):
    ///     ctx.tasks.add(buildifier)
    /// ```
    fn alias<'v>(
        this: Value<'v>,
        #[starlark(require = named, default = UnpackDictEntries::default())]
        defaults: UnpackDictEntries<String, Value<'v>>,
        #[starlark(require = named, default = String::new())] summary: String,
        #[starlark(require = named, default = String::new())] description: String,
        #[starlark(require = named)] category: Option<String>,
        #[starlark(require = named, default = String::new())] friendly_kind: String,
        #[starlark(require = named, default = UnpackList::default())] group: UnpackList<String>,
        #[starlark(require = named, default = String::new())] kind: String,
        eval: &mut starlark::eval::Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<Task<'v>> {
        let base = try_as_task(this).ok_or_else(|| {
            anyhow::anyhow!(
                "task.alias: expected a Task value, got '{}'",
                this.get_type(),
            )
        })?;
        build_alias(
            base,
            defaults,
            summary,
            description,
            category,
            friendly_kind,
            group.items,
            kind,
            eval,
        )
    }
}

/// The error for `task(traits = ...)`. The parameter is accepted only to
/// fail with this, rather than Starlark's generic unexpected-parameter error.
pub(crate) const TRAITS_REMOVED: &str = "task(traits = ...) was removed: ctx.traits[T] reads any \
     trait type without declaring it. Delete the `traits` argument.";

#[starlark_module]
pub fn register_globals(globals: &mut GlobalsBuilder) {
    /// Pin a task's console preset: `task(console_template_preset = pinned("bare"))`
    /// or `pinned({"human": "answer", "agent": "bare"})`. `preset` takes
    /// what `console_template_preset` takes, a preset name or a dict of audience to
    /// preset name, and a pinned dict names both audiences. A pinned preset
    /// holds against the `Console` feature's `template_preset`, `templates`,
    /// `task_presets`, `task_templates` and `verbose` set in a `config.axl`,
    /// and with the feature disabled; only `--console:template-preset` typed on
    /// the task's own command line changes it. Pin a preset when another
    /// program, not a person, runs the task and copies its stderr into its own
    /// output, as Bazel does for `aspect setup workspace-data`.
    fn pinned<'v>(#[starlark(require = pos)] preset: Value<'v>) -> anyhow::Result<PinnedPreset> {
        if preset.downcast_ref::<PinnedPreset>().is_some() {
            anyhow::bail!("pinned() takes a preset name or a dict, not another pinned(...)");
        }
        let mut declared = preset_names(
            preset,
            "pinned()",
            "takes a preset name or a dict of audience to preset name",
        )?;
        for (audience, name) in AUDIENCES.iter().zip([&declared.human, &declared.agent]) {
            if name.is_none() {
                anyhow::bail!(
                    "pinned({}) leaves out {audience:?}; a pinned preset names both",
                    preset.to_repr()
                );
            }
        }
        declared.pinned = true;
        Ok(PinnedPreset {
            preset: declared,
            repr: preset.to_repr(),
        })
    }

    /// Declares a task — a named CLI command with an implementation function.
    ///
    /// ## Naming
    ///
    /// Assign the result to a **snake_case** variable. The task *kind* (the CLI
    /// command name) is derived automatically by converting `_` to `-`
    /// (`axl_add` → `axl-add`). Use `kind = "explicit-kind"` to override it.
    /// Kinds must match `[a-z][a-z0-9-]*`. (The per-invocation task *name* — the
    /// unique identity of one run — is a separate concept set at runtime via
    /// `--task:name`; see `ctx.task`.)
    ///
    /// ## Args
    ///
    /// Arg keys must be `snake_case` (`[a-z][a-z0-9_]*`). There are two kinds:
    ///
    /// - **CLI args** (`args.string(...)`, `args.int(...)`, etc.) — exposed as `--kebab-flags` on
    ///   the CLI and accessible as `ctx.args.arg_name` in the implementation. Can be overridden
    ///   in `config.axl`; an explicit CLI flag always wins over a config override.
    ///
    /// - **Config-only args** (`args.custom(type, default = …)`) — not shown in help; set by repo
    ///   maintainers in `config.axl` via `ctx.tasks["group/name"].args.arg_name = value`.
    ///
    /// All args are read as `ctx.args.arg_name` in the implementation regardless of kind.
    ///
    /// ## Help text
    ///
    /// - `summary` — one-liner shown in the task list; falls back to `"<name> task defined in <file>"`.
    /// - `description` — extended prose shown in `--help` (replaces summary in that view).
    /// - `category`: the section of `aspect --help` that lists the command. A known id
    ///   (`build`, `code`, `workspace`, `account`, `ci`, `cli`), or a known title or id in
    ///   any case, places it under that section's title in a fixed order; any other string
    ///   becomes a section of its own, titled with that string, after the known ones in
    ///   order ignoring case. One line of at most 40 characters, with no trailing `:` (the
    ///   help adds it); "Other commands" is reserved. Omitted, the command is listed last,
    ///   under "Other commands". A task inside a group is listed under its group, and its
    ///   category is a vote toward the group's; see `task_group`.
    /// - `friendly_kind` — Title Case label for help section headings; auto-derived from the kind.
    /// - `show_task_options` — list the `--task:*` flags (a `Task Options` section) and the
    ///   features footer in `--help`. Set it on tasks that report to CI status surfaces, where
    ///   naming the invocation matters. The flags are accepted either way; default `False`.
    /// - `keep_history`: whether a run keeps an entry in the task history (`aspect
    ///   history`): its record, output and builds' files; default `True`. With `False` the
    ///   run writes nothing there, its builds' logs going to the temp dir. A task that
    ///   only reads the history sets it `False`, as the `aspect history` tasks do.
    /// - `display`: how the TUI (`aspect --tui`, a bare `aspect`) shows the task's runs.
    ///   `"pane"` (the default): in the TUI's pane, a run moving to its run view
    ///   once it starts a Bazel build. `"view"`: in its run view from its start.
    ///   `"terminal"`: the task needs the terminal to itself: it prompts its user, or hands
    ///   the terminal to a program it runs (`aspect run`). Such a task never runs as a
    ///   child of a screen that holds the terminal (the TUI): the TUI gives it the
    ///   terminal instead. Any other value fails at load.
    /// - `console_template_preset`: the `Console` preset the task's runs render with by
    ///   default, one name for everyone (`"answer"`) or a dict per audience (`{"human":
    ///   "answer", "agent": "bare"}`), an audience left out taking its default (`full` for people,
    ///   `agent` for coding agents). A `template_preset` typed on the command line, the
    ///   user's `task_presets` entry for the task and a `template_preset` set in a
    ///   `config.axl` beat it, and the `templates` arg does not apply over it. `"answer"`
    ///   suits a small task whose output is its answer (`aspect auth status`): its own lines
    ///   alone when it passes, its verdict when it does not. An unknown name fails at load,
    ///   naming the near miss. `pinned(...)` of either form pins it: only a
    ///   `template_preset` typed on the task's own command line changes it; the `Console`
    ///   feature's `template_preset`, `templates`, `task_presets`, `task_templates` and
    ///   `verbose` set in a `config.axl` do not apply, its warnings about a config's
    ///   near-miss task key are not printed, and it holds with the feature disabled (a
    ///   typed `--console:verbose` and `ASPECT_VERBOSE` still set the level). A pinned dict
    ///   names both audiences. Pin a preset when another program, not a person, runs the
    ///   task and copies its stderr into its own output, as Bazel does for `aspect setup
    ///   workspace-data` (`console_template_preset = pinned("bare")`).
    ///
    /// ## Traits
    ///
    /// Tasks do not declare traits: `ctx.traits[T]` works for any trait type
    /// and reads the run's one instance, the one configs write and features
    /// register hooks on. Passing `traits` fails with a message saying to
    /// delete it.
    ///
    /// ## Aliases
    ///
    /// Call `<task>.alias(defaults = {...})` to declare a new top-level command
    /// that shares this task's implementation but exposes overridden defaults
    /// for one or more args. See the `task.alias` docstring for details.
    ///
    /// ## Example
    ///
    /// ```starlark
    /// def _impl(ctx: TaskContext) -> int:
    ///     ctx.std.io.stdout.write("Hello, " + ctx.args.recipient + "\n")
    ///     return 0
    ///
    /// greet = task(
    ///     group = ["utils"],
    ///     summary = "Say hello",
    ///     category = "Utilities",
    ///     implementation = _impl,
    ///     args = {
    ///         "recipient": args.string(default = "world", description = "Who to greet"),
    ///         "greeting":  args.custom(str, default = "Hello", description = "Greeting word (config.axl only)"),
    ///     },
    /// )
    /// ```
    fn task<'v>(
        #[starlark(require = named)] implementation: values::typing::StarlarkCallable<
            'v,
            TaskImpl,
            NoneType,
        >,
        #[starlark(require = named, default = values::dict::UnpackDictEntries::default())]
        args: values::dict::UnpackDictEntries<String, Value<'v>>,
        #[starlark(require = named, default = String::new())] summary: String,
        #[starlark(require = named, default = String::new())] description: String,
        #[starlark(require = named, default = String::new())] category: String,
        #[starlark(require = named, default = String::new())] friendly_kind: String,
        #[starlark(require = named, default = UnpackList::default())] group: UnpackList<String>,
        #[starlark(require = named, default = String::new())] kind: String,
        #[starlark(require = named)] traits: Option<Value<'v>>,
        #[starlark(require = named, default = false)] show_task_options: bool,
        #[starlark(require = named, default = true)] keep_history: bool,
        #[starlark(require = named, default = "pane")] display: &str,
        #[starlark(require = named)] console_template_preset: Option<Value<'v>>,
        eval: &mut starlark::eval::Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<Task<'v>> {
        let (friendly_kind, category) =
            resolve_task_metadata("task", &kind, &group.items, &category, friendly_kind)?;
        let display = TaskDisplay::parse(display)?;
        let console_template_preset = task_preset(console_template_preset)?;

        // Parse and validate args.
        let mut args_ = SmallMap::new();
        for (arg_name, value) in args.entries {
            validate_arg_name(&arg_name).map_err(|e| anyhow::anyhow!("task {}", e))?;
            let cli_arg = value.downcast_ref::<Arg>().ok_or_else(|| {
                anyhow::anyhow!(
                    "task arg {:?}: expected args.string/boolean/int/uint/... or args.custom(...), got '{}'",
                    arg_name,
                    value.get_type()
                )
            })?.clone();
            if let Some(lo) = cli_arg.long_override()
                && lo.contains(':')
            {
                return Err(anyhow::anyhow!(
                    "task arg {:?}: `long` override may not contain ':'; \
                     namespaced overrides (e.g. \"feature:flag\") are only valid for feature args",
                    arg_name,
                ));
            }
            if cli_arg.cli_long(&arg_name).as_deref() == Some(TUI_LONG) {
                return Err(anyhow::anyhow!(
                    "task arg {:?}: `--{TUI_LONG}` is the CLI's own flag, taken off \
                     the command line before any task sees it; name the arg otherwise \
                     or give it another `long`",
                    arg_name,
                ));
            }
            if let Some(position) = cli_arg.passthrough_position()
                && let Some((existing, _)) = args_
                    .iter()
                    .find(|(_, a): &(&String, &Arg)| a.passthrough_position() == Some(position))
            {
                return Err(anyhow::anyhow!(
                    "task arg {:?}: a passthrough arg at position {:?} is already declared as \
                     {:?}; there is no way to decide which one an unrecognized flag belongs to",
                    arg_name,
                    position.as_str(),
                    existing,
                ));
            }
            args_.insert(arg_name, cli_arg);
        }

        if traits.is_some() {
            return Err(anyhow::anyhow!("{}", TRAITS_REMOVED));
        }

        let overrides = eval.heap().alloc(Arguments::with_schema(&args_));
        Ok(Task {
            args: args_,
            r#impl: implementation.0,
            summary,
            description,
            category,
            friendly_kind: RefCell::new(friendly_kind),
            show_task_options,
            keep_history,
            display,
            console_template_preset,
            group: group.items,
            kind: RefCell::new(kind),
            path: Env::current_script_path(eval)?,
            overrides,
            internal: std::cell::Cell::new(false),
            registration: RefCell::new(None),
        })
    }
}

#[cfg(test)]
mod tests {
    //! Tests for `task.alias(...)` and the shared `resolve_task_metadata`
    //! helper. Behavior pinned here: the alias's impl runs (inheritance),
    //! arg-default overlays succeed across all variants, schema constraints
    //! on the base survive the overlay, and validation errors surface
    //! useful messages.

    /// Boilerplate every alias test reuses: a no-op `_impl` plus a `base`
    /// task that the test extends or aliases.
    const BASE_PRELUDE: &str = r#"
def _impl(ctx):
    return 0
"#;

    fn eval_snippet(extra: &str) -> crate::test::EvalBuilder {
        crate::test::eval(&format!("{BASE_PRELUDE}{extra}"))
    }

    fn assert_eval_err_contains(extra: &str, needle: &str) {
        let err = eval_snippet(extra).check().expect_err("expected error");
        let msg = err.to_string();
        assert!(msg.contains(needle), "expected {needle:?} in {msg:?}");
    }

    #[test]
    fn alias_inherits_implementation() {
        let exit = eval_snippet(
            r#"
base = task(implementation = _impl)
aliased = base.alias()
"#,
        )
        .run_task(1)
        .expect("run_task");
        assert_eq!(exit, Some(0));
    }

    #[test]
    fn show_task_options_defaults_off_and_is_inherited_by_aliases() {
        let shown = |symbol: &str| {
            eval_snippet(
                r#"
plain = task(implementation = _impl)
reporting = task(implementation = _impl, show_task_options = True)
plain_alias = plain.alias()
reporting_alias = reporting.alias()
"#,
            )
            .with_value(symbol, |v| {
                super::try_as_task(v).expect("a task").show_task_options()
            })
        };
        assert!(!shown("plain"));
        assert!(shown("reporting"));
        assert!(!shown("plain_alias"));
        assert!(shown("reporting_alias"));
    }

    #[test]
    fn category_is_normalized_and_inherited_by_aliases() {
        let category = |symbol: &str| {
            eval_snippet(
                r#"
plain = task(implementation = _impl)
built = task(implementation = _impl, category = "build")
custom = task(implementation = _impl, category = "Release")
built_alias = built.alias()
moved_alias = built.alias(category = "code")
cleared_alias = built.alias(category = "")
titled = task(implementation = _impl, category = "CLI")
"#,
            )
            .with_value(symbol, |v| {
                super::try_as_task(v).expect("a task").category().clone()
            })
        };
        assert_eq!(category("plain"), "");
        assert_eq!(category("built"), "build");
        assert_eq!(category("custom"), "Release");
        assert_eq!(category("built_alias"), "build");
        assert_eq!(category("moved_alias"), "code");
        assert_eq!(category("cleared_alias"), "");
        assert_eq!(category("titled"), "cli");
    }

    #[test]
    fn a_category_ending_in_a_colon_is_rejected() {
        assert_eval_err_contains(
            r#"t = task(implementation = _impl, category = "Release:")"#,
            "cannot end with ':'",
        );
        assert_eval_err_contains(
            r#"t = task(implementation = _impl, category = " Release")"#,
            "leading or trailing whitespace",
        );
    }

    #[test]
    fn keep_history_defaults_on_and_is_inherited_by_aliases() {
        let kept = |symbol: &str| {
            eval_snippet(
                r#"
plain = task(implementation = _impl)
declined = task(implementation = _impl, keep_history = False)
plain_alias = plain.alias()
declined_alias = declined.alias()
"#,
            )
            .with_value(symbol, |v| {
                super::try_as_task(v).expect("a task").keep_history()
            })
        };
        assert!(kept("plain"));
        assert!(!kept("declined"));
        assert!(kept("plain_alias"));
        assert!(!kept("declined_alias"));
    }

    #[test]
    fn display_defaults_to_the_pane_and_is_inherited_by_aliases() {
        let display = |symbol: &str| {
            eval_snippet(
                r#"
plain = task(implementation = _impl)
shown = task(implementation = _impl, display = "view")
prompts = task(implementation = _impl, display = "terminal")
paned = task(implementation = _impl, display = "pane")
plain_alias = plain.alias()
shown_alias = shown.alias()
prompts_alias = prompts.alias()
"#,
            )
            .with_value(symbol, |v| super::try_as_task(v).expect("a task").display())
        };
        use super::TaskDisplay::*;
        for (symbol, want) in [
            ("plain", Pane),
            ("shown", View),
            ("prompts", Terminal),
            ("paned", Pane),
            ("plain_alias", Pane),
            ("shown_alias", View),
            ("prompts_alias", Terminal),
        ] {
            assert_eq!(display(symbol), want, "{symbol}");
        }
    }

    /// `console_template_preset` is one name for both audiences or a dict per
    /// audience; the pin and the preset are inherited by aliases.
    #[test]
    fn console_template_preset_is_per_audience_and_inherited_by_aliases() {
        let preset = |symbol: &str| {
            eval_snippet(
                r#"
plain = task(implementation = _impl)
answer = task(implementation = _impl, console_template_preset = "answer")
split = task(implementation = _impl, console_template_preset = {"human": "answer", "agent": "bare"})
human_only = task(implementation = _impl, console_template_preset = {"human": "compact"})
pinned_one = task(implementation = _impl, console_template_preset = pinned("bare"))
pinned_split = task(implementation = _impl, console_template_preset = pinned({"human": "answer", "agent": "bare"}))
pinned_alias = pinned_one.alias()
split_alias = split.alias()
"#,
            )
            .with_value(symbol, |v| {
                super::try_as_task(v)
                    .expect("a task")
                    .console_template_preset()
                    .clone()
            })
        };
        let p = |human: Option<&str>, agent: Option<&str>, pinned| super::DeclaredPreset {
            human: human.map(str::to_owned),
            agent: agent.map(str::to_owned),
            pinned,
        };
        assert_eq!(preset("plain"), p(None, None, false));
        assert_eq!(preset("answer"), p(Some("answer"), Some("answer"), false));
        assert_eq!(preset("split"), p(Some("answer"), Some("bare"), false));
        assert_eq!(preset("human_only"), p(Some("compact"), None, false));
        assert_eq!(preset("pinned_one"), p(Some("bare"), Some("bare"), true));
        assert_eq!(
            preset("pinned_split"),
            p(Some("answer"), Some("bare"), true)
        );
        assert_eq!(preset("pinned_alias"), preset("pinned_one"));
        assert_eq!(preset("split_alias"), preset("split"));
    }

    /// `pinned(...)` shows as the call that made it, outside `task()` too.
    #[test]
    fn pinned_shows_as_its_call() {
        for (code, want) in [
            (r#"v = pinned("bare")"#, r#"pinned("bare")"#),
            (
                r#"v = pinned({"human": "answer", "agent": "bare"})"#,
                r#"pinned({"human": "answer", "agent": "bare"})"#,
            ),
        ] {
            let shown = crate::test::eval(code).with_value("v", |v| (v.to_repr(), v.to_str()));
            assert_eq!(shown, (want.to_owned(), want.to_owned()), "{code}");
        }
        assert_eval_err_contains(r#"v = pinned("brae")"#, "pinned(): unknown template preset");
    }

    #[test]
    fn a_bad_console_template_preset_fails_at_load() {
        for (declaration, want) in [
            (
                r#"console_template_preset = "anser""#,
                r#"task console_template_preset: unknown template preset "anser"; did you mean "answer"?"#,
            ),
            (
                r#"console_template_preset = {"humans": "answer"}"#,
                r#""humans" is not an audience; did you mean "human"?"#,
            ),
            (
                r#"console_template_preset = {"agent": "brae"}"#,
                r#"task console_template_preset["agent"]: unknown template preset "brae"; did you mean "bare"?"#,
            ),
            (
                "console_template_preset = 3",
                "task console_template_preset must be a preset name, a dict of audience to preset name or pinned(...) of either, got int",
            ),
            (
                "console_template_preset = pinned(3)",
                "pinned() takes a preset name or a dict of audience to preset name, got int",
            ),
            (
                r#"console_template_preset = pinned({"human": "answer"})"#,
                r#"pinned({"human": "answer"}) leaves out "agent"; a pinned preset names both"#,
            ),
            (
                r#"console_template_preset = pinned({"agent": "bare"})"#,
                r#"pinned({"agent": "bare"}) leaves out "human""#,
            ),
            (
                r#"console_template_preset = pinned("brae")"#,
                r#"pinned(): unknown template preset "brae"; did you mean "bare"?"#,
            ),
            (
                r#"console_template_preset = pinned({"human": "anser", "agent": "bare"})"#,
                r#"pinned()["human"]: unknown template preset "anser"; did you mean "answer"?"#,
            ),
            (
                r#"console_template_preset = pinned(pinned("bare"))"#,
                "pinned() takes a preset name or a dict, not another pinned(...)",
            ),
            (
                "pin_console_template_preset = True",
                "pin_console_template_preset",
            ),
        ] {
            assert_eval_err_contains(
                &format!("t = task(implementation = _impl, {declaration})"),
                want,
            );
        }
    }

    #[test]
    fn a_display_of_another_value_is_rejected_at_load() {
        assert_eval_err_contains(
            r#"t = task(implementation = _impl, display = "full")"#,
            r#"task display must be "pane", "view" or "terminal", got "full""#,
        );
    }

    #[test]
    fn alias_of_alias_runs() {
        let exit = eval_snippet(
            r#"
base = task(implementation = _impl)
first = base.alias()
second = first.alias()
"#,
        )
        .run_task(2)
        .expect("run_task");
        assert_eq!(exit, Some(0));
    }

    #[test]
    fn alias_unknown_default_key_errors() {
        assert_eval_err_contains(
            r#"
base = task(
    implementation = _impl,
    args = {"mode": args.string(default = "auto")},
)
buildifier = base.alias(defaults = {"nope": "x"})
"#,
            "no such arg",
        );
    }

    #[test]
    fn alias_near_miss_default_key_suggests_the_arg() {
        assert_eval_err_contains(
            r#"
base = task(
    implementation = _impl,
    args = {"mode": args.string(default = "auto")},
)
buildifier = base.alias(defaults = {"mdoe": "x"})
"#,
            r#"no such arg on aliased task `base`; did you mean "mode"?"#,
        );
    }

    #[test]
    fn alias_scalar_defaults_overlaid() {
        eval_snippet(
            r#"
base = task(
    implementation = _impl,
    args = {
        "name":    args.string(default = ""),
        "verbose": args.boolean(default = False),
        "retries": args.int(default = 0),
        "port":    args.uint(default = 0),
    },
)
aliased = base.alias(defaults = {
    "name":    "preset",
    "verbose": True,
    "retries": 3,
    "port":    8080,
})
"#,
        )
        .check()
        .expect("alias with scalar defaults should evaluate");
    }

    #[test]
    fn alias_list_defaults_overlaid() {
        eval_snippet(
            r#"
base = task(
    implementation = _impl,
    args = {
        "tags":     args.string_list(default = []),
        "depths":   args.int_list(default = []),
        "ports":    args.uint_list(default = []),
        "flags":    args.boolean_list(default = []),
        "files":    args.positional(default = []),
    },
)
aliased = base.alias(defaults = {
    "tags":   ["a", "b"],
    "depths": [1, 2, 3],
    "ports":  [80, 443],
    "flags":  [True, False],
    "files":  ["x.txt", "y.txt"],
})
"#,
        )
        .check()
        .expect("alias with list defaults should evaluate");
    }

    #[test]
    fn alias_type_mismatch_errors() {
        assert_eval_err_contains(
            r#"
base = task(
    implementation = _impl,
    args = {"mode": args.string(default = "auto")},
)
buildifier = base.alias(defaults = {"mode": 42})
"#,
            "expected string",
        );
    }

    #[test]
    fn alias_list_element_type_mismatch_errors() {
        assert_eval_err_contains(
            r#"
base = task(
    implementation = _impl,
    args = {"tags": args.string_list(default = [])},
)
buildifier = base.alias(defaults = {"tags": [1, 2, 3]})
"#,
            "expected string_list",
        );
    }

    #[test]
    fn alias_string_values_constraint_enforced() {
        assert_eval_err_contains(
            r#"
base = task(
    implementation = _impl,
    args = {"mode": args.string(default = "auto", values = ["auto", "fail"])},
)
buildifier = base.alias(defaults = {"mode": "nope"})
"#,
            "not one of the allowed values",
        );
    }

    #[test]
    fn alias_trailing_var_args_default_rejected() {
        assert_eval_err_contains(
            r#"
base = task(
    implementation = _impl,
    args = {"tail": args.trailing_var_args()},
)
buildifier = base.alias(defaults = {"tail": []})
"#,
            "trailing_var_args",
        );
    }

    #[test]
    fn alias_passthrough_default_rejected() {
        assert_eval_err_contains(
            r#"
base = task(
    implementation = _impl,
    args = {"rest": args.passthrough(position = "post_command")},
)
buildifier = base.alias(defaults = {"rest": ["--jobs=8"]})
"#,
            "cannot override a passthrough default",
        );
    }

    /// Two buckets at the same position leave no rule for deciding which one an
    /// unrecognized flag belongs to.
    #[test]
    fn duplicate_passthrough_position_rejected() {
        assert_eval_err_contains(
            r#"
t = task(
    implementation = _impl,
    args = {
        "rest": args.passthrough(position = "post_command"),
        "more": args.passthrough(position = "post_command"),
    },
)
"#,
            "is already declared",
        );
    }

    /// Both positions on one task is the shape every Bazel-wrapping task uses.
    #[test]
    fn both_passthrough_positions_allowed() {
        eval_snippet(
            r#"
t = task(
    implementation = _impl,
    args = {
        "startup": args.passthrough(position = "pre_command"),
        "rest": args.passthrough(position = "post_command"),
    },
)
"#,
        )
        .check()
        .expect("both positions accepted");
    }

    /// Every flag-shaped kind takes `config_only`, and none of them accepts it
    /// alongside a knob that names or demands the command-line spelling a
    /// config-only arg does not have.
    #[test]
    fn config_only_rejects_command_line_knobs_on_every_flag_kind() {
        let kinds = [
            ("string", "default = \"x\""),
            ("boolean", "default = True"),
            ("int", "default = 1"),
            ("uint", "default = 1"),
            ("string_list", "default = []"),
            ("boolean_list", "default = []"),
            ("int_list", "default = []"),
            ("uint_list", "default = []"),
        ];
        for (kind, default) in kinds {
            eval_snippet(&format!(
                r#"
t = task(
    implementation = _impl,
    args = {{"vals": args.{kind}({default}, config_only = True)}},
)
"#
            ))
            .check()
            .unwrap_or_else(|e| panic!("args.{kind} should accept config_only: {e}"));

            for conflicting in [r#"long = "vals""#, r#"short = "v""#, "required = True"] {
                assert_eval_err_contains(
                    &format!(
                        r#"
t = task(
    implementation = _impl,
    args = {{"vals": args.{kind}(config_only = True, {conflicting})}},
)
"#
                    ),
                    "`config_only` cannot be combined with",
                );
            }
        }
    }

    /// The argv-shaped kinds have no `config_only`: their content comes from the
    /// command line, so there would be nothing left to set.
    #[test]
    fn config_only_is_absent_from_the_argv_shaped_kinds() {
        for declaration in [
            "args.positional(config_only = True)",
            "args.trailing_var_args(config_only = True)",
            r#"args.passthrough(position = "post_command", config_only = True)"#,
            r#"args.custom(str, default = "x", config_only = True)"#,
        ] {
            assert_eval_err_contains(
                &format!(
                    r#"
t = task(implementation = _impl, args = {{"vals": {declaration}}})
"#
                ),
                "config_only",
            );
        }
    }

    #[test]
    fn passthrough_position_must_be_known() {
        assert_eval_err_contains(
            r#"
t = task(
    implementation = _impl,
    args = {"rest": args.passthrough(position = "anywhere")},
)
"#,
            "`position` must be",
        );
    }

    #[test]
    fn alias_custom_default_type_validated() {
        assert_eval_err_contains(
            r#"
base = task(
    implementation = _impl,
    args = {"opt": args.custom(str, default = "x")},
)
buildifier = base.alias(defaults = {"opt": 42})
"#,
            "does not match arg type",
        );
    }

    #[test]
    fn alias_invalid_kind_rejected() {
        assert_eval_err_contains(
            r#"
base = task(implementation = _impl)
aliased = base.alias(kind = "Bad-Kind")
"#,
            "task.alias",
        );
    }

    #[test]
    fn alias_too_many_group_levels_rejected() {
        assert_eval_err_contains(
            r#"
base = task(implementation = _impl)
aliased = base.alias(group = ["a", "b", "c", "d", "e", "f"])
"#,
            "group levels",
        );
    }

    /// An arg the command line would set as `--tui` fails at load, by
    /// its name or its `long`; one set only from config, or positional,
    /// loads.
    #[test]
    fn a_task_arg_on_the_tui_flag_fails() {
        for args in [
            "{\"tui\": args.boolean()}",
            "{\"tui\": args.string()}",
            "{\"watch\": args.boolean(long = \"tui\")}",
        ] {
            assert_eval_err_contains(
                &format!("base = task(implementation = _impl, args = {args})\n"),
                "`--tui` is the CLI's own flag",
            );
        }
        for args in [
            "{\"tui\": args.boolean(config_only = True)}",
            "{\"tui\": args.positional()}",
            "{\"tui_mode\": args.string()}",
        ] {
            eval_snippet(&format!(
                "base = task(implementation = _impl, args = {args})\n"
            ))
            .check()
            .unwrap_or_else(|e| panic!("{args}: {e}"));
        }
    }

    /// Any `traits` value fails, an empty list included.
    #[test]
    fn task_traits_argument_fails_with_the_removal_message() {
        for traits in ["[MyTrait]", "[]"] {
            assert_eval_err_contains(
                &format!(
                    "MyTrait = trait(x = attr(int, default = 0))\n\
                     base = task(implementation = _impl, traits = {traits})\n"
                ),
                super::TRAITS_REMOVED,
            );
        }
    }
}
