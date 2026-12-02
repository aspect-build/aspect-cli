//! Formatting profiles from AXL: evaluates profile files with starlark-rust and
//! converts a profile value into `bazel-starlark`'s [`ProfileSpec`] and
//! [`Profile`], so that `bazel-starlark` itself stays free of starlark-rust.
//!
//! A profile is an AXL `Profile` record (see `profile.axl` in the CLI's
//! `@aspect//starlark_format/` module, which documents the schema). It is
//! converted once; formatting then reads the frozen Rust struct, with no AXL
//! evaluation per file.
//!
//! - [`spec_from_value`] and [`profile_from_value`] convert a value the caller
//!   evaluated, such as the profile an `aspect` task passes to a Rust builtin.
//! - [`builtin`] evaluates one of the builtin profile files embedded from
//!   `crates/aspect-cli/src/builtins/aspect/starlark_format/`, and [`load`] a
//!   profile file on disk.
//! - [`render`] prints the builtin profiles as `bazel-starlark`'s generated
//!   `src/profiles_generated.rs`, so code without an AXL evaluator gets the same
//!   profiles; this crate's tests check that it is up to date.
//!
//! Profile files are evaluated with the Starlark standard library and AXL's
//! value types (`record`, `field`, `namespace`, typing), and nothing else: they
//! are data, and may load only the builtin profile files, by their
//! `@aspect//starlark_format/` paths as the CLI loads them, and files next to
//! them.

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, anyhow, bail};
use bazel_starlark::{Profile, ProfileSpec, TablesSpec};
use include_dir::{Dir, include_dir};
use starlark::environment::{FrozenModule, Globals, GlobalsBuilder, LibraryExtension, Module};
use starlark::eval::{Evaluator, FileLoader};
use starlark::syntax::{AstModule, Dialect, DialectTypes};
use starlark::values::dict::DictRef;
use starlark::values::list::ListRef;
use starlark::values::tuple::TupleRef;
use starlark::values::{Heap, Value};

/// The builtin profile files.
static BUILTIN: Dir<'_> =
    include_dir!("$CARGO_MANIFEST_DIR/../aspect-cli/src/builtins/aspect/starlark_format");

/// The symbol a profile file exports its profile as.
pub const PROFILE_SYMBOL: &str = "PROFILE";

/// The file and symbol that name the default profile.
const DEFAULT_FILE: &str = "default.axl";
const DEFAULT_SYMBOL: &str = "DEFAULT";

fn dialect() -> Dialect {
    Dialect {
        enable_def: true,
        enable_lambda: true,
        enable_load: true,
        enable_load_reexport: false,
        enable_keyword_only_arguments: true,
        enable_positional_only_arguments: true,
        enable_types: DialectTypes::Enable,
        enable_f_strings: true,
        enable_top_level_stmt: true,
        ..Default::default()
    }
}

fn globals() -> Globals {
    GlobalsBuilder::extended_by(&[
        LibraryExtension::EnumType,
        LibraryExtension::Filter,
        LibraryExtension::Json,
        LibraryExtension::Map,
        LibraryExtension::NamespaceType,
        LibraryExtension::Partial,
        LibraryExtension::Print,
        LibraryExtension::RecordType,
        LibraryExtension::SetType,
        LibraryExtension::StructType,
        LibraryExtension::Typing,
    ])
    .build()
}

/// The load path prefix of the builtin profile files.
pub const BUILTIN_PREFIX: &str = "@aspect//starlark_format/";

/// A profile file: one of the embedded builtin files, or a file on disk.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Source {
    Builtin(String),
    Disk(PathBuf),
}

impl Source {
    fn read(&self) -> anyhow::Result<String> {
        match self {
            Source::Builtin(name) => BUILTIN
                .get_file(name)
                .and_then(|f| f.contents_utf8())
                .map(str::to_owned)
                .ok_or_else(|| anyhow!("no builtin profile file {name}")),
            Source::Disk(path) => {
                std::fs::read_to_string(path).with_context(|| format!("{}", path.display()))
            }
        }
    }

    fn display(&self) -> String {
        match self {
            Source::Builtin(name) => format!("{BUILTIN_PREFIX}{name}"),
            Source::Disk(path) => path.display().to_string(),
        }
    }

    /// The file `load` names from this file: a builtin file by its
    /// `@aspect//starlark_format/` path, or a file next to this one as
    /// `./<name>.axl`.
    fn resolve(&self, load: &str) -> anyhow::Result<Source> {
        let file_name = |n: &str| n.ends_with(".axl") && !n.contains('/');
        if let Some(name) = load.strip_prefix(BUILTIN_PREFIX).filter(|n| file_name(n)) {
            return Ok(Source::Builtin(name.to_owned()));
        }
        if let Some(name) = load.strip_prefix("./").filter(|n| file_name(n)) {
            return Ok(match self {
                Source::Builtin(_) => Source::Builtin(name.to_owned()),
                Source::Disk(path) => Source::Disk(path.with_file_name(name)),
            });
        }
        bail!(
            "a profile file may load only `{BUILTIN_PREFIX}<name>.axl` and `./<name>.axl`, \
             not {load:?}"
        )
    }
}

/// Evaluates profile files, each once, resolving their loads (see
/// [`Source::resolve`]).
struct Loader {
    globals: Globals,
    modules: RefCell<HashMap<Source, FrozenModule>>,
    stack: RefCell<Vec<Source>>,
}

impl Loader {
    fn new() -> Loader {
        Loader {
            globals: globals(),
            modules: RefCell::new(HashMap::new()),
            stack: RefCell::new(Vec::new()),
        }
    }

    fn eval(&self, source: &Source) -> anyhow::Result<FrozenModule> {
        if let Some(m) = self.modules.borrow().get(source) {
            return Ok(m.clone());
        }
        if self.stack.borrow().contains(source) {
            bail!("load cycle through {}", source.display());
        }
        let text = source.read()?;
        let ast =
            AstModule::parse(&source.display(), text, &dialect()).map_err(|e| anyhow!("{e}"))?;
        self.stack.borrow_mut().push(source.clone());
        let result = Module::with_temp_heap(|module| {
            let mut eval = Evaluator::new(&module);
            eval.set_loader(self);
            eval.eval_module(ast, &self.globals)
                .map_err(|e| anyhow!("{e}"))?;
            drop(eval);
            module.freeze().map_err(|e| anyhow!("{e:?}"))
        });
        self.stack.borrow_mut().pop();
        let module = result?;
        self.modules
            .borrow_mut()
            .insert(source.clone(), module.clone());
        Ok(module)
    }

    /// The value `symbol` of `source`, converted with `f`.
    fn get<T>(
        &self,
        source: &Source,
        symbol: &str,
        f: impl for<'v> FnOnce(Value<'v>, Heap<'v>) -> anyhow::Result<T>,
    ) -> anyhow::Result<T> {
        let module = self.eval(source)?;
        let value = module
            .get(symbol)
            .map_err(|_| anyhow!("{}: no public `{symbol}`", source.display()))?;
        Module::with_temp_heap(|scratch| {
            let heap = scratch.heap();
            f(heap.access_owned_frozen_value(&value), heap)
        })
        .with_context(|| format!("{}: `{symbol}`", source.display()))
    }
}

impl FileLoader for Loader {
    fn load(&self, path: &str) -> starlark::Result<FrozenModule> {
        let from = self
            .stack
            .borrow()
            .last()
            .cloned()
            .expect("a file is loading");
        let source = from.resolve(path).map_err(starlark::Error::new_other)?;
        self.eval(&source).map_err(starlark::Error::new_other)
    }
}

/// The names of the builtin profile files that export a `PROFILE`, without
/// `.axl`, sorted.
pub fn builtin_names() -> anyhow::Result<Vec<String>> {
    let loader = Loader::new();
    let mut names = Vec::new();
    for f in BUILTIN.files() {
        let Some(name) = f.path().to_str().and_then(|n| n.strip_suffix(".axl")) else {
            continue;
        };
        if loader
            .eval(&Source::Builtin(format!("{name}.axl")))?
            .get(PROFILE_SYMBOL)
            .is_ok()
        {
            names.push(name.to_owned());
        }
    }
    names.sort();
    Ok(names)
}

/// The builtin profile `name`, the `PROFILE` of `<name>.axl`.
pub fn builtin(name: &str) -> anyhow::Result<ProfileSpec> {
    Loader::new().get(
        &Source::Builtin(format!("{name}.axl")),
        PROFILE_SYMBOL,
        spec_from_value,
    )
}

/// The name of the default builtin profile, `DEFAULT` of `default.axl`.
pub fn builtin_default() -> anyhow::Result<String> {
    Loader::new().get(
        &Source::Builtin(DEFAULT_FILE.to_owned()),
        DEFAULT_SYMBOL,
        |v, heap| string(attr(v, "name", heap)?),
    )
}

/// The profile `symbol` of the profile file at `path`, which may load the
/// builtin profile files by their `@aspect//starlark_format/` paths and files
/// next to it as `./<name>.axl`.
pub fn load(path: &Path, symbol: &str) -> anyhow::Result<ProfileSpec> {
    Loader::new().get(&Source::Disk(path.to_path_buf()), symbol, spec_from_value)
}

fn attr<'v>(v: Value<'v>, name: &str, heap: Heap<'v>) -> anyhow::Result<Value<'v>> {
    v.get_attr(name, heap)
        .map_err(|e| anyhow!("{e}"))?
        .ok_or_else(|| anyhow!("{} has no field `{name}`", v.get_type()))
}

fn string(v: Value) -> anyhow::Result<String> {
    v.unpack_str()
        .map(str::to_owned)
        .ok_or_else(|| anyhow!("expected a string, got {}", v.get_type()))
}

fn list(v: Value) -> anyhow::Result<Vec<Value>> {
    if let Some(l) = ListRef::from_value(v) {
        return Ok(l.content().to_vec());
    }
    if let Some(t) = TupleRef::from_value(v) {
        return Ok(t.content().to_vec());
    }
    bail!("expected a list, got {}", v.get_type())
}

fn strings(v: Value) -> anyhow::Result<Vec<String>> {
    list(v)?.into_iter().map(string).collect()
}

fn dict(v: Value) -> anyhow::Result<Vec<(Value, Value)>> {
    let d =
        DictRef::from_value(v).ok_or_else(|| anyhow!("expected a dict, got {}", v.get_type()))?;
    Ok(d.iter().collect())
}

fn boolean(v: Value) -> anyhow::Result<bool> {
    v.unpack_bool()
        .ok_or_else(|| anyhow!("expected a bool, got {}", v.get_type()))
}

/// The keys of a `dict[str, list[str]]`, each with its strings.
fn string_lists(v: Value) -> anyhow::Result<Vec<(String, Vec<String>)>> {
    dict(v)?
        .into_iter()
        .map(|(k, v)| Ok((string(k)?, strings(v)?)))
        .collect()
}

/// Converts an AXL `Profile` value into a [`ProfileSpec`], without checking
/// names (see [`profile_from_value`]).
pub fn spec_from_value<'v>(v: Value<'v>, heap: Heap<'v>) -> anyhow::Result<ProfileSpec> {
    let field = |name: &str| attr(v, name, heap).with_context(|| format!("field `{name}`"));
    let tables = field("tables")?;
    let table = |name: &str| attr(tables, name, heap).with_context(|| format!("table `{name}`"));
    Ok(ProfileSpec {
        name: string(field("name")?)?,
        buildtools: string(field("buildtools")?)?,
        features: strings(field("features")?)?,
        file_types: list(field("file_types")?)?
            .into_iter()
            .map(|rule| match &list(rule)?[..] {
                [m, value, ty] => Ok((string(*m)?, string(*value)?, string(*ty)?)),
                _ => bail!("a file type rule is (match, value, file type)"),
            })
            .collect::<anyhow::Result<_>>()?,
        layouts: dict(field("layouts")?)?
            .into_iter()
            .map(|(k, v)| Ok((string(k)?, string(v)?)))
            .collect::<anyhow::Result<_>>()?,
        rewrites: list(field("rewrites")?)?
            .into_iter()
            .map(|r| match &list(r)?[..] {
                [name, types] => Ok((string(*name)?, strings(*types)?)),
                _ => bail!("a rewrite is (name, file types)"),
            })
            .collect::<anyhow::Result<_>>()?,
        keep_together: string_lists(field("keep_together")?)?,
        compact_calls: string_lists(field("compact_calls")?)?,
        tables: TablesSpec {
            label_args: strings(table("label_args")?)?,
            label_denylist: strings(table("label_denylist")?)?,
            sortable_list_args: strings(table("sortable_list_args")?)?,
            sortable_denylist: strings(table("sortable_denylist")?)?,
            sortable_allowlist: strings(table("sortable_allowlist")?)?,
            name_priority: dict(table("name_priority")?)?
                .into_iter()
                .map(|(k, v)| {
                    let n = v
                        .unpack_i32()
                        .ok_or_else(|| anyhow!("a name priority is an int"))?;
                    Ok((string(k)?, n as i64))
                })
                .collect::<anyhow::Result<_>>()?,
            strip_label_leading_slashes: boolean(table("strip_label_leading_slashes")?)?,
            shorten_absolute_labels_to_relative: boolean(table(
                "shorten_absolute_labels_to_relative",
            )?)?,
            module_overrides: strings(table("module_overrides")?)?,
        },
    })
}

/// Converts an AXL `Profile` value into a checked [`Profile`], once.
pub fn profile_from_value<'v>(v: Value<'v>, heap: Heap<'v>) -> anyhow::Result<Arc<Profile>> {
    let spec = spec_from_value(v, heap)?;
    Ok(Arc::new(Profile::from_spec(&spec).map_err(|e| anyhow!(e))?))
}

fn rust_str(s: &str) -> String {
    format!("{s:?}")
}

fn rust_strings(items: &[String]) -> String {
    let items: Vec<String> = items.iter().map(|s| rust_str(s)).collect();
    format!("s(&[{}])", items.join(", "))
}

fn rust_string_lists(items: &[(String, Vec<String>)]) -> String {
    let items: Vec<String> = items
        .iter()
        .map(|(k, v)| format!("({}.into(), {})", rust_str(k), rust_strings(v)))
        .collect();
    format!("vec![{}]", items.join(", "))
}

/// The Rust expression building `spec`.
fn render_spec(spec: &ProfileSpec) -> String {
    let t = &spec.tables;
    let mut out = String::new();
    out.push_str("ProfileSpec {\n");
    out.push_str(&format!("        name: {}.into(),\n", rust_str(&spec.name)));
    out.push_str(&format!(
        "        buildtools: {}.into(),\n",
        rust_str(&spec.buildtools)
    ));
    out.push_str(&format!(
        "        features: {},\n",
        rust_strings(&spec.features)
    ));
    let rules: Vec<String> = spec
        .file_types
        .iter()
        .map(|(m, v, ty)| {
            format!(
                "({}.into(), {}.into(), {}.into())",
                rust_str(m),
                rust_str(v),
                rust_str(ty)
            )
        })
        .collect();
    out.push_str(&format!(
        "        file_types: vec![{}],\n",
        rules.join(", ")
    ));
    let layouts: Vec<String> = spec
        .layouts
        .iter()
        .map(|(k, v)| format!("({}.into(), {}.into())", rust_str(k), rust_str(v)))
        .collect();
    out.push_str(&format!("        layouts: vec![{}],\n", layouts.join(", ")));
    out.push_str(&format!(
        "        rewrites: {},\n",
        rust_string_lists(&spec.rewrites)
    ));
    out.push_str(&format!(
        "        keep_together: {},\n",
        rust_string_lists(&spec.keep_together)
    ));
    out.push_str(&format!(
        "        compact_calls: {},\n",
        rust_string_lists(&spec.compact_calls)
    ));
    out.push_str("        tables: TablesSpec {\n");
    for (name, items) in [
        ("label_args", &t.label_args),
        ("label_denylist", &t.label_denylist),
        ("sortable_list_args", &t.sortable_list_args),
        ("sortable_denylist", &t.sortable_denylist),
        ("sortable_allowlist", &t.sortable_allowlist),
    ] {
        out.push_str(&format!("            {name}: {},\n", rust_strings(items)));
    }
    let priorities: Vec<String> = t
        .name_priority
        .iter()
        .map(|(k, v)| format!("({}.into(), {v})", rust_str(k)))
        .collect();
    out.push_str(&format!(
        "            name_priority: vec![{}],\n",
        priorities.join(", ")
    ));
    out.push_str(&format!(
        "            strip_label_leading_slashes: {},\n",
        t.strip_label_leading_slashes
    ));
    out.push_str(&format!(
        "            shorten_absolute_labels_to_relative: {},\n",
        t.shorten_absolute_labels_to_relative
    ));
    out.push_str(&format!(
        "            module_overrides: {},\n",
        rust_strings(&t.module_overrides)
    ));
    out.push_str("        },\n    }");
    out
}

/// `bazel-starlark`'s `src/profiles_generated.rs`: every builtin profile as a
/// [`ProfileSpec`], and the name of the default one. Name priorities and dict
/// entries keep the order AXL gives them.
pub fn render() -> anyhow::Result<String> {
    let names = builtin_names()?;
    let default = builtin_default()?;
    let mut out = String::from(
        "//! The builtin formatting profiles as `ProfileSpec`s, generated from their AXL\n\
         //! sources in `crates/aspect-cli/src/builtins/aspect/starlark_format/` by\n\
         //! `ORION_UPDATE_PROFILES=1 cargo test -p bazel-starlark-profile`. Do not edit.\n\n\
         use crate::profile::{ProfileSpec, TablesSpec};\n\n\
         fn s(items: &[&str]) -> Vec<String> {\n    items.iter().map(|s| s.to_string()).collect()\n}\n\n",
    );
    out.push_str(&format!(
        "/// The names of the builtin profiles.\npub const NAMES: [&str; {}] = [{}];\n\n",
        names.len(),
        names
            .iter()
            .map(|n| rust_str(n))
            .collect::<Vec<_>>()
            .join(", ")
    ));
    out.push_str(&format!(
        "/// The default profile for user-facing formatting.\npub const DEFAULT: &str = {};\n\n",
        rust_str(&default)
    ));
    out.push_str("/// The builtin profile `name`, as written.\npub fn spec(name: &str) -> Option<ProfileSpec> {\n    match name {\n");
    for name in &names {
        let spec = builtin(name)?;
        if spec.name != *name {
            bail!("{name}.axl: its PROFILE is named `{}`", spec.name);
        }
        out.push_str(&format!(
            "        {} => Some({}),\n",
            rust_str(name),
            render_spec(&spec)
        ));
    }
    out.push_str("        _ => None,\n    }\n}\n");
    Ok(out)
}

#[cfg(test)]
mod tests;
