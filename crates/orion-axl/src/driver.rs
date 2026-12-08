//! Drivers: the AXL function that composes the core's stages into a run.
//!
//! The core implements [`Pipeline`], one method per stage, each parallel
//! inside; a driver gets it as an `generate.Run` and calls the stages in its
//! own order. `aspect generate` and the parity harness run the same default
//! driver, `fix_update` of `@aspect//generate/driver.axl` (Gazelle v2's fix-update);
//! a driver of its own ([`Driver::File`]) can put stages between the core's,
//! such as a report over `run.build_file(dir)`.
//!
//! Stages name directories by `generate.Dir` values, which `run.walk()` and
//! `run.visit(rels)` return: `.rel` (relative to the repository root, `""`
//! for the root) and `.update` (whether the run updates its BUILD file, or
//! only indexes it). The stages:
//!
//! | method | stage |
//! | --- | --- |
//! | `run.on_start()` | every language's `on_start` |
//! | `run.walk()` | walk the repository and configure the core's directives; the directories visited, in post-order |
//! | `run.configure(dirs)` | each language's directives and `configure`, parents first; a `configure` that fails stops the run |
//! | `run.extract(dirs)` | the updated directories' sources; each is extracted, through the cache, when `generate_rules` first reads it |
//! | `run.generate(dirs)` | `fix` then `generate_rules` in each updated directory, children first, and `map_kind`; the directories languages asked to index |
//! | `run.merge(dirs)` | merge the generated rules into the BUILD files, before resolution |
//! | `run.index(dirs)` | index the rules of the directories |
//! | `run.visit(rels)` | visit the directories lazy indexing asked for, with their unvisited parents |
//! | `run.on_resolve()` | every language's `on_resolve` |
//! | `run.resolve(dirs)` | finish the index, resolve the generated rules and merge their resolve attributes |
//! | `run.emit(dirs)` | fix loads, format, and write, print or diff the files; nothing once the run has failed |
//! | `run.on_finish()` | every language's `on_finish` |
//!
//! `run.failed` says whether the run has failed, so that it writes nothing;
//! an error of severity `failing` fails only its exit code, after every file
//! is written, and leaves it False. `run.report` and `print()` report as
//! callbacks do. A stage that cannot go on, such as a walk that
//! hits a fatal error, fails the driver; the core reports why.

use std::path::PathBuf;
use std::sync::Arc;

use allocative::Allocative;
use derive_more::Display;
use starlark::environment::{Methods, MethodsBuilder, MethodsStatic, Module};
use starlark::eval::Evaluator;
use starlark::starlark_module;
use starlark::starlark_simple_value;
use starlark::values::list::UnpackList;
use starlark::values::none::{NoneOr, NoneType};
use starlark::values::{
    Heap, NoSerialize, ProvidesStaticType, StarlarkValue, Value, ValueLike, starlark_value,
};

use crate::loader::Loader;
use crate::report::{Log, Message};
use crate::view::{BuildFile, BuildFileView};

/// A directory of a run, as stages name it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirInfo {
    /// The core's id of the directory.
    pub id: usize,
    pub rel: String,
    /// Whether the run updates its BUILD file; otherwise it is only indexed.
    pub update: bool,
}

/// The stages of a run; see the module docs. A stage returns an error only
/// when the run cannot go on, after the core has recorded why.
pub trait Pipeline: Send + Sync {
    fn on_start(&self) -> Result<(), String>;
    fn walk(&self) -> Result<Vec<DirInfo>, String>;
    fn configure(&self, dirs: &[usize]) -> Result<(), String>;
    fn extract(&self, dirs: &[usize]) -> Result<(), String>;
    /// Returns the directories languages asked to index, in order, each
    /// once.
    fn generate(&self, dirs: &[usize]) -> Result<Vec<String>, String>;
    fn merge(&self, dirs: &[usize]) -> Result<(), String>;
    fn index(&self, dirs: &[usize]) -> Result<(), String>;
    /// Returns the directories visited.
    fn visit(&self, rels: &[String]) -> Result<Vec<DirInfo>, String>;
    fn on_resolve(&self) -> Result<(), String>;
    fn resolve(&self, dirs: &[usize]) -> Result<(), String>;
    fn emit(&self, dirs: &[usize]) -> Result<(), String>;
    fn on_finish(&self) -> Result<(), String>;
    /// Whether the run has failed so that it writes nothing.
    fn failed(&self) -> bool;
    /// The directory's BUILD file as the run has it now: merged once
    /// `merge` ran, else as read, or None when there is none.
    fn build_file(&self, dir: usize) -> Result<Option<Arc<BuildFileView>>, String>;
    /// What the driver printed and reported, in order.
    fn say(&self, messages: Vec<Message>);
}

/// Which driver a run calls.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Driver {
    /// `fix_update` of `@aspect//generate/driver.axl`.
    #[default]
    Default,
    /// Function `symbol` of `file`, a file of the module rooted at `root`,
    /// loaded as extension files are.
    File {
        root: PathBuf,
        file: PathBuf,
        symbol: String,
    },
}

/// `generate.Run`: the stages of the run, for a driver.
#[derive(Display, ProvidesStaticType, NoSerialize, Allocative)]
#[display("generate.Run")]
pub struct Run {
    #[allocative(skip)]
    pipeline: Arc<dyn Pipeline>,
}

impl std::fmt::Debug for Run {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("generate.Run")
    }
}

starlark_simple_value!(Run);

#[starlark_value(type = "generate.Run")]
impl<'v> StarlarkValue<'v> for Run {
    fn get_attr(&self, attr: &str, _heap: Heap<'v>) -> Option<Value<'v>> {
        match attr {
            "failed" => Some(Value::new_bool(self.pipeline.failed())),
            _ => None,
        }
    }

    fn dir_attr(&self) -> Vec<String> {
        vec!["failed".to_owned()]
    }

    fn get_methods() -> Option<&'static Methods> {
        static RES: MethodsStatic = MethodsStatic::new("orion_run", run_methods);
        Some(RES.methods())
    }
}

/// `generate.Dir`: a directory of the run.
#[derive(Debug, Display, ProvidesStaticType, NoSerialize, Allocative)]
#[display("generate.Dir({:?})", info.rel)]
pub struct Dir {
    #[allocative(skip)]
    info: DirInfo,
}

starlark_simple_value!(Dir);

#[starlark_value(type = "generate.Dir")]
impl<'v> StarlarkValue<'v> for Dir {
    fn get_attr(&self, attr: &str, heap: Heap<'v>) -> Option<Value<'v>> {
        match attr {
            "rel" => Some(heap.alloc(self.info.rel.as_str())),
            "update" => Some(Value::new_bool(self.info.update)),
            _ => None,
        }
    }

    fn dir_attr(&self) -> Vec<String> {
        vec!["rel".to_owned(), "update".to_owned()]
    }
}

/// The pipeline behind `this`, after handing it what the driver said so far,
/// so the driver's output keeps its place among the stages'.
fn pipeline<'v>(this: Value<'v>, eval: &Evaluator) -> Arc<dyn Pipeline> {
    let run = this
        .downcast_ref::<Run>()
        .expect("generate.Run methods are called on one");
    if let Some(log) = eval.extra.and_then(|e| e.downcast_ref::<Log>()) {
        let said = log.take();
        if !said.is_empty() {
            run.pipeline.say(said);
        }
    }
    run.pipeline.clone()
}

fn ids(dirs: &UnpackList<&Dir>) -> Vec<usize> {
    dirs.items.iter().map(|d| d.info.id).collect()
}

fn dirs(infos: Vec<DirInfo>) -> Vec<Dir> {
    infos.into_iter().map(|info| Dir { info }).collect()
}

fn done(r: Result<(), String>) -> anyhow::Result<NoneType> {
    r.map(|()| NoneType).map_err(anyhow::Error::msg)
}

#[starlark_module]
fn run_methods(registry: &mut MethodsBuilder) {
    /// Call every language's `on_start`.
    fn on_start<'v>(this: Value<'v>, eval: &mut Evaluator<'v, '_, '_>) -> anyhow::Result<NoneType> {
        done(pipeline(this, eval).on_start())
    }

    /// Walk the repository: list each directory the run visits, read its
    /// BUILD file and apply the core's directives. Returns the directories,
    /// children before their parents.
    fn walk<'v>(this: Value<'v>, eval: &mut Evaluator<'v, '_, '_>) -> anyhow::Result<Vec<Dir>> {
        Ok(dirs(
            pipeline(this, eval).walk().map_err(anyhow::Error::msg)?,
        ))
    }

    /// Apply each language's directives and `configure` callback in `dirs`,
    /// each directory after its parent. A `configure` that fails stops the
    /// run once what was configured so far is reported.
    fn configure<'v>(
        this: Value<'v>,
        #[starlark(require = pos)] dirs: UnpackList<&'v Dir>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<NoneType> {
        done(pipeline(this, eval).configure(&ids(&dirs)))
    }

    /// Run the languages' extractions over the sources of the updated
    /// directories of `dirs`.
    fn extract<'v>(
        this: Value<'v>,
        #[starlark(require = pos)] dirs: UnpackList<&'v Dir>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<NoneType> {
        done(pipeline(this, eval).extract(&ids(&dirs)))
    }

    /// Run `fix`, then `generate_rules`, of each language in each updated
    /// directory of `dirs`, a directory after the directories below it, and
    /// apply `map_kind`. Returns the directories languages asked to index
    /// with `ctx.index_dirs`.
    fn generate<'v>(
        this: Value<'v>,
        #[starlark(require = pos)] dirs: UnpackList<&'v Dir>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<Vec<String>> {
        pipeline(this, eval)
            .generate(&ids(&dirs))
            .map_err(anyhow::Error::msg)
    }

    /// Merge the generated rules of `dirs` into their BUILD files, before
    /// resolution.
    fn merge<'v>(
        this: Value<'v>,
        #[starlark(require = pos)] dirs: UnpackList<&'v Dir>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<NoneType> {
        done(pipeline(this, eval).merge(&ids(&dirs)))
    }

    /// Index the rules of `dirs`: the merged rules of an updated directory,
    /// the rules as read of one only indexed. Fails once resolution has
    /// started.
    fn index<'v>(
        this: Value<'v>,
        #[starlark(require = pos)] dirs: UnpackList<&'v Dir>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<NoneType> {
        done(pipeline(this, eval).index(&ids(&dirs)))
    }

    /// Visit the directories `rels` (relative to the repository root) that
    /// the run has not visited, each after its unvisited parents, as
    /// Gazelle's lazy indexing does; a directory the walk excludes or that
    /// does not exist ends its chain. Returns the directories visited, which
    /// are only indexed.
    fn visit<'v>(
        this: Value<'v>,
        #[starlark(require = pos)] rels: UnpackList<String>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<Vec<Dir>> {
        Ok(dirs(
            pipeline(this, eval)
                .visit(&rels.items)
                .map_err(anyhow::Error::msg)?,
        ))
    }

    /// Call every language's `on_resolve`.
    fn on_resolve<'v>(
        this: Value<'v>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<NoneType> {
        done(pipeline(this, eval).on_resolve())
    }

    /// Resolve the generated rules of `dirs` and merge their resolve
    /// attributes. The first call finishes the index.
    fn resolve<'v>(
        this: Value<'v>,
        #[starlark(require = pos)] dirs: UnpackList<&'v Dir>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<NoneType> {
        done(pipeline(this, eval).resolve(&ids(&dirs)))
    }

    /// Fix the loads of the BUILD files of `dirs` and write, print or diff
    /// them as the run's mode says. Does nothing once the run has failed.
    fn emit<'v>(
        this: Value<'v>,
        #[starlark(require = pos)] dirs: UnpackList<&'v Dir>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<NoneType> {
        done(pipeline(this, eval).emit(&ids(&dirs)))
    }

    /// Call every language's `on_finish`.
    fn on_finish<'v>(
        this: Value<'v>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<NoneType> {
        done(pipeline(this, eval).on_finish())
    }

    /// The BUILD file of `dir` as the run has it now, an `generate.BuildFile`,
    /// or None when there is none.
    fn build_file<'v>(
        this: Value<'v>,
        #[starlark(require = pos)] dir: &'v Dir,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<Value<'v>> {
        let view = pipeline(this, eval)
            .build_file(dir.info.id)
            .map_err(anyhow::Error::msg)?;
        let heap = eval.heap();
        Ok(match view {
            Some(view) => heap.alloc(BuildFile { view, edits: None }),
            None => Value::new_none(),
        })
    }

    /// Report `message` with `severity` ("info", "warning", "error" or
    /// "failing"), about the file at `path` (relative to the repository
    /// root) when given; `code` names the message's cause with a failure
    /// code, or a list of them for a message that joins several. `plain`
    /// writes an "info" message alone, as `print()`: no log prefix, no path.
    fn report<'v>(
        #[allow(unused)] this: Value<'v>,
        #[starlark(require = pos)] severity: &str,
        #[starlark(require = pos)] message: &str,
        #[starlark(require = named, default = NoneOr::None)] path: NoneOr<String>,
        #[starlark(require = named, default = NoneOr::None)] code: NoneOr<Value<'v>>,
        #[starlark(require = named, default = false)] plain: bool,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<NoneType> {
        crate::report::report(
            eval,
            severity,
            message,
            path.into_option(),
            code.into_option(),
            plain,
        )?;
        Ok(NoneType)
    }
}

/// Call `driver` with `pipeline` as its `generate.Run`, on the current thread.
/// What the driver prints and reports goes to the pipeline. Returns the
/// error that ended the driver, with its traceback: a stage that could not
/// go on, a `fail()`, or a driver that does not load.
pub fn run(pipeline: Arc<dyn Pipeline>, driver: &Driver) -> Result<(), String> {
    let function = match driver {
        Driver::Default => {
            crate::stdlib::export("driver.axl", "fix_update", None).map_err(|e| format!("{e:#}"))?
        }
        Driver::File { root, file, symbol } => {
            let loader = Loader::new();
            let module = crate::loader::confine(root, file)
                .and_then(|path| loader.eval(root, &path))
                .map_err(|e| format!("driver {}: {e:#}", file.display()))?;
            let prints = loader.prints();
            if !prints.is_empty() {
                pipeline.say(prints.into_iter().map(Message::Print).collect());
            }
            module
                .get(symbol)
                .map_err(|_| format!("driver {}: no public `{symbol}` to run", file.display()))?
        }
    };
    let log = Log::default();
    let result = Module::with_temp_heap(|module| {
        let mut eval = Evaluator::new(&module);
        eval.set_print_handler(&log);
        eval.extra = Some(&log);
        let heap = eval.heap();
        let run = heap.alloc(Run {
            pipeline: pipeline.clone(),
        });
        let f = heap.access_owned_frozen_value(&function);
        match eval.eval_function(f, &[run], &[]) {
            Err(e) => Err(e.to_string()),
            Ok(v) if !v.is_none() => Err(format!(
                "the driver returned `{}`; return None",
                v.get_type()
            )),
            Ok(_) => Ok(()),
        }
    });
    let said = log.take();
    if !said.is_empty() {
        pipeline.say(said);
    }
    result
}
