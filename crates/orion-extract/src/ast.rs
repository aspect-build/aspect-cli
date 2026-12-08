//! `ast(grammar, query)`: a tree-sitter query over a file parsed with one of
//! the shared grammars ([`crate::grammar`]), the tree shared with every
//! other extraction of the file.
//!
//! The result, schema version 1, is every match of the query in order, each a
//! record with `pattern` (the index of the query pattern that matched) and
//! `captures`, a dict from capture name to the nodes captured under it, in
//! order. A node is a record with `kind` (its node type), `text`, and `line`,
//! `column`, `end_line` and `end_column` (1-based; columns count bytes).
//! The query's text predicates (`#eq?`, `#match?`, `#any-of?` and their
//! negations) filter matches; other predicates are ignored.

use std::sync::Arc;

use streaming_iterator::StreamingIterator;
use tree_sitter::{Node, Query, QueryCursor};

use crate::grammar::{self, Grammar, Source};
use crate::registry::{Kind, Run};
use crate::value::Value;

/// `generate.extract.ast`.
pub struct AstKind;

struct AstRun {
    grammar: &'static Grammar,
    query: Query,
}

impl Kind for AstKind {
    fn id(&self) -> &'static str {
        "ast"
    }

    fn version(&self) -> u32 {
        1
    }

    fn arity(&self) -> usize {
        2
    }

    fn compile(&self, args: &[String]) -> Result<Arc<dyn Run>, String> {
        let grammar = grammar::require(&args[0])?;
        let query = Query::new(&grammar.language(), &args[1]).map_err(|e| format!("query: {e}"))?;
        Ok(Arc::new(AstRun { grammar, query }))
    }

    fn key_extra(&self, args: &[String]) -> String {
        grammar::get(&args[0]).map_or(String::new(), |g| g.version.to_owned())
    }
}

/// `node` as a record, its text taken from `content`.
pub fn node_value(node: Node, content: &[u8]) -> Value {
    let (start, end) = (node.start_position(), node.end_position());
    let text = String::from_utf8_lossy(&content[node.byte_range()]).into_owned();
    Value::record([
        ("kind", Value::String(node.kind().to_owned())),
        ("text", Value::String(text)),
        ("line", Value::Int(start.row as i64 + 1)),
        ("column", Value::Int(start.column as i64 + 1)),
        ("end_line", Value::Int(end.row as i64 + 1)),
        ("end_column", Value::Int(end.column as i64 + 1)),
    ])
}

impl Run for AstRun {
    fn run(&self, source: &Source) -> Result<Value, String> {
        let tree = source.tree(self.grammar)?;
        let content = source.content();
        let names = self.query.capture_names();
        let mut cursor = QueryCursor::new();
        let mut matches = cursor.matches(&self.query, tree.root_node(), content);
        let mut out = Vec::new();
        while let Some(m) = matches.next() {
            let mut captures: Vec<(String, Value)> = Vec::new();
            for c in m.captures {
                let name = names[c.index as usize];
                let node = node_value(c.node, content);
                match captures.iter_mut().find(|(n, _)| n == name) {
                    Some((_, Value::List(nodes))) => nodes.push(node),
                    _ => captures.push((name.to_owned(), Value::List(vec![node]))),
                }
            }
            out.push(Value::record([
                ("pattern", Value::Int(m.pattern_index as i64)),
                ("captures", Value::Map(captures)),
            ]));
        }
        Ok(Value::List(out))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(grammar: &str, query: &str, src: &str) -> Value {
        AstKind
            .compile(&[grammar.to_owned(), query.to_owned()])
            .unwrap()
            .run(&Source::new(src.as_bytes()))
            .unwrap()
    }

    #[test]
    fn returns_each_match_with_its_captures() {
        let got = run(
            "go",
            r#"(import_spec path: (interpreted_string_literal) @path)"#,
            "package a\n\nimport (\n\t\"fmt\"\n\tx \"os\"\n)\n",
        );
        let Value::List(ms) = got else { panic!() };
        assert_eq!(ms.len(), 2);
        let Some(Value::Map(caps)) = ms[1].get("captures") else {
            panic!()
        };
        let Value::List(nodes) = &caps[0].1 else {
            panic!()
        };
        assert_eq!(caps[0].0, "path");
        assert_eq!(nodes[0].get("text").unwrap().as_str(), Some("\"os\""));
        assert_eq!(
            nodes[0].get("kind").unwrap().as_str(),
            Some("interpreted_string_literal")
        );
        assert_eq!(nodes[0].get("line"), Some(&Value::Int(5)));
        assert_eq!(nodes[0].get("column"), Some(&Value::Int(4)));
    }

    #[test]
    fn text_predicates_filter_matches() {
        let got = run(
            "python",
            r#"((import_statement name: (dotted_name) @m) (#eq? @m "os"))"#,
            "import os\nimport sys\n",
        );
        let Value::List(ms) = got else { panic!() };
        assert_eq!(ms.len(), 1);
    }

    #[test]
    fn typescript_queries_see_the_patched_constructs() {
        let texts = |grammar: &str, src: &str| -> Vec<String> {
            let Value::List(ms) = run(
                grammar,
                r#"[(export_statement source: (string) @s) (call_expression function: (import) arguments: (arguments (string) @s))]"#,
                src,
            ) else {
                panic!()
            };
            ms.iter()
                .map(|m| {
                    let Some(Value::Map(caps)) = m.get("captures") else {
                        panic!()
                    };
                    let Value::List(nodes) = &caps[0].1 else {
                        panic!()
                    };
                    nodes[0].get("text").unwrap().as_str().unwrap().to_owned()
                })
                .collect()
        };
        for grammar in ["typescript", "tsx"] {
            let src = "export type * from 'a'\nexport type * as B from 'b'\nx<typeof import('c')>()\nx<import('d').T>()\n";
            assert_eq!(
                texts(grammar, src),
                vec!["'a'", "'b'", "'c'", "'d'"],
                "{grammar}"
            );
        }
    }

    #[test]
    fn bad_grammars_and_queries_are_refused() {
        let err = |args: [&str; 2]| AstKind.compile(&args.map(str::to_owned)).err().unwrap();
        assert!(err(["cobol", "(x)"]).contains("no grammar"));
        assert!(err(["go", "(not_a_node)"]).starts_with("query:"));
    }

    #[test]
    fn extractions_of_a_file_share_its_parse() {
        let source = Source::new(b"package a\nimport \"x\"\n");
        let a = AstKind
            .compile(&["go".into(), "(package_clause) @p".into()])
            .unwrap();
        let b = AstKind
            .compile(&["go".into(), "(import_spec) @i".into()])
            .unwrap();
        a.run(&source).unwrap();
        b.run(&source).unwrap();
        assert_eq!(source.parses(), 1);
    }

    #[test]
    fn keys_follow_the_grammar_version() {
        assert_eq!(AstKind.key_extra(&["go".into(), "(x)".into()]), "0.25.0");
    }
}
