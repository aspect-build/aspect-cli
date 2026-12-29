//! The dialect and base globals of AXL files.
//!
//! AXL is one language with several evaluation contexts: task files and
//! `config.axl` (axl-runtime), `MODULE.aspect` files, the languages
//! `aspect generate` runs (orion-axl), and formatting profiles
//! (bazel-starlark-profile). Each takes [`dialect`] and [`globals`] from here
//! and adds what its context offers on top: task files and `config.axl` the
//! task runtime's globals, `MODULE.aspect` its dependency and `use_*`
//! declarations, the generate engine its `fail` with failure codes. The AXL
//! test runner evaluates with the task files' dialect and globals, and the API
//! docs are generated from those globals. The launcher's `version.axl` parser
//! and the language server's parser use dialects of their own. What is here is
//! pure: nothing in it reaches outside the evaluation.

use starlark::environment::{GlobalsBuilder, LibraryExtension};
use starlark::starlark_module;
use starlark::syntax::{Dialect, DialectTypes};
use starlark::values::{Heap, Value};

/// The Starlark dialect of AXL files. `MODULE.aspect` starts from it and
/// turns off `def`, `lambda` and `load`.
pub fn dialect() -> Dialect {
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

/// The base globals of AXL files: the Starlark standard library with the
/// value types (`record`, `enum`, `struct`, `namespace`, `set`, typing), the
/// debugging and printing helpers, and AXL's `json`, which adds `try_decode`
/// and `encode(indent = ...)` to the stdlib's.
pub fn globals() -> GlobalsBuilder {
    let mut globals = GlobalsBuilder::extended_by(&[
        LibraryExtension::Breakpoint,
        LibraryExtension::CallStack,
        LibraryExtension::Debug,
        LibraryExtension::EnumType,
        LibraryExtension::Filter,
        // `LibraryExtension::Json` is left out: `register_json` replaces it.
        LibraryExtension::Map,
        LibraryExtension::NamespaceType,
        LibraryExtension::Partial,
        LibraryExtension::Pprint,
        LibraryExtension::Prepr,
        LibraryExtension::Print,
        LibraryExtension::Pstr,
        LibraryExtension::RecordType,
        LibraryExtension::SetType,
        LibraryExtension::StructType,
        LibraryExtension::Typing,
    ]);
    register_json(&mut globals);
    globals
}

/// Registers the `json` namespace with `encode`, `decode`, and the
/// fallible `try_decode`, in place of `LibraryExtension::Json` from the
/// Starlark stdlib (a second `globals.namespace("json", ...)` would replace
/// that namespace, not merge with it).
///
/// `try_decode` is the reason this exists: Starlark has no try/except,
/// so a normal `json.decode` failure crashes the entire evaluation. Any I/O
/// boundary that decodes an untrusted body (HTTP response, subprocess
/// output, file content from a flaky source) should use `try_decode`
/// and check the result rather than letting a malformed input bring
/// down the whole evaluation.
fn register_json(globals: &mut GlobalsBuilder) {
    #[starlark_module]
    fn json_members(globals: &mut GlobalsBuilder) {
        /// Encode a value to a JSON string. Mirrors the Starlark stdlib's
        /// `json.encode`, with an additional optional `indent` parameter:
        /// pass a non-negative integer to pretty-print the output with
        /// that many spaces of indentation per nesting level (newlines
        /// inserted between elements). Omitting `indent` produces the
        /// stdlib's compact single-line form.
        fn encode(
            #[starlark(require = pos)] x: Value,
            #[starlark(require = named)] indent: Option<u32>,
        ) -> anyhow::Result<String> {
            let Some(width) = indent else {
                return x.to_json();
            };
            let value = x.to_json_value()?;
            let spaces = vec![b' '; width as usize];
            let mut buf = Vec::new();
            let formatter = serde_json::ser::PrettyFormatter::with_indent(&spaces);
            let mut ser = serde_json::Serializer::with_formatter(&mut buf, formatter);
            serde::Serialize::serialize(&value, &mut ser)?;
            Ok(String::from_utf8(buf)?)
        }

        /// Decode a JSON string. Raises on parse failure. Mirrors the
        /// Starlark stdlib's `json.decode`. Use `try_decode` instead at
        /// I/O boundaries where a malformed input would otherwise crash
        /// the caller.
        fn decode<'v>(
            #[starlark(require = pos)] x: &str,
            heap: Heap<'v>,
        ) -> anyhow::Result<Value<'v>> {
            Ok(heap.alloc(serde_json::from_str::<serde_json::Value>(x)?))
        }

        /// Decode a JSON string. Returns `default` (None by default) on
        /// parse failure instead of raising. Distinguishing "parse
        /// failed" from "valid `null` parse": both produce None unless
        /// the caller passes a sentinel `default`.
        ///
        /// # Examples
        ///
        /// ```python
        /// json.try_decode('{"a": 1}')        # {"a": 1}
        /// json.try_decode("not json")        # None
        /// json.try_decode("not json", {})    # {}
        /// json.try_decode("null")            # None  (valid parse)
        /// json.try_decode("null", "MISS")    # None  (still valid; not the sentinel)
        /// ```
        fn try_decode<'v>(
            #[starlark(require = pos)] x: &str,
            #[starlark(require = pos)] default: Option<Value<'v>>,
            heap: Heap<'v>,
        ) -> anyhow::Result<Value<'v>> {
            match serde_json::from_str::<serde_json::Value>(x) {
                Ok(v) => Ok(heap.alloc(v)),
                Err(_) => Ok(default.unwrap_or_else(Value::new_none)),
            }
        }
    }
    globals.namespace("json", json_members);
}

#[cfg(test)]
mod tests {
    use starlark::environment::Module;
    use starlark::eval::Evaluator;
    use starlark::syntax::AstModule;

    /// What `expr` evaluates to with the base globals, as its repr.
    fn eval(expr: &str) -> String {
        let ast = AstModule::parse("t.axl", expr.to_owned(), &super::dialect()).unwrap();
        let globals = super::globals().build();
        Module::with_temp_heap(|module| {
            let mut eval = Evaluator::new(&module);
            eval.eval_module(ast, &globals)
                .map(|v| v.to_repr())
                .map_err(|e| e.to_string())
        })
        .unwrap()
    }

    #[test]
    fn json_decodes_in_document_order_and_try_decode_falls_back() {
        assert_eq!(
            eval(r#"json.decode('{"b": 1, "a": 2}')"#),
            r#"{"b": 1, "a": 2}"#
        );
        assert_eq!(eval(r#"json.try_decode("not json", {})"#), "{}");
        assert_eq!(eval(r#"json.try_decode("not json")"#), "None");
        assert_eq!(eval(r#"json.try_decode("null", "MISS")"#), "None");
        assert_eq!(
            eval(r#"json.encode({"a": [1]}, indent = 2)"#),
            r#""{\n  \"a\": [\n    1\n  ]\n}""#
        );
    }

    #[test]
    fn the_value_types_and_printing_helpers_are_globals() {
        assert_eq!(
            eval(
                "[type(f) for f in [record, enum, struct, namespace, set, pprint, prepr, pstr, debug, call_stack, breakpoint]]"
            ),
            r#"["function", "function", "function", "function", "function", "function", "function", "function", "function", "function", "function"]"#
        );
    }
}
