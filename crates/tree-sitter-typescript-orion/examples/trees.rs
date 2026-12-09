//! Prints a fingerprint of the tree of every file named on stdin, one line
//! per file: its path, its node count, whether it has an error, and a hash
//! of every node in pre-order (kind, field name, named, missing, byte
//! range), or with `--full` the nodes themselves. `.tsx` files parse with
//! the TSX grammar, others with TypeScript. `check.sh` builds it against
//! this crate (patched and unpatched) and against the released
//! tree-sitter-typescript, and compares the outputs.

use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::{BufRead, Write};

use tree_sitter_typescript_orion::{LANGUAGE_TSX, LANGUAGE_TYPESCRIPT};

fn main() {
    let full = std::env::args().any(|a| a == "--full");
    let mut ts = tree_sitter::Parser::new();
    ts.set_language(&LANGUAGE_TYPESCRIPT.into()).unwrap();
    let mut tsx = tree_sitter::Parser::new();
    tsx.set_language(&LANGUAGE_TSX.into()).unwrap();
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    for path in std::io::stdin().lock().lines() {
        let path = path.unwrap();
        let Ok(src) = std::fs::read(&path) else {
            continue;
        };
        let parser = if path.ends_with(".tsx") {
            &mut tsx
        } else {
            &mut ts
        };
        let tree = parser.parse(&src, None).unwrap();
        let mut c = tree.walk();
        let (mut count, mut h, mut nodes) = (0usize, DefaultHasher::new(), String::new());
        loop {
            let n = c.node();
            let node = (
                n.kind(),
                c.field_name(),
                n.is_named(),
                n.is_missing(),
                n.start_byte(),
                n.end_byte(),
            );
            node.hash(&mut h);
            if full {
                nodes.push_str(&format!("\n  {node:?}"));
            }
            count += 1;
            if c.goto_first_child() {
                continue;
            }
            while !c.goto_next_sibling() {
                if !c.goto_parent() {
                    break;
                }
            }
            if c.node() == tree.root_node() {
                break;
            }
        }
        writeln!(
            out,
            "{path}\t{count}\t{}\t{:016x}{nodes}",
            tree.root_node().has_error(),
            h.finish()
        )
        .unwrap();
    }
}
