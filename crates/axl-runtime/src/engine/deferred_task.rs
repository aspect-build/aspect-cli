//! A task whose file has not been evaluated yet, standing in for it from a
//! cached record of its CLI surface.
//!
//! [`TaskSurface`] is everything a task shows the CLI: its command path, the
//! help it is listed with and its args. A [`DeferredTask`] carries one, so
//! help, `aspect describe`, parsing and every check made over the whole
//! surface see the task exactly as if its file had been evaluated. It has no
//! implementation and no config overrides: the [`crate::engine::task_map::TaskMap`]
//! holding it evaluates its file ([`DeferredTaskFiles`]) as soon as Starlark
//! code or a dispatch needs the task itself, so no deferred task ever reaches
//! Starlark or runs.
//!
//! What evaluates the files holds the loader, which is confined to one
//! thread, while everything on a Starlark heap must be `Send`. So the map
//! holds a [`DeferredFilesId`] and the files are registered with the thread
//! that runs the evaluation ([`DeferredFilesId::register`]).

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
/// held: the [`Arg`] itself, or where a stored index keeps it.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TaskSurface<A = Arg> {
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

impl<A> TaskSurface<A> {
    /// The same surface with each arg held as `f` makes it, or the first
    /// error `f` returns.
    pub fn try_map_args<B, E>(
        self,
        mut f: impl FnMut(A) -> Result<B, E>,
    ) -> Result<TaskSurface<B>, E> {
        Ok(TaskSurface {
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

impl TaskSurface {
    /// `task`'s surface, or `None` when it cannot be recorded: an internal
    /// task, one defined outside `root`, or one with an arg that holds a
    /// Starlark value (`args.custom`).
    pub fn of(task: &dyn TaskLike<'_>, root: &Path) -> Option<TaskSurface> {
        if task.internal() {
            return None;
        }
        let surface = TaskSurface {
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
        };
        // A custom arg fails here, and only here.
        serde_json::to_value(&surface).ok()?;
        Some(surface)
    }
}

/// Whether `a` and `b` show the CLI the same surface: every [`TaskLike`]
/// field help, `describe` and parsing read, args included, compared as
/// recorded. `false` when either cannot be recorded.
pub fn same_surface(a: &dyn TaskLike<'_>, b: &dyn TaskLike<'_>) -> bool {
    let Some(dir) = a.path().parent() else {
        return false;
    };
    a.path() == b.path()
        && match (TaskSurface::of(a, dir), TaskSurface::of(b, dir)) {
            (Some(x), Some(y)) => serde_json::to_value(x).ok() == serde_json::to_value(y).ok(),
            _ => false,
        }
}

/// Evaluates the files of deferred tasks on demand, for the
/// [`crate::engine::task_map::TaskMap`] holding them.
pub trait DeferredTaskFiles {
    /// Evaluate deferred file `file` and return the tasks it defines, live on
    /// `heap`, in the order its stubs were inserted.
    fn load<'v>(&self, file: usize, heap: Heap<'v>) -> anyhow::Result<Vec<Value<'v>>>;
}

thread_local! {
    static REGISTERED: RefCell<Vec<Rc<dyn DeferredTaskFiles>>> = const { RefCell::new(Vec::new()) };
}

/// Names a [`DeferredTaskFiles`] registered with one thread.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeferredFilesId {
    thread: ThreadId,
    index: usize,
}

impl DeferredFilesId {
    /// Register `files` with the current thread, for as long as it runs.
    pub fn register(files: Rc<dyn DeferredTaskFiles>) -> DeferredFilesId {
        REGISTERED.with_borrow_mut(|registered| {
            registered.push(files);
            DeferredFilesId {
                thread: std::thread::current().id(),
                index: registered.len() - 1,
            }
        })
    }

    /// The files it names, or `None` on any thread but the one they were
    /// registered with.
    pub fn files(self) -> Option<Rc<dyn DeferredTaskFiles>> {
        if self.thread != std::thread::current().id() {
            return None;
        }
        REGISTERED.with_borrow(|registered| registered.get(self.index).cloned())
    }
}

/// A stand-in for a task of deferred file [`DeferredTask::file`], built
/// from its [`TaskSurface`]. See the module docs.
#[derive(Debug, Display, ProvidesStaticType, NoSerialize, Allocative)]
#[display("<DeferredTask>")]
pub struct DeferredTask {
    /// Which file of the map's [`DeferredTaskFiles`] defines it.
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
    /// The stand-in for `surface`, defined in deferred file `file` of a
    /// module rooted at `root`.
    pub fn new(file: usize, surface: TaskSurface, root: &Path) -> DeferredTask {
        DeferredTask {
            file,
            kind: surface.kind,
            group: surface.group,
            path: root.join(&surface.path),
            summary: surface.summary,
            description: surface.description,
            category: surface.category,
            friendly_kind: surface.friendly_kind,
            show_task_options: surface.show_task_options,
            keep_history: surface.keep_history,
            display: surface.display,
            args: surface.args.into_iter().collect(),
        }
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
