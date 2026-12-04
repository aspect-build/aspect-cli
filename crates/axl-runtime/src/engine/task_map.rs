//! TaskMap — a collection of `Task` values, indexed by canonical `group/name` key.
//!
//! Used as `ctx.tasks` in ConfigContext (mutable) and exposed for iteration.
//! Supports `ctx.tasks["group/name"]` for read access and `ctx.tasks.add(task)`
//! for adding tasks dynamically from `config.axl`. The values themselves carry
//! their own interior mutability for config.axl overrides. A key naming no
//! task fails, naming the task path it is most likely a typo of
//! ([`crate::suggest`]).
//!
//! An internal task ([`TaskMap::insert_internal`]: one of the CLI's own the
//! CLI runs itself, never by its name) is kept apart: nothing `ctx.tasks`
//! hands out or looks up holds it, so it takes no name from a repository.
//!
//! An entry may be a [`DeferredTask`], standing in for a task whose file has
//! not been evaluated ([`TaskMap::defer_to`]). Starlark never sees one:
//! looking a deferred task up evaluates its file first and puts the real
//! tasks in their stand-ins' places, a key no entry has evaluates every
//! deferred file before failing, and iterating the map evaluates every
//! deferred file. A real task that does not match its stand-in is an
//! internal error ([`TaskMap::evaluate_deferred`]).

use std::cell::{Cell, RefCell};
use std::fmt::{self, Display};

use allocative::Allocative;
use anyhow::anyhow;
use starlark::environment::{Methods, MethodsBuilder, MethodsStatic};
use starlark::eval::Evaluator;
use starlark::starlark_module;
use starlark::starlark_simple_value;
use starlark::values::{
    AllocValue, Freeze, FreezeError, Freezer, FrozenValue, Heap, NoSerialize, ProvidesStaticType,
    StarlarkValue, Trace, Tracer, Value, ValueLike, none::NoneType, starlark_value,
};

use super::deferred_task::{DeferredLoaderId, DeferredTask};
use super::task::{FrozenTask, Task, TaskLike};

/// Compute the canonical path key for a task.
///
/// - group=`[]`, name=`"bar"` → `"bar"`
/// - group=`["foo"]`, name=`"bar"` → `"foo/bar"`
/// - group=`["foo","fum"]`, name=`"bar"` → `"foo/fum/bar"`
pub fn task_key(group: &[String], name: &str) -> String {
    if group.is_empty() {
        name.to_owned()
    } else {
        format!("{}/{}", group.join("/"), name)
    }
}

fn task_key_of(value: Value<'_>) -> Option<String> {
    if let Some(t) = value.downcast_ref::<Task>() {
        Some(task_key(t.group(), &t.kind()))
    } else if let Some(t) = value.downcast_ref::<DeferredTask>() {
        Some(task_key(TaskLike::group(t), &TaskLike::kind(t)))
    } else {
        value
            .downcast_ref::<FrozenTask>()
            .map(|t| task_key(&t.group, &t.kind))
    }
}

/// `ctx.tasks[key]`, from `values`, or the error naming `key` and the task
/// path it is most likely a typo of.
fn lookup<'v>(key: &str, values: impl Iterator<Item = Value<'v>>) -> starlark::Result<Value<'v>> {
    let mut keys = Vec::new();
    for v in values {
        let path = task_key_of(v);
        if path.as_deref() == Some(key) {
            return Ok(v);
        }
        keys.extend(path);
    }
    Err(starlark::Error::new_other(anyhow!(
        "no task found at path {key:?}{}",
        crate::suggest::did_you_mean(key, keys.iter().map(String::as_str))
    )))
}

#[derive(ProvidesStaticType, NoSerialize, Allocative)]
pub struct TaskMap<'v> {
    #[allocative(skip)]
    entries: RefCell<Vec<Value<'v>>>,
    /// The internal tasks ([`TaskMap::insert_internal`]), not in `entries`.
    #[allocative(skip)]
    internal: RefCell<Vec<Value<'v>>>,
    /// Evaluates the files of the [`DeferredTask`]s in `entries`.
    #[allocative(skip)]
    deferred_loader: Cell<Option<DeferredLoaderId>>,
}

impl fmt::Debug for TaskMap<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TaskMap")
            .field("entries", &self.entries)
            .field("internal", &self.internal)
            .finish_non_exhaustive()
    }
}

impl<'v> TaskMap<'v> {
    pub fn new() -> Self {
        Self::from_values(Vec::new())
    }

    pub fn from_values(values: Vec<Value<'v>>) -> Self {
        TaskMap {
            entries: RefCell::new(values),
            internal: RefCell::new(Vec::new()),
            deferred_loader: Cell::new(None),
        }
    }

    /// What evaluates the files of the [`DeferredTask`]s inserted from now
    /// on, when they are needed.
    pub fn defer_to(&self, loader: DeferredLoaderId) {
        self.deferred_loader.set(Some(loader));
    }

    /// Whether any entry is still a [`DeferredTask`].
    pub fn has_deferred(&self) -> bool {
        self.entries
            .borrow()
            .iter()
            .any(|v| v.downcast_ref::<DeferredTask>().is_some())
    }

    /// Evaluate deferred file `file` and put each of its tasks in its
    /// stand-in's place, so no entry moves. A no-op once the file has been
    /// evaluated. Tasks that do not match their stand-ins one for one fail
    /// it: the embedded task catalog, which a test checks against every
    /// builtin task file, says otherwise of the tree it was made from.
    pub fn evaluate_deferred(&self, file: usize, heap: Heap<'v>) -> anyhow::Result<()> {
        let at_stand_ins = |entries: &[Value<'v>]| -> Vec<usize> {
            entries
                .iter()
                .enumerate()
                .filter(|(_, v)| {
                    v.downcast_ref::<DeferredTask>()
                        .is_some_and(|d| d.file == file)
                })
                .map(|(i, _)| i)
                .collect()
        };
        if at_stand_ins(&self.entries.borrow()).is_empty() {
            return Ok(());
        }
        let loader = self
            .deferred_loader
            .get()
            .and_then(DeferredLoaderId::loader)
            .ok_or_else(|| anyhow!("a deferred task's file cannot be loaded on this thread"))?;
        let real = loader.load(file, heap)?;
        let mut entries = self.entries.borrow_mut();
        let slots = at_stand_ins(&entries);
        let matched = slots.len() == real.len()
            && slots.iter().zip(&real).all(|(&slot, task)| {
                let stand_in = entries[slot]
                    .downcast_ref::<DeferredTask>()
                    .expect("a slot holds a stand-in");
                task.downcast_ref::<Task>()
                    .is_some_and(|task| stand_in.describes(task))
            });
        if !matched {
            let path = entries[slots[0]]
                .downcast_ref::<DeferredTask>()
                .map(|d| TaskLike::path(d).display().to_string())
                .unwrap_or_default();
            return Err(anyhow!(
                "internal error: {path} defines other tasks than the CLI's task catalog \
                 records; the catalog was not regenerated with the builtin tree \
                 (tools/gen_task_catalog.sh)"
            ));
        }
        for (slot, task) in slots.into_iter().zip(real) {
            entries[slot] = task;
        }
        Ok(())
    }

    /// Evaluate every deferred file ([`Self::evaluate_deferred`]).
    pub fn evaluate_all_deferred(&self, heap: Heap<'v>) -> anyhow::Result<()> {
        loop {
            let next = self
                .entries
                .borrow()
                .iter()
                .find_map(|v| v.downcast_ref::<DeferredTask>().map(|d| d.file));
            match next {
                Some(file) => self.evaluate_deferred(file, heap)?,
                None => return Ok(()),
            }
        }
    }

    /// `ctx.tasks[key]`: the first entry at `key`, its file evaluated first
    /// when it is deferred. A key no entry has evaluates every deferred file
    /// before failing, so the failure is the one a run that deferred nothing
    /// reports.
    fn lookup_key(&self, key: &str, heap: Heap<'v>) -> starlark::Result<Value<'v>> {
        loop {
            let hit = self
                .entries
                .borrow()
                .iter()
                .copied()
                .find(|v| task_key_of(*v).as_deref() == Some(key));
            match hit {
                Some(v) => match v.downcast_ref::<DeferredTask>() {
                    Some(deferred) => self
                        .evaluate_deferred(deferred.file, heap)
                        .map_err(starlark::Error::new_other)?,
                    None => return Ok(v),
                },
                None => break,
            }
        }
        if self.has_deferred() {
            self.evaluate_all_deferred(heap)
                .map_err(starlark::Error::new_other)?;
        }
        lookup(key, self.entries.borrow().iter().copied())
    }

    pub fn insert(&self, task: Value<'v>) {
        self.entries.borrow_mut().push(task);
    }

    /// Insert one of the CLI's own tasks that the CLI runs itself: kept
    /// out of `values` and every lookup, so it shares no name with a
    /// repository's task.
    pub fn insert_internal(&self, task: Value<'v>) {
        self.internal.borrow_mut().push(task);
    }

    /// The entries, [`DeferredTask`] stand-ins included: for Rust, never
    /// for Starlark.
    pub fn values(&self) -> Vec<Value<'v>> {
        self.entries.borrow().clone()
    }

    /// The internal tasks, in the order they were inserted.
    pub fn internal_values(&self) -> Vec<Value<'v>> {
        self.internal.borrow().clone()
    }
}

impl<'v> Display for TaskMap<'v> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "tasks")
    }
}

unsafe impl<'v> Trace<'v> for TaskMap<'v> {
    fn trace(&mut self, tracer: &Tracer<'v>) {
        for v in self.entries.get_mut().iter_mut() {
            v.trace(tracer);
        }
        for v in self.internal.get_mut().iter_mut() {
            v.trace(tracer);
        }
    }
}

impl<'v> AllocValue<'v> for TaskMap<'v> {
    fn alloc_value(self, heap: Heap<'v>) -> Value<'v> {
        heap.alloc_complex(self)
    }
}

impl<'v> Freeze for TaskMap<'v> {
    type Frozen = FrozenTaskMap;

    fn freeze(self, freezer: &Freezer) -> Result<Self::Frozen, FreezeError> {
        let entries = self
            .entries
            .into_inner()
            .into_iter()
            .map(|v| v.freeze(freezer))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(FrozenTaskMap { entries })
    }
}

#[starlark_value(type = "tasks")]
impl<'v> StarlarkValue<'v> for TaskMap<'v> {
    fn iterate_collect(&self, heap: Heap<'v>) -> starlark::Result<Vec<Value<'v>>> {
        self.evaluate_all_deferred(heap)
            .map_err(starlark::Error::new_other)?;
        Ok(self.entries.borrow().clone())
    }

    fn at(&self, index: Value<'v>, heap: Heap<'v>) -> starlark::Result<Value<'v>> {
        let key = index.unpack_str().ok_or_else(|| {
            starlark::Error::new_other(anyhow!(
                "ctx.tasks key must be a string, got {}",
                index.get_type()
            ))
        })?;
        self.lookup_key(key, heap)
    }

    fn get_methods() -> Option<&'static Methods> {
        static RES: MethodsStatic = MethodsStatic::new("task_map_methods", task_map_methods);
        Some(RES.methods())
    }
}

#[starlark_module]
fn task_map_methods(registry: &mut MethodsBuilder) {
    /// Add a task to the task map.
    ///
    /// The task value must be a frozen task (i.e. defined at module level, not inside a
    /// function). After adding, the task is accessible via iteration and by key:
    /// `ctx.tasks["group/name"].args.x = val`.
    fn add<'v>(
        this: Value<'v>,
        #[starlark(require = pos)] task: Value<'v>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<NoneType> {
        // Imported tasks (`load(...)` from another module) come in as `FrozenTask`.
        // Thaw them onto the shared heap so the map only ever holds live `Task` values
        // and config.axl can mutate their args via the override store.
        let task_value: Value<'v> = if task.downcast_ref::<Task>().is_some() {
            task
        } else if task.downcast_ref::<FrozenTask>().is_some() {
            let frozen_value = task
                .unpack_frozen()
                .expect("FrozenTask value is always frozen");
            eval.heap()
                .alloc(Task::from_frozen(frozen_value, eval.heap()))
        } else {
            return Err(anyhow!(
                "ctx.tasks.add: expected a task() value, got '{}'",
                task.get_type()
            ));
        };

        let key = task_key_of(task_value)
            .ok_or_else(|| anyhow!("ctx.tasks.add: task value missing name/group"))?;
        if key.is_empty() {
            return Err(anyhow!("ctx.tasks.add: task must have a non-empty name"));
        }

        let map = this
            .downcast_ref::<TaskMap>()
            .ok_or_else(|| anyhow!("ctx.tasks is not a task map"))?;
        {
            let content = map
                .entries
                .try_borrow()
                .map_err(|_| anyhow!("cannot read ctx.tasks while mutating it"))?;
            if content
                .iter()
                .any(|v| task_key_of(*v).as_deref() == Some(&key))
            {
                return Err(anyhow!("ctx.tasks.add: task {:?} already exists", key));
            }
        }
        map.entries
            .try_borrow_mut()
            .map_err(|_| anyhow!("cannot mutate ctx.tasks while iterating over it"))?
            .push(task_value);
        Ok(NoneType)
    }
}

#[derive(Debug, ProvidesStaticType, NoSerialize, Allocative)]
pub struct FrozenTaskMap {
    #[allocative(skip)]
    entries: Vec<FrozenValue>,
}

impl FrozenTaskMap {
    pub fn values(&self) -> Vec<Value<'_>> {
        self.entries.iter().map(|fv| fv.to_value()).collect()
    }
}

impl Display for FrozenTaskMap {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "tasks")
    }
}

unsafe impl<'v> Trace<'v> for FrozenTaskMap {
    fn trace(&mut self, _tracer: &Tracer<'v>) {}
}

starlark_simple_value!(FrozenTaskMap);

#[starlark_value(type = "tasks")]
impl<'v> StarlarkValue<'v> for FrozenTaskMap {
    type Canonical = TaskMap<'v>;

    fn iterate_collect(&self, _heap: Heap<'v>) -> starlark::Result<Vec<Value<'v>>> {
        Ok(self.entries.iter().map(|fv| fv.to_value()).collect())
    }

    fn at(&self, index: Value<'v>, _heap: Heap<'v>) -> starlark::Result<Value<'v>> {
        let key = index.unpack_str().ok_or_else(|| {
            starlark::Error::new_other(anyhow!(
                "ctx.tasks key must be a string, got {}",
                index.get_type()
            ))
        })?;
        lookup(key, self.entries.iter().map(|fv| fv.to_value()))
    }
}
