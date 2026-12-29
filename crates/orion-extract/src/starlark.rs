//! `starlark_loads`: a Starlark file's `load` statements, read as
//! bazel-skylib's Gazelle plugin reads a `.bzl` file: buildtools'
//! `build.ParseBuild`, then `build.WalkOnce` over the file, which visits the
//! top-level statements alone, so a `load` nested in a block is not seen.
//!
//! The parser is `starlark-cst`, the formatter's port of buildtools' parser,
//! rather than the shared Starlark grammar (the exception `docs/orion/plan.md`
//! records), so a file parses, or fails to, as it does in buildtools.
//! Content that is not UTF-8 is decoded lossily first.
//!
//! The result, schema version 2, is a record:
//!
//! | field | value |
//! | --- | --- |
//! | `loads` | each top-level `load` in file order, a record with `module` (the loaded file's label as the string literal decodes), `symbols` (the names it loads from the module) and `names` (the names it binds here, in the same order; they differ where a symbol is aliased) |
//! | `error` | the parse error, or `""`; `loads` is then empty |

use std::sync::Arc;

use starlark_cst::Expr;

use crate::grammar::Source;
use crate::registry::{Kind, Run};
use crate::value::Value;

/// `generate.extract.starlark_loads`.
pub struct StarlarkLoads;

impl Kind for StarlarkLoads {
    fn id(&self) -> &'static str {
        "starlark_loads"
    }

    fn version(&self) -> u32 {
        2
    }

    fn arity(&self) -> usize {
        0
    }

    fn compile(&self, _args: &[String]) -> Result<Arc<dyn Run>, String> {
        Ok(Arc::new(StarlarkLoads))
    }
}

impl Run for StarlarkLoads {
    fn run(&self, source: &Source) -> Result<Value, String> {
        let text = String::from_utf8_lossy(source.content());
        let (loads, error) = match starlark_cst::parse("", &text) {
            Ok(file) => (file.stmts.iter().filter_map(load).collect(), String::new()),
            Err(e) => (Vec::new(), e.to_string()),
        };
        Ok(Value::record([
            ("loads", Value::List(loads)),
            ("error", Value::String(error)),
        ]))
    }
}

fn lossy(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// A top-level statement as a `loads` entry, when it is a `load`.
fn load(stmt: &Expr) -> Option<Value> {
    let Expr::Load(l) = stmt else { return None };
    Some(Value::record([
        ("module", Value::String(lossy(&l.module.value))),
        (
            "symbols",
            Value::strings(l.from.iter().map(|s| lossy(&s.name))),
        ),
        ("names", Value::strings(l.to.iter().map(|s| lossy(&s.name)))),
    ]))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(src: &str) -> Value {
        StarlarkLoads.run(&Source::new(src.as_bytes())).unwrap()
    }

    fn modules(v: &Value) -> Vec<String> {
        let Some(Value::List(loads)) = v.get("loads") else {
            panic!("{v:?}")
        };
        loads
            .iter()
            .map(|l| l.get("module").and_then(Value::as_str).unwrap().to_owned())
            .collect()
    }

    #[test]
    fn reads_top_level_loads_in_file_order() {
        let v = run(concat!(
            "\"\"\"Doc.\"\"\"\n",
            "load(\"//b:b.bzl\", \"x\", y = \"z\")\n",
            "load(':a.bzl', 'a')\n",
            "def f():\n",
            "    pass\n",
            "load(\"@r//:c.bzl\", \"c\")\n",
        ));
        assert_eq!(modules(&v), vec!["//b:b.bzl", ":a.bzl", "@r//:c.bzl"]);
        let Some(Value::List(loads)) = v.get("loads") else {
            unreachable!()
        };
        assert_eq!(loads[0].get("symbols"), Some(&Value::strings(["x", "z"])));
        assert_eq!(loads[0].get("names"), Some(&Value::strings(["x", "y"])));
        assert_eq!(v.get("error"), Some(&Value::String(String::new())));
    }

    #[test]
    fn keeps_repeated_modules_and_decodes_escapes() {
        let v = run(
            "load(\"//:a.bzl\", \"a\")\nload(\"//:a.bzl\", \"b\")\nload(\"//:\\x62.bzl\", \"c\")\n",
        );
        assert_eq!(modules(&v), vec!["//:a.bzl", "//:a.bzl", "//:b.bzl"]);
    }

    #[test]
    fn loads_below_the_top_level_are_not_read() {
        let v = run("if True:\n    load(\"//:a.bzl\", \"a\")\n");
        assert_eq!(modules(&v), Vec::<String>::new());
        assert_eq!(v.get("error"), Some(&Value::String(String::new())));
    }

    #[test]
    fn a_syntax_error_gives_no_loads_and_the_error() {
        let v = run("load(\"//:a.bzl\", \"a\")\ndef (:\n");
        assert_eq!(modules(&v), Vec::<String>::new());
        let error = v.get("error").and_then(Value::as_str).unwrap();
        assert!(!error.is_empty());
    }

    #[test]
    fn an_empty_file_has_no_loads() {
        assert_eq!(modules(&run("")), Vec::<String>::new());
    }

    /// Type syntax parses.
    #[test]
    fn type_annotations_parse() {
        let v = run("load(\"//:a.bzl\", \"a\")\nx: int = 1\n");
        assert_eq!(modules(&v), ["//:a.bzl"]);
        assert_eq!(v.get("error"), Some(&Value::String(String::new())));
    }
}
