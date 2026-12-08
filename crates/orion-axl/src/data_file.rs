//! `generate.data_file(path)`: a data file of an extension's module, such as a
//! table the extension ships, read only when a callback first asks for it.
//!
//! A module calls `generate.data_file` when it loads. The path resolves as a load
//! path does (`./x` and `../x` from the loading file's directory, anything
//! else from the module root, never outside it), and the file must exist then;
//! nothing is read. [`load`](crate::load) lists the file among the extension
//! files, so watch mode loads the languages again when it changes. The value,
//! an `generate.DataFile`, is frozen with the module and shared by every worker:
//! its `json()` reads and decodes the file on the first call, on whichever
//! thread makes it, and every later call returns the same frozen value. A run
//! that never calls it never reads the file.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use allocative::Allocative;
use derive_more::Display;
use starlark::any::ProvidesStaticType;
use starlark::environment::{Methods, MethodsBuilder, MethodsStatic, Module};
use starlark::eval::Evaluator;
use starlark::starlark_module;
use starlark::starlark_simple_value;
use starlark::values::{
    Heap, NoSerialize, OwnedFrozenValue, StarlarkValue, Value, ValueLike, starlark_value,
};

/// The file a module is loaded from, as an evaluator's `extra` while the
/// module loads, and the data files it declared.
#[derive(ProvidesStaticType)]
pub(crate) struct Loading {
    root: PathBuf,
    path: PathBuf,
    data_files: RefCell<Vec<PathBuf>>,
}

impl Loading {
    /// The loading of `path`, a file of the module rooted at `root`.
    pub(crate) fn new(root: &Path, path: &Path) -> Loading {
        Loading {
            root: root.to_path_buf(),
            path: path.to_path_buf(),
            data_files: RefCell::new(Vec::new()),
        }
    }

    /// The data files the module declared, by absolute path.
    pub(crate) fn data_files(self) -> Vec<PathBuf> {
        self.data_files.into_inner()
    }
}

/// `generate.data_file(path)` in the module `eval` loads.
pub(crate) fn declare(path: &str, eval: &Evaluator<'_, '_, '_>) -> anyhow::Result<DataFile> {
    let loading = eval
        .extra
        .and_then(|e| e.downcast_ref::<Loading>())
        .ok_or_else(|| {
            anyhow::anyhow!(
                "generate.data_file is called when an extension module loads, not later"
            )
        })?;
    let file = crate::loader::module_file(path, &loading.root, &loading.path)?;
    if !file.is_file() {
        anyhow::bail!("generate.data_file: no file {}", file.display());
    }
    loading.data_files.borrow_mut().push(file.clone());
    Ok(DataFile {
        name: path.to_owned(),
        path: file,
        json: OnceLock::new(),
    })
}

/// A data file of an extension's module: `generate.data_file(path)`.
#[derive(Debug, Display, ProvidesStaticType, NoSerialize, Allocative)]
#[display("generate.data_file({name:?})")]
pub struct DataFile {
    /// The path as the module gave it.
    name: String,
    #[allocative(skip)]
    path: PathBuf,
    /// The file decoded as JSON, or why it could not be, once a call asked.
    #[allocative(skip)]
    json: OnceLock<Result<OwnedFrozenValue, String>>,
}

starlark_simple_value!(DataFile);

#[starlark_value(type = "generate.DataFile")]
impl<'v> StarlarkValue<'v> for DataFile {
    fn get_methods() -> Option<&'static Methods> {
        static RES: MethodsStatic = MethodsStatic::new("orion_data_file", data_file_methods);
        Some(RES.methods())
    }
}

/// `path` read and decoded by the extensions' own `json.decode`, frozen.
fn decode(path: &Path) -> anyhow::Result<OwnedFrozenValue> {
    let text =
        std::fs::read_to_string(path).map_err(|e| anyhow::anyhow!("{}: {e}", path.display()))?;
    let globals = crate::loader::globals();
    let json = globals
        .iter()
        .find_map(|(name, value)| (name == "json").then_some(value))
        .ok_or_else(|| anyhow::anyhow!("the extension globals have no `json`"))?;
    Module::with_temp_heap(|module| {
        let decode = json
            .to_value()
            .get_attr_error("decode", module.heap())
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        let text = module.heap().alloc(text);
        let mut eval = Evaluator::new(&module);
        let value = eval
            .eval_function(decode, &[text], &[])
            .map_err(|e| anyhow::anyhow!("{}: {e}", path.display()))?;
        drop(eval);
        module.set("value", value);
        let frozen = module.freeze().map_err(|e| anyhow::anyhow!("{e:?}"))?;
        frozen.get("value").map_err(|e| anyhow::anyhow!("{e:?}"))
    })
}

#[starlark_module]
fn data_file_methods(registry: &mut MethodsBuilder) {
    /// The file decoded as JSON, as `json.decode` decodes it. The first call
    /// reads and decodes it; every call returns that frozen value, which a
    /// callback reads but cannot change.
    fn json<'v>(this: Value<'v>, heap: Heap<'v>) -> anyhow::Result<Value<'v>> {
        let file = this
            .downcast_ref::<DataFile>()
            .expect("generate.DataFile methods are called on an generate.DataFile");
        let decoded = file
            .json
            .get_or_init(|| decode(&file.path).map_err(|e| format!("{e:#}")))
            .clone()
            .map_err(anyhow::Error::msg)?;
        Ok(heap.access_owned_frozen_value(&decoded))
    }
}
