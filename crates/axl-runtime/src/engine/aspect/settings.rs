//! `ctx.aspect.settings` and the `aspect.setting_keys()` global: the
//! settings `aspect settings` reads and writes
//! (`crate::settings`), under `"settings"` in the user's
//! `~/.aspect/config.json` or, with `repo = True`, the repository's
//! `.aspect/config.json`.
//!
//! Each writer returns `None` when done (nothing to change included),
//! `unset` whether it removed anything (`True` or `False`); else why not as
//! a string, and then writes nothing: an unknown key, a bad
//! value (in a repository's file, a `console.editor` URL template),
//! `repo = True` outside a repository or where the root found is a home
//! directory, or a file it cannot keep. Every key
//! may be written to either file. A repository's file is written
//! under the user's lock, so the checkout gets no lock file.

use std::path::PathBuf;

use allocative::Allocative;
use derive_more::Display;
use starlark::environment::{GlobalsBuilder, Methods, MethodsBuilder, MethodsStatic};
use starlark::eval::Evaluator;
use starlark::starlark_module;
use starlark::starlark_simple_value;
use starlark::values::list_or_tuple::UnpackListOrTuple;
use starlark::values::none::NoneOr;
use starlark::values::starlark_value_as_type::StarlarkValueAsType;
use starlark::values::{self, NoSerialize, ProvidesStaticType, Value, starlark_value};

use crate::engine::store::Env;
use crate::settings::{Change, Key};

#[derive(Debug, Display, ProvidesStaticType, NoSerialize, Allocative)]
#[display("<aspect.Settings>")]
pub struct Settings {}

starlark_simple_value!(Settings);

#[starlark_value(type = "aspect.Settings")]
impl<'v> values::StarlarkValue<'v> for Settings {
    fn get_methods() -> Option<&'static Methods> {
        static RES: MethodsStatic = MethodsStatic::new("settings_methods", settings_methods);
        Some(RES.methods())
    }
}

/// Where a write goes and whose lock it takes: `path` when given (for
/// tests), else the repository's file with `repo`, else the user's; and the
/// key.
fn target(
    name: &str,
    repo: bool,
    path: NoneOr<String>,
) -> Result<(&'static Key, PathBuf, PathBuf), String> {
    let key = crate::settings::key(name)?;
    if let Some(path) = path.into_option() {
        let path = PathBuf::from(path);
        return Ok((key, path.clone(), path));
    }
    let user = crate::config_json::user_path().map_err(|e| e.to_string())?;
    if repo {
        return Ok((key, crate::settings::checked_repo_write_path()?, user));
    }
    Ok((key, user.clone(), user))
}

/// `key` and where it is set for this run (`crate::settings::sources`),
/// warning of what is wrong with a file. The values are as the files hold
/// them, judged by their readers: one may hold a number AXL cannot hold,
/// which [`for_axl`] writes as its text.
fn sources_of(
    key: &str,
    eval: &Evaluator,
) -> anyhow::Result<(&'static crate::settings::Key, Vec<serde_json::Value>)> {
    let key = crate::settings::key(key).map_err(|e| anyhow::anyhow!(e))?;
    let user = crate::config_json::user_path().ok();
    let repo = crate::config_json::repo_path();
    let axl = axl_layers(eval);
    let var = |name: &str| std::env::var(name).ok();
    let cx = crate::settings::Context {
        user: user.as_deref(),
        repo: repo.as_deref(),
        var: &var,
        link: crate::out::link_args(),
        axl: &axl,
    };
    let (found, warnings) = crate::settings::sources(key, &cx);
    for w in warnings {
        crate::config_json::queue_warning(w);
    }
    crate::config_json::flush_warnings();
    Ok((key, found))
}

/// `value` on `heap`, with every number AXL cannot hold (`1e400`) written as
/// its text (`axl_types::base::unrepresentable_numbers_as_text`), as a
/// `config.json` may hold one that its reader ignores.
fn for_axl<'v>(value: serde_json::Value, heap: values::Heap<'v>) -> Value<'v> {
    heap.alloc(axl_types::base::unrepresentable_numbers_as_text(value))
}

/// `result` as a writer returns it: `None`, or the reason.
fn outcome<'v>(result: Result<(), String>, heap: values::Heap<'v>) -> Value<'v> {
    match result {
        Ok(()) => Value::new_none(),
        Err(e) => heap.alloc(e),
    }
}

/// A refusal to write, said so: after a "did you mean" question, a sentence
/// of its own.
fn nothing_written(e: String) -> String {
    if e.ends_with('?') {
        format!("{e} Nothing written.")
    } else {
        format!("{e}; nothing written")
    }
}

fn items(values: UnpackListOrTuple<String>) -> Vec<String> {
    let mut seen = Vec::new();
    for v in values.items {
        if !seen.contains(&v) {
            seen.push(v);
        }
    }
    seen
}

/// What the `config.axl` files of the run evaluating set through `ctx.theme`.
fn axl_layers(eval: &Evaluator) -> crate::theme::AxlLayers {
    Env::from_eval(eval)
        .ok()
        .and_then(|env| env.theme_config.lock().ok().map(|l| l.clone()))
        .unwrap_or_default()
}

fn edit<'v>(
    key: &str,
    values: UnpackListOrTuple<String>,
    repo: bool,
    path: NoneOr<String>,
    add: bool,
    heap: values::Heap<'v>,
) -> Value<'v> {
    let items = items(values);
    let run_file = path.is_none();
    let result = target(key, repo, path).and_then(|(key, path, lock)| {
        crate::settings::check_items(key, &items).map_err(nothing_written)?;
        let change = if add {
            Change::Add(&items)
        } else {
            Change::Remove(&items)
        };
        crate::settings::write(&path, &lock, key, change)
            .map(|_| ())
            .map_err(|e| crate::config_json::write_error(&e, run_file))
    });
    outcome(result, heap)
}

#[starlark_module]
fn settings_methods(registry: &mut MethodsBuilder) {
    /// The path of the user's `~/.aspect/config.json`.
    #[starlark(attribute)]
    fn user_path<'v>(#[allow(unused)] this: Value<'v>) -> anyhow::Result<String> {
        Ok(crate::config_json::user_path()?.display().to_string())
    }

    /// The path of the repository's `.aspect/config.json` as the readers
    /// read it, `None` when there is none
    /// (`crate::config_json::repo_named_path`).
    #[starlark(attribute)]
    fn repo_read_path<'v>(#[allow(unused)] this: Value<'v>) -> anyhow::Result<NoneOr<String>> {
        Ok(match crate::config_json::repo_named_path() {
            Some(path) => NoneOr::Other(path.display().to_string()),
            None => NoneOr::None,
        })
    }

    /// The repository's `.aspect/config.json` that `repo = True` names,
    /// `None` outside a repository or where its root is a home directory
    /// (`crate::settings::repo_write_path`), whether or not it may be written.
    #[starlark(attribute)]
    fn repo_write_path<'v>(#[allow(unused)] this: Value<'v>) -> anyhow::Result<NoneOr<String>> {
        Ok(match crate::settings::repo_write_path() {
            Ok(path) => NoneOr::Other(path.display().to_string()),
            Err(_) => NoneOr::None,
        })
    }

    /// Why `repo = True` cannot write here, `None` when it can
    /// (`crate::settings::checked_repo_write_path`).
    #[starlark(attribute)]
    fn repo_write_error<'v>(#[allow(unused)] this: Value<'v>) -> anyhow::Result<NoneOr<String>> {
        Ok(match crate::settings::checked_repo_write_path() {
            Ok(_) => NoneOr::None,
            Err(e) => NoneOr::Other(e),
        })
    }

    /// `None` when `key` is a setting, else why not, naming the closest and
    /// every setting.
    fn check<'v>(
        #[allow(unused)] this: Value<'v>,
        #[starlark(require = pos)] key: &str,
    ) -> anyhow::Result<NoneOr<String>> {
        Ok(match crate::settings::key(key) {
            Ok(_) => NoneOr::None,
            Err(e) => NoneOr::Other(e),
        })
    }

    /// Where setting `key` is set for this run, highest precedence first, as
    /// dicts: `source` (`flag`, `env`, `user_config`, `repo_config`,
    /// `config_axl`, `default`) and `value`, with `path`, `name`, `absent`,
    /// `defers` (a valid value that leaves it to the next, as
    /// `theme.color_depth`'s `auto` does) and `ignored` (why the reader
    /// skips it) where they apply; a number too large for a float, as
    /// `1e400`, is its text (`"1e400"`). What is wrong with a `config.json` is
    /// warned about once a run. A list key's sources are the `config.json`
    /// files' alone. The repository's file is the one its readers read
    /// (`crate::config_json::repo_path`). Fails on an unknown key.
    fn sources<'v>(
        #[allow(unused)] this: Value<'v>,
        #[starlark(require = pos)] key: &str,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<Value<'v>> {
        let (_, found) = sources_of(key, eval)?;
        Ok(for_axl(serde_json::Value::Array(found), eval.heap()))
    }

    /// An object setting's value for this run (`theme.roles`, `themes`):
    /// its sources' objects merged as the theme merges them, a higher
    /// source's over a lower's, `theme.roles`' `dark` and `light` role by
    /// role (`crate::settings::merged`), a number too large for a float as
    /// its text, as `sources` gives it. Fails on an unknown key or one that
    /// is no object.
    fn merged<'v>(
        #[allow(unused)] this: Value<'v>,
        #[starlark(require = pos)] key: &str,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<Value<'v>> {
        let (key, found) = sources_of(key, eval)?;
        if key.kind != crate::settings::Kind::Object {
            anyhow::bail!("{} is not an object setting", key.name);
        }
        Ok(for_axl(crate::settings::merged(key, &found), eval.heap()))
    }

    /// Set `key` to `value`, as typed (`theme.color_depth`'s numbers are
    /// numbers), under `"settings"` in the user's `~/.aspect/config.json`,
    /// with `repo` the repository's `.aspect/config.json`, or the file at
    /// `path`, creating it when missing; `theme` is `theme.name`. `value` is
    /// checked by the rules of `key`'s reader first. `None` when done, else
    /// why not, nothing written. The reason may refer back to a warning the
    /// run already printed; pass `path` to get it in full.
    fn set<'v>(
        #[allow(unused)] this: Value<'v>,
        #[starlark(require = pos)] key: &str,
        #[starlark(require = pos)] value: &str,
        #[starlark(require = named, default = false)] repo: bool,
        #[starlark(require = named, default = NoneOr::None)] path: NoneOr<String>,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<Value<'v>> {
        let axl = axl_layers(eval);
        let run_file = path.is_none();
        let result = target(key, repo, path).and_then(|(key, path, lock)| {
            let user = crate::config_json::user_path().ok();
            let repo_config = crate::config_json::repo_path();
            let library = crate::settings::library(user.as_deref(), repo_config.as_deref(), &axl);
            let value =
                crate::settings::parse(key, value, repo, &library).map_err(nothing_written)?;
            crate::settings::write(&path, &lock, key, Change::Set(value))
                .map(|_| ())
                .map_err(|e| crate::config_json::write_error(&e, run_file))
        });
        Ok(outcome(result, eval.heap()))
    }

    /// Remove `key` from the file [`set`] writes, under `"settings"`; `theme`
    /// is the whole theme, a `theme.*` field that field alone. When done,
    /// whether the file changed: `True` when it removed a value, of any
    /// shape, `False` when the file held none at `key`. Else why not, a
    /// string. The reason may refer back to a warning the run already
    /// printed; pass `path` to get it in full.
    fn unset<'v>(
        #[allow(unused)] this: Value<'v>,
        #[starlark(require = pos)] key: &str,
        #[starlark(require = named, default = false)] repo: bool,
        #[starlark(require = named, default = NoneOr::None)] path: NoneOr<String>,
        heap: values::Heap<'v>,
    ) -> anyhow::Result<Value<'v>> {
        let whole_theme = key == "theme";
        let run_file = path.is_none();
        let result = target(key, repo, path).and_then(|(key, path, lock)| {
            let change = if whole_theme {
                Change::UnsetTheme
            } else {
                Change::Unset
            };
            crate::settings::write(&path, &lock, key, change)
                .map_err(|e| crate::config_json::write_error(&e, run_file))
        });
        Ok(match result {
            Ok(removed) => Value::new_bool(removed),
            Err(e) => heap.alloc(e),
        })
    }

    /// Add `values` (a list) to the list setting `key` in the file [`set`]
    /// writes, in one write, each once. Every value is checked first (a
    /// tip id for `tips.silence`), and one that is not writes none. `None`
    /// when done, each already there included, else why not. The reason may
    /// refer back to a warning the run already printed; pass `path` to get
    /// it in full.
    fn add<'v>(
        #[allow(unused)] this: Value<'v>,
        #[starlark(require = pos)] key: &str,
        #[starlark(require = pos)] values: UnpackListOrTuple<String>,
        #[starlark(require = named, default = false)] repo: bool,
        #[starlark(require = named, default = NoneOr::None)] path: NoneOr<String>,
        heap: values::Heap<'v>,
    ) -> anyhow::Result<Value<'v>> {
        Ok(edit(key, values, repo, path, true, heap))
    }

    /// Remove `values` from the list setting `key`, as [`add`] adds them; a
    /// list left empty is removed. `None` when done, each already absent
    /// included, else why not. The reason may refer back to a warning the
    /// run already printed; pass `path` to get it in full.
    fn remove<'v>(
        #[allow(unused)] this: Value<'v>,
        #[starlark(require = pos)] key: &str,
        #[starlark(require = pos)] values: UnpackListOrTuple<String>,
        #[starlark(require = named, default = false)] repo: bool,
        #[starlark(require = named, default = NoneOr::None)] path: NoneOr<String>,
        heap: values::Heap<'v>,
    ) -> anyhow::Result<Value<'v>> {
        Ok(edit(key, values, repo, path, false, heap))
    }
}

#[starlark_module]
fn register_types(globals: &mut GlobalsBuilder) {
    const Settings: StarlarkValueAsType<Settings> = StarlarkValueAsType::new();

    /// Every setting `aspect settings` manages, in the order `show` lists
    /// them, as dicts: `name`, `kind` (`value`, `list` or `object`),
    /// `accepts` (what it takes, in words) and `repo_accepts` (what a
    /// repository's file takes, which `--repo` writes: less, for
    /// `console.editor`). A global (`aspect.setting_keys()`), so a task's
    /// help can be made from it at load.
    fn setting_keys<'v>(heap: values::Heap<'v>) -> anyhow::Result<Value<'v>> {
        let keys: Vec<serde_json::Value> = crate::settings::KEYS
            .iter()
            .map(|k| {
                serde_json::json!({
                    "name": k.name,
                    "kind": k.kind.name(),
                    "accepts": k.accepts(),
                    "repo_accepts": k.repo_accepts(),
                })
            })
            .collect();
        Ok(heap.alloc(serde_json::Value::Array(keys)))
    }
}

pub fn register_globals(globals: &mut GlobalsBuilder) {
    register_types(globals);
}
