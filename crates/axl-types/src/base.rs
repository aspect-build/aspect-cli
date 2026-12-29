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
/// and `encode(indent = ...)` to the stdlib's and raises where the stdlib's
/// `decode` crashes.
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

        /// Decode a JSON string. Raises on parse failure, and on a
        /// number that is neither an integer nor in a float's range, such
        /// as `1e400`, which crashes the Starlark stdlib's `json.decode`.
        /// Use `try_decode` instead at I/O boundaries where a malformed
        /// input would otherwise crash the caller.
        fn decode<'v>(
            #[starlark(require = pos)] x: &str,
            heap: Heap<'v>,
        ) -> anyhow::Result<Value<'v>> {
            Ok(heap.alloc(parse(x)?))
        }

        /// Decode a JSON string. Returns `default` (None by default)
        /// instead of raising where `decode` raises. Distinguishing "parse
        /// failed" from "valid `null` parse": both produce None unless
        /// the caller passes a sentinel `default`.
        ///
        /// # Examples
        ///
        /// ```python
        /// json.try_decode('{"a": 1}')        # {"a": 1}
        /// json.try_decode("not json")        # None
        /// json.try_decode("not json", {})    # {}
        /// json.try_decode("1e400", {})       # {}  (too large for a float)
        /// json.try_decode("null")            # None  (valid parse)
        /// json.try_decode("null", "MISS")    # None  (still valid; not the sentinel)
        /// ```
        fn try_decode<'v>(
            #[starlark(require = pos)] x: &str,
            #[starlark(require = pos)] default: Option<Value<'v>>,
            heap: Heap<'v>,
        ) -> anyhow::Result<Value<'v>> {
            match parse(x) {
                Ok(v) => Ok(heap.alloc(v)),
                Err(_) => Ok(default.unwrap_or_else(Value::new_none)),
            }
        }
    }
    globals.namespace("json", json_members);
}

/// Parses `x` as JSON for `json.decode` and `json.try_decode`, refusing a
/// document [`check_json_numbers`] refuses.
fn parse(x: &str) -> anyhow::Result<serde_json::Value> {
    let value = serde_json::from_str(x)?;
    check_json_numbers(&value).map_err(anyhow::Error::msg)?;
    Ok(value)
}

/// Whether a Starlark heap can hold every number in `value`; else why not,
/// naming the first that it cannot. Allocating such a value panics, so a
/// `serde_json::Value` read from outside the program is checked before it
/// reaches a heap.
///
/// Starlark converts a JSON number to an int if it fits in 64 bits, else to
/// a float if it is finite as an `f64`, else to a big int if its text is an
/// integer. What is left is a number with a fraction or an exponent beyond
/// the range of an `f64`, such as `1e400` or `-1e309`.
pub fn check_json_numbers(value: &serde_json::Value) -> Result<(), String> {
    match unrepresentable_number(value) {
        None => Ok(()),
        Some(n) => {
            let text = n.as_str();
            let shown = match text.get(..SHOWN_NUMBER_LEN) {
                Some(start) if start.len() < text.len() => format!("{start}..."),
                _ => text.to_owned(),
            };
            Err(format!("JSON number {shown} is too large for a float"))
        }
    }
}

/// `value` with every number [`check_json_numbers`] refuses written as its
/// text, a JSON string (`1e400` as `"1e400"`), so a Starlark heap can hold
/// it. For showing a document read from outside the program whose readers
/// have already judged it as it is.
pub fn unrepresentable_numbers_as_text(value: serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::Number(n) if unrepresentable(&n) => {
            serde_json::Value::String(n.as_str().to_owned())
        }
        serde_json::Value::Array(items) => items
            .into_iter()
            .map(unrepresentable_numbers_as_text)
            .collect(),
        serde_json::Value::Object(fields) => fields
            .into_iter()
            .map(|(k, v)| (k, unrepresentable_numbers_as_text(v)))
            .collect(),
        other => other,
    }
}

/// How many characters of a number's text [`check_json_numbers`] shows.
const SHOWN_NUMBER_LEN: usize = 32;

/// The first number in `value` that [`check_json_numbers`] refuses.
fn unrepresentable_number(value: &serde_json::Value) -> Option<&serde_json::Number> {
    match value {
        serde_json::Value::Number(n) => unrepresentable(n).then_some(n),
        serde_json::Value::Array(items) => items.iter().find_map(unrepresentable_number),
        serde_json::Value::Object(fields) => fields.values().find_map(unrepresentable_number),
        _ => None,
    }
}

/// Whether a Starlark heap cannot hold `n` ([`check_json_numbers`]).
fn unrepresentable(n: &serde_json::Number) -> bool {
    n.as_str().contains(['.', 'e', 'E']) && n.as_f64().is_none()
}

#[cfg(test)]
mod tests {
    use starlark::environment::Module;
    use starlark::eval::Evaluator;
    use starlark::syntax::AstModule;

    /// What `expr` evaluates to with the base globals, as its repr, or the
    /// error it raises.
    fn try_eval(expr: &str) -> Result<String, String> {
        let ast = AstModule::parse("t.axl", expr.to_owned(), &super::dialect()).unwrap();
        let globals = super::globals().build();
        Module::with_temp_heap(|module| {
            let mut eval = Evaluator::new(&module);
            eval.eval_module(ast, &globals)
                .map(|v| v.to_repr())
                .map_err(|e| e.to_string())
        })
    }

    /// What `expr` evaluates to with the base globals, as its repr.
    fn eval(expr: &str) -> String {
        try_eval(expr).unwrap()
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

    /// Documents holding a number that is not an integer and is out of a
    /// float's range, at the top level and nested.
    const OUT_OF_RANGE: [(&str, &str); 4] = [
        ("1e400", "1e400"),
        (r#"{"a": {"b": 1E400}}"#, "1E400"),
        ("[1, -1e309]", "-1e309"),
        ("[2.5e400]", "2.5e400"),
    ];

    #[test]
    fn json_decode_raises_on_a_number_too_large_for_a_float() {
        for (doc, number) in OUT_OF_RANGE {
            let err = try_eval(&format!("json.decode({doc:?})")).unwrap_err();
            assert!(
                err.contains(&format!("JSON number {number} is too large for a float")),
                "{doc}: {err}"
            );
        }
    }

    #[test]
    fn json_decode_shows_the_start_of_a_long_number() {
        let digits = "1".repeat(100);
        let err = try_eval(&format!("json.decode('{digits}e400')")).unwrap_err();
        assert!(
            err.contains(&format!("JSON number {}... is too large", &digits[..32])),
            "{err}"
        );
    }

    #[test]
    fn json_try_decode_falls_back_on_a_number_too_large_for_a_float() {
        for (doc, _) in OUT_OF_RANGE {
            assert_eq!(
                eval(&format!("json.try_decode({doc:?}, 'MISS')")),
                r#""MISS""#
            );
            assert_eq!(eval(&format!("json.try_decode({doc:?})")), "None");
        }
    }

    #[test]
    fn json_decodes_every_number_starlark_can_hold() {
        let huge_int = format!("1{}", "0".repeat(400));
        for (doc, repr) in [
            ("1.5", "1.5"),
            ("-0.0", "-0.0"),
            ("1e308", "1e+308"),
            ("1e-400", "0.0"),
            ("18446744073709551615", "18446744073709551615"),
            ("-9223372036854775808", "-9223372036854775808"),
            ("123456789012345678901234567890", "1.234568e+29"),
            (huge_int.as_str(), huge_int.as_str()),
        ] {
            assert_eq!(eval(&format!("json.decode({doc:?})")), repr, "{doc}");
            assert_eq!(
                eval(&format!("json.try_decode({doc:?}, 'MISS')")),
                repr,
                "{doc}"
            );
        }
    }

    #[test]
    fn unrepresentable_numbers_are_written_as_their_text() {
        let doc: serde_json::Value = serde_json::from_str(
            r#"{"a": 1e400, "b": [1, -1E309, 2.5, "x"], "c": {"d": 18446744073709551615}}"#,
        )
        .unwrap();
        let shown = super::unrepresentable_numbers_as_text(doc);
        assert_eq!(super::check_json_numbers(&shown), Ok(()));
        assert_eq!(
            shown.to_string(),
            r#"{"a":"1e400","b":[1,"-1E309",2.5,"x"],"c":{"d":18446744073709551615}}"#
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
