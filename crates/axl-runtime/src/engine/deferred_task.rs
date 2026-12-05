//! A task whose file has not been evaluated yet, standing in for it from the
//! task catalog's record of it.
//!
//! [`TaskDescriptor`] is everything a task shows the CLI: its command path,
//! the help it is listed with and its args. A [`DeferredTask`] carries one,
//! so help, `aspect describe`, parsing and every check made over the whole
//! command surface see the task as if its file had been evaluated. It has no
//! implementation and no config overrides: the
//! [`crate::engine::task_map::TaskMap`] holding it evaluates its file
//! ([`DeferredFileLoader`]) as soon as Starlark code or a dispatch needs the
//! task itself, so no stand-in ever reaches Starlark or runs.
//!
//! What evaluates the files holds the loader, which is confined to one
//! thread, while everything on a Starlark heap must be `Send`. So the map
//! holds a [`DeferredLoaderId`] and the loader is registered with the thread
//! that runs the evaluation ([`DeferredLoaderId::register`]).

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::thread::ThreadId;

use allocative::Allocative;
use derive_more::Display;
use serde::{Deserialize, Serialize};
use starlark::collections::SmallMap;
use starlark::starlark_simple_value;
use starlark::values::starlark_value;
use starlark::values::{Heap, NoSerialize, ProvidesStaticType, StarlarkValue, Value};

use super::arg::Arg;
use super::task::{TaskDisplay, TaskLike};

/// What a task shows the CLI, as [`TaskLike`] reports it, with its path
/// relative to the root of the module that defines it. `A` is how an arg is
/// held: the [`Arg`] itself, or where a stored catalog keeps it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TaskDescriptor<A = Arg> {
    pub kind: String,
    pub group: Vec<String>,
    /// The file the task is defined in, relative to its module's root.
    pub path: PathBuf,
    pub summary: String,
    pub description: String,
    pub category: String,
    pub friendly_kind: String,
    pub show_task_options: bool,
    pub keep_history: bool,
    pub display: TaskDisplay,
    /// In declaration order, which help and parsing follow.
    pub args: Vec<(String, A)>,
}

impl<A> TaskDescriptor<A> {
    /// The same descriptor with each arg held as `f` makes it, or the first
    /// error `f` returns.
    pub fn try_map_args<B, E>(
        self,
        mut f: impl FnMut(A) -> Result<B, E>,
    ) -> Result<TaskDescriptor<B>, E> {
        Ok(TaskDescriptor {
            kind: self.kind,
            group: self.group,
            path: self.path,
            summary: self.summary,
            description: self.description,
            category: self.category,
            friendly_kind: self.friendly_kind,
            show_task_options: self.show_task_options,
            keep_history: self.keep_history,
            display: self.display,
            args: self
                .args
                .into_iter()
                .map(|(name, arg)| Ok((name, f(arg)?)))
                .collect::<Result<_, E>>()?,
        })
    }
}

impl TaskDescriptor {
    /// `task`'s descriptor, or `None` when it cannot be recorded: an internal
    /// task, one defined outside `root`, or one with an arg that holds a
    /// Starlark value (`args.custom`).
    pub fn of(task: &dyn TaskLike<'_>, root: &Path) -> Option<TaskDescriptor> {
        if task.internal()
            || task
                .args()
                .values()
                .any(|a| matches!(a, Arg::Custom { .. }))
        {
            return None;
        }
        Some(TaskDescriptor {
            kind: task.kind(),
            group: task.group().clone(),
            path: task.path().strip_prefix(root).ok()?.to_path_buf(),
            summary: task.summary().clone(),
            description: task.description().clone(),
            category: task.category().clone(),
            friendly_kind: task.friendly_kind(),
            show_task_options: task.show_task_options(),
            keep_history: task.keep_history(),
            display: task.display(),
            args: task
                .args()
                .iter()
                .map(|(name, arg)| (name.clone(), arg.clone()))
                .collect(),
        })
    }
}

/// Evaluates deferred task files on demand, for the
/// [`crate::engine::task_map::TaskMap`] holding their stand-ins.
pub trait DeferredFileLoader {
    /// Evaluate deferred file `file` and return the tasks it defines, live on
    /// `heap`, in the order its stand-ins were inserted.
    fn load<'v>(&self, file: usize, heap: Heap<'v>) -> anyhow::Result<Vec<Value<'v>>>;

    /// The internal error for deferred file `file` defining other tasks
    /// than its stand-ins said, worded for a user.
    fn mismatch(&self, file: usize) -> String;
}

thread_local! {
    static REGISTERED: RefCell<Vec<Rc<dyn DeferredFileLoader>>> = const { RefCell::new(Vec::new()) };
}

/// Names a [`DeferredFileLoader`] registered with one thread.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeferredLoaderId {
    thread: ThreadId,
    index: usize,
}

impl DeferredLoaderId {
    /// Register `loader` with the current thread, for as long as it runs.
    pub fn register(loader: Rc<dyn DeferredFileLoader>) -> DeferredLoaderId {
        REGISTERED.with_borrow_mut(|registered| {
            registered.push(loader);
            DeferredLoaderId {
                thread: std::thread::current().id(),
                index: registered.len() - 1,
            }
        })
    }

    /// The loader it names, or `None` on any thread but the one it was
    /// registered with.
    pub fn loader(self) -> Option<Rc<dyn DeferredFileLoader>> {
        if self.thread != std::thread::current().id() {
            return None;
        }
        REGISTERED.with_borrow(|registered| registered.get(self.index).cloned())
    }
}

/// A stand-in for a task of deferred file [`DeferredTask::file`], built
/// from its [`TaskDescriptor`]. See the module docs.
#[derive(Debug, Display, ProvidesStaticType, NoSerialize, Allocative)]
#[display("<DeferredTask>")]
pub struct DeferredTask {
    /// Which file of the map's [`DeferredFileLoader`] defines it.
    pub(crate) file: usize,
    kind: String,
    group: Vec<String>,
    path: PathBuf,
    summary: String,
    description: String,
    category: String,
    friendly_kind: String,
    show_task_options: bool,
    keep_history: bool,
    #[allocative(skip)]
    display: TaskDisplay,
    #[allocative(skip)]
    args: SmallMap<String, Arg>,
}

impl DeferredTask {
    /// The stand-in for `descriptor`, defined in deferred file `file` of a
    /// module rooted at `root`.
    pub fn new(file: usize, descriptor: TaskDescriptor, root: &Path) -> DeferredTask {
        DeferredTask {
            file,
            kind: descriptor.kind,
            group: descriptor.group,
            path: root.join(&descriptor.path),
            summary: descriptor.summary,
            description: descriptor.description,
            category: descriptor.category,
            friendly_kind: descriptor.friendly_kind,
            show_task_options: descriptor.show_task_options,
            keep_history: descriptor.keep_history,
            display: descriptor.display,
            args: descriptor.args.into_iter().collect(),
        }
    }

    /// Whether it shows the CLI what `task` does: every [`TaskLike`] field
    /// help, `describe` and parsing read, args in order.
    pub fn describes(&self, task: &dyn TaskLike<'_>) -> bool {
        self.kind == task.kind()
            && &self.group == task.group()
            && &self.path == task.path()
            && &self.summary == task.summary()
            && &self.description == task.description()
            && &self.category == task.category()
            && self.friendly_kind == task.friendly_kind()
            && self.show_task_options == task.show_task_options()
            && self.keep_history == task.keep_history()
            && self.display == task.display()
            && !task.internal()
            && self.args.iter().eq(task.args().iter())
    }
}

starlark_simple_value!(DeferredTask);

#[starlark_value(type = "DeferredTask")]
impl<'v> StarlarkValue<'v> for DeferredTask {}

impl<'v> TaskLike<'v> for DeferredTask {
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
    fn group(&self) -> &Vec<String> {
        &self.group
    }
    fn kind(&self) -> String {
        self.kind.clone()
    }
    fn path(&self) -> &PathBuf {
        &self.path
    }
    /// None: no config has set anything on a task whose file it never saw.
    fn overrides(&self) -> Value<'v> {
        Value::new_none()
    }
    /// None: a deferred task is evaluated before it runs.
    fn implementation(&self) -> Value<'v> {
        Value::new_none()
    }
}
