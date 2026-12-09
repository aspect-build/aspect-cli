// Copyright 2023 Aspect Build Systems, Inc.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! `js_module`: what aspect-gazelle's JS language reads from a JavaScript or
//! TypeScript file, its oxc import extractor
//! (`language/js/crates/js-parser/src/lib.rs` at aspect-gazelle c554c647597c,
//! Apache 2.0; see `NOTICE`), lifted with its visitor unchanged.
//!
//! The file is parsed with oxc as the type its path names
//! (`SourceType::from_path`, TypeScript with JSX when the path names none),
//! so the result depends on the path's extension, which joins the cache key.
//! The visitor collects, in AST order:
//!
//! | field | value |
//! | --- | --- |
//! | `imports` | the sources of `import` and `export ... from` declarations, `require("x")` and `import("x")` calls with a string literal, `import x = require("x")`, `typeof import("x")`, and top-level `/// <reference path\|types="x" />` comments |
//! | `jsx_imports` | `src` and `poster` string attributes of `img`, `video`, `source`, `audio` and `track` elements |
//! | `url_imports` | the string literal of `new URL("x", import.meta.url)` |
//! | `modules` | the names of `declare module "x"` blocks |
//! | `errors` | the parser's diagnostics; oxc does not recover, so a file with errors may report no imports |
//!
//! Schema version 1. A panic in the parser is reported in `errors` with
//! empty lists, as aspect-gazelle reports it.

use std::sync::{Arc, OnceLock};

use oxc_allocator::Allocator;
use oxc_ast::ast::*;
use oxc_ast_visit::{Visit, walk};
use oxc_parser::Parser;
use oxc_span::{GetSpan, SourceType};
use regex::Regex;

use crate::grammar::Source;
use crate::registry::{Kind, Run};
use crate::value::Value;

/// `generate.extract.js_module`.
pub struct JsModule;

impl Kind for JsModule {
    fn id(&self) -> &'static str {
        "js_module"
    }

    fn version(&self) -> u32 {
        1
    }

    fn arity(&self) -> usize {
        0
    }

    fn compile(&self, _args: &[String]) -> Result<Arc<dyn Run>, String> {
        Ok(Arc::new(JsModule))
    }
}

impl Run for JsModule {
    fn run(&self, file: &Source) -> Result<Value, String> {
        let source = String::from_utf8_lossy(file.content()).into_owned();
        let path = file.path().to_owned();
        Ok(catch_parse(move || extract_imports(&path, &source)).to_value())
    }

    fn path_key(&self, path: &str) -> Option<String> {
        Some(format!("{:?}", source_type(path)))
    }
}

/// The references extracted from a source file, collected while walking the
/// AST, in traversal order.
#[derive(Default)]
struct ParseResult {
    imports: Vec<String>,
    jsx_imports: Vec<String>,
    url_imports: Vec<String>,
    modules: Vec<String>,
    errors: Vec<String>,
}

impl ParseResult {
    fn to_value(&self) -> Value {
        Value::record([
            ("imports", Value::strings(self.imports.iter().cloned())),
            (
                "jsx_imports",
                Value::strings(self.jsx_imports.iter().cloned()),
            ),
            (
                "url_imports",
                Value::strings(self.url_imports.iter().cloned()),
            ),
            ("modules", Value::strings(self.modules.iter().cloned())),
            ("errors", Value::strings(self.errors.iter().cloned())),
        ])
    }
}

fn is_asset_tag(name: &str) -> bool {
    matches!(name, "img" | "video" | "source" | "audio" | "track")
}

/// The string literal of an argument, if it is a plain string literal.
fn arg_string<'a, 'b>(arg: &'b Argument<'a>) -> Option<&'b StringLiteral<'a>> {
    match arg.as_expression()? {
        Expression::StringLiteral(s) => Some(s),
        _ => None,
    }
}

fn expr_string<'a, 'b>(expr: &'b Expression<'a>) -> Option<&'b StringLiteral<'a>> {
    match expr {
        Expression::StringLiteral(s) => Some(s),
        _ => None,
    }
}

/// Whether an argument is `import.meta.url`.
fn is_import_meta_url(arg: &Argument) -> bool {
    match arg.as_expression() {
        Some(Expression::StaticMemberExpression(m)) => {
            m.property.name.as_str() == "url" && matches!(m.object, Expression::ImportMeta(_))
        }
        _ => false,
    }
}

impl<'a> Visit<'a> for ParseResult {
    fn visit_import_declaration(&mut self, it: &ImportDeclaration<'a>) {
        self.imports.push(it.source.value.as_str().to_string());
        walk::walk_import_declaration(self, it);
    }

    fn visit_export_from_declaration(&mut self, it: &ExportFromDeclaration<'a>) {
        self.imports.push(it.source.value.as_str().to_string());
        walk::walk_export_from_declaration(self, it);
    }

    fn visit_export_all_declaration(&mut self, it: &ExportAllDeclaration<'a>) {
        self.imports.push(it.source.value.as_str().to_string());
        walk::walk_export_all_declaration(self, it);
    }

    fn visit_call_expression(&mut self, it: &CallExpression<'a>) {
        if let Expression::Identifier(id) = &it.callee
            && id.name.as_str() == "require"
            && let Some(s) = it.arguments.first().and_then(arg_string)
        {
            self.imports.push(s.value.as_str().to_string());
        }
        walk::walk_call_expression(self, it);
    }

    fn visit_import_expression(&mut self, it: &ImportExpression<'a>) {
        if let Some(s) = expr_string(&it.source) {
            self.imports.push(s.value.as_str().to_string());
        }
        walk::walk_import_expression(self, it);
    }

    fn visit_ts_import_equals_declaration(&mut self, it: &TSImportEqualsDeclaration<'a>) {
        if let TSModuleReference::ExternalModuleReference(ext) = &it.module_reference {
            self.imports.push(ext.expression.value.as_str().to_string());
        }
        walk::walk_ts_import_equals_declaration(self, it);
    }

    fn visit_ts_import_type(&mut self, it: &TSImportType<'a>) {
        self.imports.push(it.source.value.as_str().to_string());
        walk::walk_ts_import_type(self, it);
    }

    fn visit_new_expression(&mut self, it: &NewExpression<'a>) {
        if let Expression::Identifier(id) = &it.callee
            && id.name.as_str() == "URL"
            && it.arguments.len() >= 2
            && let Some(s) = arg_string(&it.arguments[0])
            && is_import_meta_url(&it.arguments[1])
        {
            self.url_imports.push(s.value.as_str().to_string());
        }
        walk::walk_new_expression(self, it);
    }

    fn visit_ts_external_module_declaration(&mut self, it: &TSExternalModuleDeclaration<'a>) {
        self.modules.push(it.id.value.as_str().to_string());
        walk::walk_ts_external_module_declaration(self, it);
    }

    fn visit_jsx_opening_element(&mut self, it: &JSXOpeningElement<'a>) {
        if let JSXElementName::Identifier(tag) = &it.name
            && is_asset_tag(tag.name.as_str())
        {
            for item in &it.attributes {
                if let JSXAttributeItem::Attribute(attr) = item
                    && let JSXAttributeName::Identifier(name) = &attr.name
                    && matches!(name.name.as_str(), "src" | "poster")
                    && let Some(JSXAttributeValue::StringLiteral(s)) = &attr.value
                {
                    self.jsx_imports.push(s.value.as_str().to_string());
                }
            }
        }
        walk::walk_jsx_opening_element(self, it);
    }
}

/// The module a `/// <reference path|types="..." />` comment references;
/// `lib` references create no dependency and are left out.
fn triple_slash_lib(comment_text: &str) -> Option<String> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(r#"^///\s*<reference\s+(?:path|types)\s*=\s*"([^"]+)""#)
            .expect("the reference pattern compiles")
    });
    re.captures(comment_text).map(|caps| caps[1].to_string())
}

/// The oxc source type of a file at `path`.
fn source_type(path: &str) -> SourceType {
    SourceType::from_path(path)
        .unwrap_or_else(|_| SourceType::default().with_typescript(true).with_jsx(true))
}

fn extract_imports(path: &str, source: &str) -> ParseResult {
    let allocator = Allocator::default();
    let ret = Parser::new(&allocator, source, source_type(path)).parse();

    let mut result = ParseResult::default();
    result.visit_program(&ret.program);

    // Only top-level comments count: one inside a statement's span is nested.
    let top_spans: Vec<(u32, u32)> = ret
        .program
        .body
        .iter()
        .map(|stmt| {
            let span = stmt.span();
            (span.start, span.end)
        })
        .collect();
    for comment in &ret.program.comments {
        let start = comment.span.start;
        if top_spans.iter().any(|(lo, hi)| start >= *lo && start < *hi) {
            continue;
        }
        if let Some(lib) = triple_slash_lib(comment.span.source_text(source)) {
            result.imports.push(lib);
        }
    }

    result.errors = ret
        .diagnostics
        .errors()
        .map(|d| d.message.to_string())
        .collect();
    result
}

/// Runs `parse`, turning a panic into an empty result that reports it.
fn catch_parse(parse: impl FnOnce() -> ParseResult + std::panic::UnwindSafe) -> ParseResult {
    std::panic::catch_unwind(parse).unwrap_or_else(|_| ParseResult {
        errors: vec!["internal error: the js parser panicked".to_string()],
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn imports(path: &str, src: &str) -> Vec<String> {
        extract_imports(path, src).imports
    }

    #[test]
    fn import_forms() {
        assert_eq!(
            imports("a.ts", "import x from 'date-fns';"),
            vec!["date-fns"]
        );
        assert_eq!(imports("a.ts", "const x = require('foo');"), vec!["foo"]);
        assert_eq!(imports("a.ts", "const x = import('foo');"), vec!["foo"]);
        assert_eq!(
            imports("a.ts", "import a = require(\"date-fns\");"),
            vec!["date-fns"]
        );
        assert_eq!(imports("a.ts", "export {x} from 'foo';"), vec!["foo"]);
        assert_eq!(imports("a.ts", "export * from 'bar';"), vec!["bar"]);
        let src = "namespace N {\n  import a = require(\"date-fns\");\n  export const x = a;\n}\n";
        assert_eq!(imports("a.ts", src), vec!["date-fns"]);
    }

    #[test]
    fn type_import_forms() {
        let src = r#"
            function x<T>(a: typeof import('jquery')): T { return a as T; }
            export const F: typeof import('@aspect-test/a') = null as any
            const g = (null as any) as typeof import('@aspect-test/c')
            export type * as Foo from '@aspect-test/f'
            import type * as Bar from '@aspect-test/g'
        "#;
        assert_eq!(
            imports("a.ts", src),
            vec![
                "jquery",
                "@aspect-test/a",
                "@aspect-test/c",
                "@aspect-test/f",
                "@aspect-test/g"
            ]
        );
    }

    #[test]
    fn triple_slash_references_at_top_level_only() {
        let src = "/// <reference types=\"node\" />\nfunction f() {\n/// <reference types=\"jest\" />\n}\n";
        assert_eq!(imports("a.ts", src), vec!["node"]);
    }

    #[test]
    fn modules_urls_and_jsx_assets() {
        let e = extract_imports("a.d.ts", "declare module 'foo' { export const x: number; }");
        assert_eq!(e.modules, vec!["foo"]);
        let e = extract_imports("a.ts", "new URL('./x.png', import.meta.url);");
        assert_eq!(e.url_imports, vec!["./x.png"]);
        let e = extract_imports("a.tsx", "const x = <img src=\"./logo.png\" />;");
        assert_eq!(e.jsx_imports, vec!["./logo.png"]);
    }

    #[test]
    fn syntax_errors_are_reported() {
        let src = "import React from \"react\";\nexport const a = () => (<></>)\n})\n";
        let e = extract_imports("a.tsx", src);
        assert!(e.imports.is_empty());
        assert!(!e.errors.is_empty());
        assert!(
            extract_imports("a.ts", "import x from 'foo';")
                .errors
                .is_empty()
        );
    }

    #[test]
    fn the_cache_key_follows_the_source_type() {
        assert_eq!(JsModule.path_key("a/b.ts"), JsModule.path_key("c.ts"));
        assert_ne!(JsModule.path_key("a.ts"), JsModule.path_key("a.tsx"));
        assert_ne!(JsModule.path_key("a.ts"), JsModule.path_key("a.d.ts"));
    }

    #[test]
    fn panics_are_reported_as_errors() {
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(|_| {}));
        let e = catch_parse(|| panic!("boom"));
        std::panic::set_hook(prev);
        assert!(e.imports.is_empty());
        assert_eq!(e.errors, vec!["internal error: the js parser panicked"]);
    }
}
