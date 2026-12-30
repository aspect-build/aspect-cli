//! The fuzzer's mutations: random edits to a repository that exercise what the
//! generators read, drawn from a step's [`Rng`] so a step replays exactly.
//!
//! A step is one to `max_ops` [`Op`]s, each picked by weight from
//! [`OP_KINDS`] among those that apply to the repository and the tree as the
//! earlier ops left it:
//!
//! - source files of the languages the invocation enables: add one (with
//!   imports drawn from the repository's own, the standard library, its own
//!   packages and names that resolve nowhere), remove one, rename or move one
//!   (often to a test or platform name), add or remove an import line, or write
//!   one that does not parse;
//! - packages: add a directory of sources, nested or not, with or without an
//!   empty BUILD file; split a package with an empty BUILD file; delete a BUILD
//!   file, directives and all;
//! - directives: add a `# gazelle:` directive (or for aspect-gazelle, which
//!   reads both, an `# aspect:` one) of the core or of an enabled language,
//!   with a plausible or an invalid value, or remove one; rules_python's
//!   `python_resolve_pytest_plugins` only where Gazelle v2 is the reference,
//!   as aspect-gazelle's prebuilt bundles a rules_python that predates it;
//! - BUILD file edits: tier 2's blanking of generated attributes and removal of
//!   generated rules, `# keep` on a rule, attribute or list entry, a
//!   hand-written rule (a `filegroup`, a rule of a generated kind, a `genrule`
//!   whose output looks like a source, a macro), an extra or removed list entry;
//! - `.bazelignore` and `.gitignore` entries;
//! - where aspect-gazelle is the reference with JS enabled, the shapes its
//!   JS language reads when it merges a target into an existing rule
//!   ([`js`]);
//! - where aspect-gazelle is the reference, a partial run: lazy indexing, no
//!   recursion, on one directory, as arguments appended to the invocation.
//!
//! New file and directory names are sometimes edge cases: non-ASCII, spaces
//! and punctuation, names generators treat specially (`testdata`, `vendor`,
//! `internal`, `node_modules`, `__tests__`), hidden and underscore names.
//! Names never clash with an existing entry on a case-insensitive file system.
//!
//! Each op records its edits as whole file contents, with what each path it
//! edits held before it, and the arguments it appends to the invocation. Any subset of a step's ops applies in order (what the
//! minimiser needs): an op applies only where every path it edits holds what
//! it held when the op was generated, so an op that builds on a dropped op's
//! file (an import added to a file another op created) is dropped with it,
//! and an op is never credited with content another op made.

use std::collections::BTreeSet;

use serde::Serialize;

mod js;

use super::rng::Rng;
use super::view::{Lang, Source, View, base, dir, go_package, is_build_name, join};
use crate::tier2::kinds::KindInfo;
use crate::tier2::mutate::{self, BuildFile, Context, RuleRef};

/// One mutation: a label naming its kind (and language or directive), its
/// edits, each a path and its new content or `None` for a deletion, and the
/// arguments it appends to the repository's invocation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Op {
    pub label: String,
    pub edits: Vec<(String, Option<String>)>,
    /// Each path the op edits, once, with the content it held before the op,
    /// `None` when it did not exist or could not be read as text.
    pub bases: Vec<(String, Option<String>)>,
    /// Arguments appended to the invocation, such as a partial run's; a later
    /// op's replace an earlier one's.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
}

/// What applying a subset of a step's ops gives.
#[derive(Debug, Default)]
pub struct Applied {
    /// The tree's changes against the checkout.
    pub changes: std::collections::BTreeMap<String, Option<String>>,
    /// The arguments the last applied op with any appends to the invocation.
    pub args: Vec<String>,
    /// Whether each op applied.
    pub applied: Vec<bool>,
}

/// The op kinds and their weights.
pub const OP_KINDS: &[(&str, u32)] = &[
    ("add-file", 24),
    ("edit-imports", 18),
    ("remove-file", 5),
    ("rename-file", 6),
    ("add-directive", 16),
    ("remove-directive", 3),
    ("add-package", 7),
    ("split-package", 4),
    ("remove-build-file", 3),
    ("blank-attributes", 3),
    ("remove-rules", 3),
    ("add-keep", 4),
    ("hand-rule", 5),
    ("edit-attr", 5),
    ("ignore-entry", 2),
    ("garbage", 2),
    ("js-package", 5),
    ("js-drop-transpiled", 8),
    ("js-keep", 8),
    ("js-attr-value", 6),
    ("js-map-kind", 5),
    ("js-pin-srcs", 5),
    ("js-import-spec", 6),
    ("js-repo-name", 2),
    ("partial-run", 4),
];

/// What the generators need about the repository besides its files.
pub struct Repo<'a> {
    pub src: &'a Source,
    pub kinds: &'a std::collections::BTreeMap<String, KindInfo>,
    pub hand_written: &'a BTreeSet<RuleRef>,
}

/// A step's ops, applied in order to a fresh view of the checkout.
pub fn generate(rng: &mut Rng, repo: &Repo<'_>, max_ops: usize) -> Vec<Op> {
    let mut view = View::new(repo.src);
    let want = 1 + rng.below(max_ops.max(1));
    let mut ops = Vec::new();
    let weights: Vec<u32> = OP_KINDS.iter().map(|(_, w)| *w).collect();
    for _ in 0..want * 10 {
        if ops.len() == want {
            break;
        }
        let kind = OP_KINDS[rng.weighted(&weights).expect("weights")].0;
        let mut g = Gen {
            rng: &mut *rng,
            view: &view,
            repo,
            edits: Vec::new(),
            args: Vec::new(),
            n: ops.len(),
            partial: ops.iter().any(|o: &Op| !o.args.is_empty()),
        };
        let Some(label) = g.op(kind) else { continue };
        let (edits, args) = (g.edits, g.args);
        if edits.is_empty() && args.is_empty() {
            continue;
        }
        let mut bases: Vec<(String, Option<String>)> = Vec::new();
        for (path, _) in &edits {
            if !bases.iter().any(|(p, _)| p == path) {
                bases.push((path.clone(), view.read(path)));
            }
        }
        for (path, content) in &edits {
            view.set(path, content.clone());
        }
        ops.push(Op {
            label,
            edits,
            bases,
            args,
        });
    }
    ops
}

/// Applies `ops` in order to the checkout, each only where every path it
/// edits holds its base.
pub fn apply(src: &Source, ops: &[&Op]) -> Applied {
    let mut view = View::new(src);
    let mut out = Applied::default();
    for op in ops {
        let fits = op.bases.iter().all(|(path, base)| view.read(path) == *base);
        if fits {
            for (path, content) in &op.edits {
                view.set(path, content.clone());
            }
            if !op.args.is_empty() {
                out.args = op.args.clone();
            }
        }
        out.applied.push(fits);
    }
    out.changes = view.changes;
    out
}

struct Gen<'r, 'v, 'a> {
    rng: &'r mut Rng,
    view: &'v View<'a>,
    repo: &'v Repo<'a>,
    edits: Vec<(String, Option<String>)>,
    /// The arguments the op appends to the invocation.
    args: Vec<String>,
    /// The op's index in its step, for unique identifiers.
    n: usize,
    /// Whether an earlier op of the step makes the run partial.
    partial: bool,
}

const WORDS: &[&str] = &[
    "alpha", "beta", "util", "core", "server", "client", "model", "handler", "types", "api",
    "store", "config", "fuzz", "helper", "common", "impl", "v2", "lib", "app", "data",
];

const EDGE_NAMES: &[&str] = &[
    "ünïcode",
    "日本",
    "naïve",
    "with space",
    "dash-name",
    "dot.name",
    "plus+name",
    "at@name",
    "_lead",
    "UPPER",
    "x",
    "9lives",
    "testdata",
    "vendor",
    "internal",
    "node_modules",
    "__tests__",
    "test",
    "tests",
    "cmd",
    "build",
    "external",
    "third_party",
    ".hidden",
];

impl Gen<'_, '_, '_> {
    fn set(&mut self, path: String, content: Option<String>) {
        self.edits.push((path, content));
    }

    /// Runs the generator of `kind`; `None` when it does not apply.
    fn op(&mut self, kind: &str) -> Option<String> {
        match kind {
            "add-file" => self.add_file(),
            "edit-imports" => self.edit_imports(),
            "remove-file" => self.remove_file(),
            "rename-file" => self.rename_file(),
            "add-directive" => self.add_directive(),
            "remove-directive" => self.remove_directive(),
            "add-package" => self.add_package(),
            "split-package" => self.split_package(),
            "remove-build-file" => self.remove_build_file(),
            "blank-attributes" | "remove-rules" => self.tier2_mutation(kind),
            "add-keep" => self.add_keep(),
            "hand-rule" => self.hand_rule(),
            "edit-attr" => self.edit_attr(),
            "ignore-entry" => self.ignore_entry(),
            "garbage" => self.garbage(),
            "js-package" => self.js_package_op(),
            "js-drop-transpiled" => self.js_drop_transpiled(),
            "js-keep" => self.js_keep(),
            "js-attr-value" => self.js_attr_value(),
            "js-map-kind" => self.js_map_kind(),
            "js-pin-srcs" => self.js_pin_srcs(),
            "js-import-spec" => self.js_import_spec(),
            "js-repo-name" => self.js_repo_name(),
            "partial-run" => self.partial_run(),
            _ => unreachable!("unknown op kind {kind}"),
        }
    }

    fn word(&mut self) -> &'static str {
        self.rng.pick(WORDS).expect("words")
    }

    /// A language the repository enables, weighted toward those it has files of.
    fn lang(&mut self) -> Option<Lang> {
        let langs = &self.repo.src.langs;
        let files = self.view.files();
        let weights: Vec<u32> = langs
            .iter()
            .map(|l| {
                let n = files
                    .iter()
                    .filter(|f| Lang::of_file(base(f)) == Some(*l))
                    .count();
                10 + (n.min(400) / 8) as u32
            })
            .collect();
        self.rng.weighted(&weights).map(|i| langs[i])
    }

    fn files_of(&self, lang: Lang) -> Vec<String> {
        self.view
            .files()
            .into_iter()
            .filter(|f| Lang::of_file(base(f)) == Some(lang))
            .collect()
    }

    fn build_files(&self) -> Vec<String> {
        self.view
            .files()
            .into_iter()
            .filter(|f| is_build_name(base(f)))
            .collect()
    }

    /// A directory to put a `lang` file in: mostly one with files of the
    /// language, else any directory.
    fn dir_for(&mut self, lang: Lang) -> String {
        let with: BTreeSet<String> = self
            .files_of(lang)
            .iter()
            .map(|f| dir(f).to_string())
            .collect();
        let with: Vec<String> = with.into_iter().collect();
        if !with.is_empty() && self.rng.chance(75) {
            return self.rng.pick(&with).expect("non-empty").clone();
        }
        let dirs = self.view.dirs();
        self.rng.pick(&dirs).cloned().unwrap_or_default()
    }

    /// A name for a new entry of `parent`: `stem` plus `suffix`, where `stem`
    /// is sometimes an edge case. `None` when it would clash.
    fn fresh(&mut self, parent: &str, stem: Option<&str>, suffix: &str) -> Option<String> {
        for _ in 0..4 {
            let stem = match stem {
                Some(s) => s.to_string(),
                None if self.rng.chance(12) => {
                    self.rng.pick(EDGE_NAMES).expect("names").to_string()
                }
                None => format!("{}{}", self.word(), self.n),
            };
            let name = format!("{stem}{suffix}");
            if !self.view.clashes(parent, &name) {
                return Some(join(parent, &name));
            }
        }
        None
    }

    fn add_file(&mut self) -> Option<String> {
        let lang = self.lang()?;
        let d = self.dir_for(lang);
        let path = self.new_source(lang, &d)?;
        Some(format!("add-file:{}:{}", lang.name(), file_shape(&path)))
    }

    /// Writes a new `lang` source file into `d` and returns its path.
    fn new_source(&mut self, lang: Lang, d: &str) -> Option<String> {
        let (stem, suffix) = self.file_name(lang, d);
        let path = self.fresh(d, stem.as_deref(), &suffix)?;
        let content = self.source(lang, &path);
        self.set(path.clone(), Some(content));
        Some(path)
    }

    /// A stem (or `None` for a random one) and a suffix for a new `lang` file.
    fn file_name(&mut self, lang: Lang, d: &str) -> (Option<String>, String) {
        let fixed = |s: &str| Some(s.to_string());
        let pick = |rng: &mut Rng, options: &[(Option<String>, &str, u32)]| {
            let w: Vec<u32> = options.iter().map(|o| o.2).collect();
            let i = rng.weighted(&w).expect("weights");
            (options[i].0.clone(), options[i].1.to_string())
        };
        match lang {
            Lang::Go => pick(
                self.rng,
                &[
                    (None, ".go", 50),
                    (None, "_test.go", 18),
                    (None, "_linux.go", 5),
                    (None, "_windows_amd64.go", 4),
                    (fixed("doc"), ".go", 3),
                    (fixed("main"), ".go", 4),
                    (fixed("_ignored"), ".go", 2),
                    (None, ".c", 3),
                    (None, ".h", 3),
                    (None, ".s", 2),
                    (None, ".pgo", 1),
                ],
            ),
            Lang::Proto => pick(self.rng, &[(None, ".proto", 1)]),
            Lang::Python => pick(
                self.rng,
                &[
                    (None, ".py", 45),
                    (fixed(&format!("test_{}", base_word(d))), ".py", 10),
                    (None, "_test.py", 10),
                    (fixed("__init__"), ".py", 10),
                    (fixed("__main__"), ".py", 6),
                    (fixed("conftest"), ".py", 5),
                    (None, ".pyi", 4),
                ],
            ),
            Lang::Js => pick(
                self.rng,
                &[
                    (None, ".ts", 35),
                    (None, ".tsx", 8),
                    (None, ".js", 12),
                    (None, ".mjs", 4),
                    (None, ".cjs", 3),
                    (None, ".jsx", 3),
                    (None, ".mts", 2),
                    (None, ".d.ts", 4),
                    (None, ".spec.ts", 10),
                    (None, ".test.js", 5),
                    (fixed("index"), ".ts", 6),
                ],
            ),
            Lang::Cc => pick(
                self.rng,
                &[
                    (None, ".h", 25),
                    (None, ".cc", 25),
                    (None, ".cpp", 10),
                    (None, ".c", 8),
                    (None, ".hpp", 6),
                    (None, "_test.cc", 12),
                    (None, ".hh", 3),
                ],
            ),
            Lang::Bzl => pick(self.rng, &[(None, ".bzl", 9), (fixed("defs"), ".bzl", 1)]),
        }
    }

    /// The content of a new source file at `path`.
    fn source(&mut self, lang: Lang, path: &str) -> String {
        let n = self.n;
        let name = base(path);
        match lang {
            Lang::Go if !name.ends_with(".go") => match name.rsplit_once('.').map(|(_, e)| e) {
                Some("c") => format!("#include \"stdio.h\"\nint fuzz{n}(void) {{ return 0; }}\n"),
                Some("h") => format!("int fuzz{n}(void);\n"),
                Some("s") => "TEXT ·fuzz(SB),$0\n\tRET\n".into(),
                _ => String::new(),
            },
            Lang::Go => self.go_source(path),
            Lang::Proto => self.proto_source(path),
            Lang::Python => {
                let mut out = String::new();
                for _ in 0..self.rng.below(4) {
                    out += &self.py_import(path);
                    out.push('\n');
                }
                out += &format!("\n\ndef fuzz_{n}():\n    pass\n");
                if self.rng.chance(20) {
                    out += &format!("\n\nif __name__ == \"__main__\":\n    fuzz_{n}()\n");
                }
                out
            }
            Lang::Js => {
                let mut out = String::new();
                for _ in 0..self.rng.below(4) {
                    out += &self.js_import(path);
                    out.push('\n');
                }
                if name.ends_with(".tsx") || name.ends_with(".jsx") {
                    out += &format!("\nexport const Fuzz{n} = () => <div />;\n");
                } else if name.ends_with(".d.ts") {
                    out += &format!("\nexport declare const fuzz{n}: number;\n");
                } else {
                    out += &format!("\nexport const fuzz{n} = 1;\n");
                }
                out
            }
            Lang::Cc => {
                let header = [".h", ".hh", ".hpp"].iter().any(|e| name.ends_with(e));
                let mut out = if header {
                    "#pragma once\n".to_string()
                } else {
                    String::new()
                };
                for _ in 0..self.rng.below(4) {
                    out += &self.cc_include(path);
                    out.push('\n');
                }
                if header {
                    out += &format!("\nint fuzz_{n}();\n");
                } else if self.rng.chance(20) || name.ends_with("_test.cc") {
                    out += "\nint main() { return 0; }\n";
                } else {
                    out += &format!("\nint fuzz_{n}() {{ return 0; }}\n");
                }
                out
            }
            Lang::Bzl => {
                let mut out = String::new();
                for _ in 0..self.rng.below(3) {
                    out += &self.bzl_load(path);
                    out.push('\n');
                }
                out + &format!("\ndef fuzz_{n}():\n    pass\n")
            }
        }
    }

    fn go_source(&mut self, path: &str) -> String {
        let n = self.n;
        let d = dir(path);
        let name = base(path);
        let test = name.ends_with("_test.go");
        let sibling_pkg = self
            .view
            .files()
            .iter()
            .filter(|f| dir(f) == d && f.ends_with(".go") && !f.ends_with("_test.go"))
            .find_map(|f| self.view.read(f).and_then(|t| go_package(&t)));
        let mut pkg = match sibling_pkg {
            Some(p) if !self.rng.chance(8) => p,
            _ => {
                if self.rng.chance(50) {
                    "main".to_string()
                } else {
                    go_ident(base(d))
                }
            }
        };
        if test && self.rng.chance(40) {
            pkg += "_test";
        }
        let mut out = String::new();
        if self.rng.chance(8) {
            out += self
                .rng
                .pick(&[
                    "//go:build linux\n\n",
                    "//go:build !windows && amd64\n\n",
                    "//go:build ignore\n\n",
                    "// +build linux darwin\n\n",
                ])
                .expect("options");
        }
        out += &format!("package {pkg}\n\n");
        if self.rng.chance(5) {
            out += "/*\n#include <stdio.h>\n*/\nimport \"C\"\n\n";
        }
        let mut imports: Vec<String> = (0..self.rng.below(4)).map(|_| self.go_import()).collect();
        if test {
            imports.push("testing".into());
        }
        let embed = self.rng.chance(5);
        if embed {
            imports.push("embed".into());
        }
        if !imports.is_empty() {
            out += "import (\n";
            for imp in &imports {
                let alias = match self.rng.below(10) {
                    0 => "_ ",
                    1 => "fz ",
                    _ => "",
                };
                out += &format!("\t{alias}\"{imp}\"\n");
            }
            out += ")\n\n";
        }
        if embed {
            let target = self
                .view
                .files()
                .into_iter()
                .filter(|f| dir(f) == d && !f.ends_with(".go"))
                .map(|f| base(&f).to_string())
                .next()
                .unwrap_or_else(|| "*.txt".into());
            out += &format!("//go:embed {target}\nvar fuzzEmbed{n} embed.FS\n\n");
        }
        if test {
            out += &format!("func TestFuzz{n}(t *testing.T) {{}}\n");
        } else if pkg == "main" {
            out += "func main() {}\n";
        } else {
            out += &format!("func Fuzz{n}() {{}}\n");
        }
        out
    }

    fn go_import(&mut self) -> String {
        const STD: &[&str] = &[
            "fmt",
            "os",
            "strings",
            "context",
            "net/http",
            "sync",
            "errors",
            "io",
            "encoding/json",
            "path/filepath",
            "time",
            "unsafe",
        ];
        const JUNK: &[&str] = &[
            "github.com/fuzz/missing",
            "example.com/fuzz/v2",
            "golang.org/x/fuzz",
            "gopkg.in/fuzz.v1",
            "fuzz",
            "google.golang.org/protobuf/proto",
            "github.com/stretchr/testify/assert",
        ];
        let src = self.repo.src;
        let local: Vec<String> = src.go_local.clone();
        match self.rng.weighted(&[45, 20, 25, 10]).expect("weights") {
            0 => self.rng.pick(src.pool(Lang::Go)).cloned(),
            1 => self.rng.pick(STD).map(|s| s.to_string()),
            2 => self.rng.pick(&local).map(|p| {
                if self.rng.chance(30) {
                    format!("{p}/{}", self.word())
                } else {
                    p.clone()
                }
            }),
            _ => None,
        }
        .unwrap_or_else(|| self.rng.pick(JUNK).expect("junk").to_string())
    }

    fn proto_source(&mut self, path: &str) -> String {
        let n = self.n;
        let d = dir(path);
        let sibling = self
            .view
            .files()
            .into_iter()
            .filter(|f| dir(f) == d && f.ends_with(".proto"))
            .find_map(|f| self.view.read(&f));
        let mut out = String::new();
        match self.rng.below(20) {
            0 => {}
            1 | 2 => out += "syntax = \"proto2\";\n\n",
            _ => out += "syntax = \"proto3\";\n\n",
        }
        let pkg = sibling
            .as_deref()
            .and_then(super::view::proto_package)
            .filter(|_| !self.rng.chance(10))
            .unwrap_or_else(|| {
                d.split('/')
                    .filter(|c| !c.is_empty())
                    .map(go_ident)
                    .collect::<Vec<_>>()
                    .join(".")
            });
        if !pkg.is_empty() && !self.rng.chance(10) {
            out += &format!("package {pkg};\n\n");
        }
        if self.rng.chance(60) {
            let gp = match self.rng.below(3) {
                0 => self.rng.pick(&self.repo.src.go_packages).cloned(),
                1 => self
                    .rng
                    .pick(&self.repo.src.go_local)
                    .map(|p| format!("{p}/{d}")),
                _ => None,
            }
            .unwrap_or_else(|| format!("example.com/fuzz/{}", go_ident(base(d))));
            out += &format!("option go_package = \"{gp}\";\n\n");
        }
        let imports: BTreeSet<String> = (0..self.rng.below(3))
            .map(|_| self.proto_import())
            .collect();
        for imp in &imports {
            out += &format!("import \"{imp}\";\n");
        }
        if !imports.is_empty() {
            out.push('\n');
        }
        out += &format!("message Fuzz{n} {{\n  string a = 1;\n}}\n");
        if self.rng.chance(15) {
            out +=
                &format!("\nservice FuzzService{n} {{\n  rpc Do(Fuzz{n}) returns (Fuzz{n});\n}}\n");
        }
        out
    }

    fn proto_import(&mut self) -> String {
        const WKT: &[&str] = &[
            "google/protobuf/any.proto",
            "google/protobuf/timestamp.proto",
            "google/protobuf/empty.proto",
            "google/api/annotations.proto",
        ];
        let local = self.files_of(Lang::Proto);
        match self.rng.weighted(&[35, 35, 20, 10]).expect("weights") {
            0 => self.rng.pick(self.repo.src.pool(Lang::Proto)).cloned(),
            1 => self.rng.pick(&local).cloned(),
            2 => self.rng.pick(WKT).map(|s| s.to_string()),
            _ => None,
        }
        .unwrap_or_else(|| "fuzz/missing.proto".into())
    }

    fn py_import(&mut self, path: &str) -> String {
        const STD: &[&str] = &[
            "import os",
            "import sys",
            "import json",
            "from typing import Any",
            "import collections.abc",
        ];
        let modules: Vec<String> = self
            .files_of(Lang::Python)
            .iter()
            .filter(|f| f.ends_with(".py"))
            .map(|f| {
                let m = f.trim_end_matches(".py").trim_end_matches("/__init__");
                m.replace('/', ".")
            })
            .collect();
        let siblings: Vec<String> = self
            .files_of(Lang::Python)
            .iter()
            .filter(|f| dir(f) == dir(path) && f.ends_with(".py"))
            .map(|f| base(f).trim_end_matches(".py").to_string())
            .collect();
        match self.rng.weighted(&[35, 20, 25, 12, 8]).expect("weights") {
            0 => self.rng.pick(self.repo.src.pool(Lang::Python)).cloned(),
            1 => self.rng.pick(STD).map(|s| s.to_string()),
            2 => self.rng.pick(&modules).cloned().map(|m| {
                let m = if self.rng.chance(30) {
                    m.split_once('.').map_or(m.clone(), |(_, r)| r.to_string())
                } else {
                    m
                };
                match m.rsplit_once('.') {
                    Some((pkg, leaf)) if self.rng.chance(50) => format!("from {pkg} import {leaf}"),
                    _ => format!("import {m}"),
                }
            }),
            3 => self
                .rng
                .pick(&siblings)
                .map(|s| format!("from .{s} import fuzz")),
            _ => None,
        }
        .unwrap_or_else(|| "import fuzz_missing".into())
    }

    fn js_import(&mut self, path: &str) -> String {
        const BUILTIN: &[&str] = &["fs", "node:path", "path", "node:fs/promises", "crypto"];
        const JUNK: &[&str] = &[
            "@fuzz/missing",
            "fuzz-pkg/sub",
            "./styles.css",
            "./data.json",
            "../missing",
        ];
        let d = dir(path);
        let near: Vec<String> = self
            .files_of(Lang::Js)
            .into_iter()
            .filter(|f| f != path)
            .filter(|f| dir(f) == d || dir(dir(f)) == d || dir(f) == dir(d))
            .collect();
        let spec = match self.rng.weighted(&[30, 20, 30, 10, 10]).expect("weights") {
            0 => self.rng.pick(self.repo.src.pool(Lang::Js)).cloned(),
            1 => self.rng.pick(&self.repo.src.npm).cloned(),
            2 => self
                .rng
                .pick(&near)
                .map(|f| relative(d, f, self.rng.chance(70))),
            3 => self.rng.pick(BUILTIN).map(|s| s.to_string()),
            _ => None,
        }
        .unwrap_or_else(|| self.rng.pick(JUNK).expect("junk").to_string());
        let n = self.n;
        match self.rng.below(8) {
            0 => format!("import {{ a{n} }} from \"{spec}\";"),
            1 => format!("import type {{ T{n} }} from '{spec}';"),
            2 => format!("import '{spec}';"),
            3 => format!("export * from '{spec}';"),
            4 => format!("const r{n} = require('{spec}');"),
            _ => format!("import x{n} from '{spec}';"),
        }
    }

    fn cc_include(&mut self, path: &str) -> String {
        const SYSTEM: &[&str] = &["<vector>", "<stdio.h>", "<string>", "\"gtest/gtest.h\""];
        let d = dir(path);
        let headers: Vec<String> = self
            .files_of(Lang::Cc)
            .into_iter()
            .filter(|f| [".h", ".hh", ".hpp"].iter().any(|e| f.ends_with(e)))
            .collect();
        match self.rng.weighted(&[30, 35, 15, 10]).expect("weights") {
            0 => self.rng.pick(self.repo.src.pool(Lang::Cc)).cloned(),
            1 => self.rng.pick(&headers).map(|h| {
                if dir(h) == d && self.rng.chance(60) {
                    format!("\"{}\"", base(h))
                } else {
                    format!("\"{h}\"")
                }
            }),
            2 => self.rng.pick(SYSTEM).map(|s| s.to_string()),
            _ => None,
        }
        .map(|spec| format!("#include {spec}"))
        .unwrap_or_else(|| "#include \"fuzz/missing.h\"".into())
    }

    fn bzl_load(&mut self, path: &str) -> String {
        const EXTERNAL: &[&str] = &[
            "load(\"@bazel_skylib//lib:paths.bzl\", \"paths\")",
            "load(\"@rules_go//go:def.bzl\", \"go_library\")",
            "load(\"@bazel_tools//tools/build_defs/repo:http.bzl\", \"http_archive\")",
        ];
        let d = dir(path);
        let local: Vec<String> = self
            .files_of(Lang::Bzl)
            .into_iter()
            .filter(|f| f != path)
            .collect();
        match self.rng.weighted(&[35, 35, 20, 10]).expect("weights") {
            0 => self.rng.pick(self.repo.src.pool(Lang::Bzl)).cloned(),
            1 => self.rng.pick(&local).map(|f| {
                let label = if dir(f) == d {
                    format!(":{}", base(f))
                } else {
                    format!("//{}:{}", dir(f), base(f))
                };
                format!("load(\"{label}\", \"fuzz\")")
            }),
            2 => self.rng.pick(EXTERNAL).map(|s| s.to_string()),
            _ => None,
        }
        .unwrap_or_else(|| "load(\"@fuzz//:missing.bzl\", \"missing\")".into())
    }

    fn edit_imports(&mut self) -> Option<String> {
        let lang = self.lang()?;
        let files = self.files_of(lang);
        let path = self.rng.pick(&files)?.clone();
        let text = self.view.read(&path)?;
        let mut lines: Vec<String> = text.lines().map(str::to_string).collect();
        let is_import = |l: &str| match lang {
            Lang::Go => {
                l.starts_with("import \"") || (l.starts_with('\t') && l.trim_end().ends_with('"'))
            }
            Lang::Proto => l.starts_with("import "),
            Lang::Python => l.starts_with("import ") || l.starts_with("from "),
            Lang::Js => {
                (l.starts_with("import ") || l.starts_with("export ")) && l.contains(['\'', '"'])
                    || l.contains("require(")
            }
            Lang::Cc => l.starts_with("#include"),
            Lang::Bzl => l.starts_with("load(") && l.ends_with(')'),
        };
        let removable: Vec<usize> = (0..lines.len()).filter(|i| is_import(&lines[*i])).collect();
        let label = if !removable.is_empty() && self.rng.chance(30) {
            let i = *self.rng.pick(&removable)?;
            lines.remove(i);
            "remove"
        } else {
            let (line, at) = match lang {
                Lang::Go => {
                    let at = lines.iter().position(|l| l.starts_with("package "))? + 1;
                    (format!("\nimport \"{}\"", self.go_import()), at)
                }
                Lang::Proto => {
                    let at = lines
                        .iter()
                        .position(|l| l.starts_with("package ") || l.starts_with("syntax"))
                        .map_or(0, |i| i + 1);
                    (format!("import \"{}\";", self.proto_import()), at)
                }
                Lang::Python => {
                    let at = usize::from(lines.first().is_some_and(|l| l.starts_with("#!")));
                    (self.py_import(&path), at)
                }
                Lang::Js => (self.js_import(&path), 0),
                Lang::Cc => {
                    let at = usize::from(lines.first().is_some_and(|l| l.contains("pragma once")));
                    (self.cc_include(&path), at)
                }
                Lang::Bzl => (self.bzl_load(&path), 0),
            };
            lines.insert(at.min(lines.len()), line);
            "add"
        };
        let mut out = lines.join("\n");
        if text.ends_with('\n') || text.is_empty() {
            out.push('\n');
        }
        self.set(path, Some(out));
        Some(format!("edit-imports:{label}:{}", lang.name()))
    }

    /// Deletes a source file; `None` when the one picked cannot be read as
    /// text, as a recorded input patch could not hold its deletion.
    fn remove_file(&mut self) -> Option<String> {
        let lang = self.lang()?;
        let files = self.files_of(lang);
        let path = self.rng.pick(&files)?.clone();
        self.view.read(&path)?;
        self.set(path.clone(), None);
        Some(format!("remove-file:{}:{}", lang.name(), file_shape(&path)))
    }

    fn rename_file(&mut self) -> Option<String> {
        let lang = self.lang()?;
        let files = self.files_of(lang);
        let from = self.rng.pick(&files)?.clone();
        let content = self.view.read(&from)?;
        let name = base(&from);
        let stem = name.split('.').next().unwrap_or(name).to_string();
        let to = if self.rng.chance(60) {
            let new = match lang {
                Lang::Go if name.ends_with("_test.go") => name.replace("_test.go", ".go"),
                Lang::Go => match self.rng.below(3) {
                    0 => format!("{stem}_linux.go"),
                    1 => format!("_{name}"),
                    _ => format!("{stem}_test.go"),
                },
                Lang::Python => match self.rng.below(3) {
                    0 => format!("test_{name}"),
                    1 => "__init__.py".into(),
                    _ => format!("{stem}_test.py"),
                },
                Lang::Js => match self.rng.below(3) {
                    0 => format!("{stem}.spec.ts"),
                    1 => "index.ts".into(),
                    _ => format!("{stem}.tsx"),
                },
                Lang::Cc => match self.rng.below(3) {
                    0 => format!("{stem}_test.cc"),
                    1 => format!("{stem}.h"),
                    _ => format!("{stem}.cpp"),
                },
                Lang::Proto | Lang::Bzl => format!("{}{}", self.word(), &name[stem.len()..]),
            };
            if self.view.clashes(dir(&from), &new) {
                return None;
            }
            join(dir(&from), &new)
        } else {
            let dirs = self.view.dirs();
            let target = self.rng.pick(&dirs)?.clone();
            if target == dir(&from) || self.view.clashes(&target, name) {
                return None;
            }
            join(&target, name)
        };
        self.set(from.clone(), None);
        self.set(to.clone(), Some(content));
        Some(format!(
            "rename-file:{}:{}->{}",
            lang.name(),
            file_shape(&from),
            file_shape(&to)
        ))
    }

    fn add_package(&mut self) -> Option<String> {
        let lang = self.lang()?;
        let parent = self.dir_for(lang);
        let mut d = self.fresh(&parent, None, "")?;
        if self.rng.chance(15) {
            let inner = self.word().to_string();
            d = join(&d, &inner);
        }
        let n = 1 + self.rng.below(3);
        for _ in 0..n {
            self.new_source(lang, &d)?;
        }
        let build = match self.rng.below(10) {
            0..=2 => Some("BUILD.bazel"),
            3 => Some("BUILD"),
            _ => None,
        };
        if let Some(b) = build {
            self.set(join(&d, b), Some(String::new()));
        }
        Some(format!(
            "add-package:{}{}",
            lang.name(),
            if build.is_some() { ":with-build" } else { "" }
        ))
    }

    fn split_package(&mut self) -> Option<String> {
        let files = self.view.files();
        let mut candidates: BTreeSet<String> = BTreeSet::new();
        for f in &files {
            if Lang::of_file(base(f)).is_some_and(|l| self.repo.src.langs.contains(&l))
                && !dir(f).is_empty()
            {
                candidates.insert(dir(f).to_string());
            }
        }
        candidates.retain(|d| self.view.build_file(d).is_none());
        let candidates: Vec<String> = candidates.into_iter().collect();
        let d = self.rng.pick(&candidates)?.clone();
        let name = if self.rng.chance(20) {
            "BUILD"
        } else {
            "BUILD.bazel"
        };
        self.set(join(&d, name), Some(String::new()));
        Some("split-package".into())
    }

    /// Deletes a BUILD file below the root; `None` when the one picked cannot
    /// be read as text.
    fn remove_build_file(&mut self) -> Option<String> {
        let files: Vec<String> = self
            .build_files()
            .into_iter()
            .filter(|f| !dir(f).is_empty())
            .collect();
        let path = self.rng.pick(&files)?.clone();
        let text = self.view.read(&path)?;
        let directives = text.contains("# gazelle:") || text.contains("# aspect:");
        self.set(path, None);
        Some(format!(
            "remove-build-file{}",
            if directives { ":with-directives" } else { "" }
        ))
    }

    fn tier2_mutation(&mut self, kind: &str) -> Option<String> {
        let files = self.build_files();
        let path = self.rng.pick(&files)?.clone();
        let text = self.view.read(&path)?;
        let file = self
            .repo
            .src
            .scan
            .get(&path)
            .cloned()
            .unwrap_or_else(|| BuildFile {
                path: path.clone(),
                ..BuildFile::default()
            });
        let cx = Context {
            kinds: self.repo.kinds,
            hand_written: self.repo.hand_written,
        };
        let got = if kind == "blank-attributes" {
            mutate::blank_attributes(&text, &file, &cx)
        } else {
            mutate::remove_rules(&text, &file, &cx)
        };
        let got = got.ok().flatten()?;
        self.set(path, Some(got));
        Some(kind.to_string())
    }

    /// A BUILD file to edit: an existing one, or a new `BUILD.bazel` in a
    /// directory with sources.
    fn build_target(&mut self) -> Option<(String, String)> {
        let files = self.build_files();
        if !files.is_empty() && self.rng.chance(80) {
            let path = self.rng.pick(&files)?.clone();
            let text = self.view.read(&path)?;
            return Some((path, text));
        }
        let lang = self.lang()?;
        let d = self.dir_for(lang);
        match self.view.build_file(&d) {
            Some(p) => {
                let text = self.view.read(&p)?;
                Some((p, text))
            }
            None => Some((join(&d, "BUILD.bazel"), String::new())),
        }
    }

    fn add_directive(&mut self) -> Option<String> {
        let (path, text) = self.build_target()?;
        let (key, value) = self.directive(dir(&path))?;
        // Gazelle v2 ignores `# aspect:`, which Orion reads by design.
        let prefix = if self.repo.src.reference == "aspect-gazelle" && self.rng.chance(30) {
            "aspect"
        } else {
            "gazelle"
        };
        let line = if value.is_empty() {
            format!("# {prefix}:{key}")
        } else {
            format!("# {prefix}:{key} {value}")
        };
        let out = if self.rng.chance(70) || text.is_empty() {
            format!("{line}\n{}{text}", if text.is_empty() { "" } else { "\n" })
        } else {
            let sep = if text.ends_with('\n') { "" } else { "\n" };
            format!("{text}{sep}\n{line}\n")
        };
        self.set(path, Some(out));
        Some(format!("add-directive:{prefix}:{key}"))
    }

    /// A directive key and value for a BUILD file in `d`, from the core's and
    /// the enabled languages' directives.
    fn directive(&mut self, d: &str) -> Option<(String, String)> {
        let src = self.repo.src;
        let langs = &src.langs;
        let mut keys: Vec<&str> = vec![
            "exclude",
            "ignore",
            "follow",
            "map_kind",
            "alias_kind",
            "resolve",
            "resolve_regexp",
            "lang",
            "generation_mode",
            "build_file_name",
            "default_visibility",
            "index",
        ];
        if langs.contains(&Lang::Go) {
            keys.extend([
                "prefix",
                "go_naming_convention",
                "go_naming_convention_external",
                "go_test",
                "build_tags",
                "go_visibility",
                "importmap_prefix",
                "go_generate_proto",
                "go_grpc_compilers",
                "go_proto_compilers",
                "external",
                "go_search",
            ]);
        }
        if langs.contains(&Lang::Proto) || langs.contains(&Lang::Go) {
            keys.extend([
                "proto",
                "proto_group",
                "proto_strip_import_prefix",
                "proto_import_prefix",
            ]);
        }
        if langs.contains(&Lang::Python) {
            keys.extend([
                "python_extension",
                "python_root",
                "python_generation_mode",
                "python_ignore_files",
                "python_ignore_dependencies",
                "python_validate_import_statements",
                "python_library_naming_convention",
                "python_binary_naming_convention",
                "python_test_naming_convention",
                "python_default_visibility",
                "python_visibility",
                "python_test_file_pattern",
                "python_generation_mode_per_file_include_init",
                "python_generation_mode_per_package_require_test_entry_point",
                "python_resolve_sibling_imports",
                "python_label_normalization",
                "python_include_ancestor_conftest",
                "python_generate_proto",
                "python_generate_pyi_deps",
                "python_generate_pyi_srcs",
                "python_proto_naming_convention",
                "python_label_convention",
                "python_manifest_file_name",
            ]);
            // aspect-gazelle's prebuilt bundles a rules_python that predates
            // this directive, so there it would only find that difference.
            if src.reference != "aspect-gazelle" {
                keys.push("python_resolve_pytest_plugins");
            }
        }
        if langs.contains(&Lang::Cc) {
            keys.extend([
                "cc_group",
                "cc_group_unit_cycles",
                "cc_generate",
                "cc_unresolved_deps",
                "cc_include_prefix",
                "cc_strip_include_prefix",
                "cc_search",
                "cc_ambiguous_deps",
                "cc_generate_proto",
            ]);
        }
        if langs.contains(&Lang::Js) {
            keys.extend([
                "js",
                "js_generation_mode",
                "js_tsconfig_file",
                "js_ignore_imports",
                "js_resolve",
                "js_validate_import_statements",
                "js_project_naming_convention",
                "js_tests_naming_convention",
                "js_files",
                "js_test_files",
                "js_visibility",
                "js_npm_package_target_name",
                "js_package_rule_kind",
                "js_proto",
                "js_asset_files",
            ]);
        }
        let key = *self.rng.pick(&keys)?;
        if self.rng.chance(5) {
            let junk = self.rng.pick(&["fuzz!", "", "a b c", "//:"]).expect("junk");
            return Some((key.to_string(), junk.to_string()));
        }
        let word = self.word();
        let child = {
            let prefix = if d.is_empty() {
                String::new()
            } else {
                format!("{d}/")
            };
            let entries: Vec<String> = self
                .view
                .files()
                .iter()
                .filter_map(|f| f.strip_prefix(&prefix).map(str::to_string))
                .map(|rest| rest.split('/').next().unwrap_or("").to_string())
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            self.rng
                .pick(&entries)
                .cloned()
                .unwrap_or_else(|| word.into())
        };
        let kind = {
            let kinds: Vec<&String> = self.repo.kinds.keys().collect();
            self.rng
                .pick(&kinds)
                .map_or_else(|| "go_library".to_string(), |k| k.to_string())
        };
        let choose =
            |rng: &mut Rng, options: &[&str]| rng.pick(options).expect("options").to_string();
        let value = match key {
            "exclude" => match self.rng.below(4) {
                0 => "*_test.go".into(),
                1 => "**/*.ts".into(),
                _ => child,
            },
            "ignore" => String::new(),
            "follow" => child,
            "map_kind" => format!("{kind} fuzz_{kind} //fuzz:defs.bzl"),
            "alias_kind" => format!("fuzz_wrapper {kind}"),
            "resolve" => {
                let lang = self.rng.pick(langs).copied().unwrap_or(Lang::Go);
                let imp = match lang {
                    Lang::Go => self.go_import(),
                    Lang::Proto => self.proto_import(),
                    Lang::Python => "fuzz_module".into(),
                    Lang::Js => self
                        .rng
                        .pick(&src.npm)
                        .cloned()
                        .unwrap_or_else(|| "fuzz-pkg".into()),
                    Lang::Cc => "fuzz/missing.h".into(),
                    Lang::Bzl => "//fuzz:defs.bzl".into(),
                };
                let gl = match lang {
                    Lang::Python => "py",
                    Lang::Bzl => "starlark",
                    l => l.name(),
                };
                format!("{gl} {imp} //fuzz:{word}")
            }
            "resolve_regexp" => "go ^github.com/(.*)$ //third_party/$1".into(),
            "lang" => {
                let names: Vec<&str> = langs
                    .iter()
                    .filter(|_| self.rng.chance(50))
                    .map(|l| match l {
                        Lang::Python => "python",
                        Lang::Bzl => "starlark",
                        l => l.name(),
                    })
                    .collect();
                names.join(",")
            }
            "generation_mode" => choose(self.rng, &["update_only", "create_and_update"]),
            "build_file_name" => choose(
                self.rng,
                &["BUILD", "BUILD.bazel", "BUILD,BUILD.bazel", "BUILD.fuzz"],
            ),
            "default_visibility"
            | "go_visibility"
            | "python_default_visibility"
            | "python_visibility"
            | "js_visibility" => match self.rng.below(4) {
                0 => "//visibility:public".into(),
                1 => "//visibility:private".into(),
                2 => format!("//{d}:__subpackages__"),
                _ => "//fuzz:__pkg__,//other:__subpackages__".into(),
            },
            "index" => choose(self.rng, &["false", "true", "lazy"]),
            "prefix" => match self.rng.pick(&src.go_local) {
                Some(p) if self.rng.chance(60) => format!("{p}/{word}"),
                _ => "example.com/fuzz".into(),
            },
            "go_naming_convention" | "go_naming_convention_external" => {
                choose(self.rng, &["import", "go_default_library", "import_alias"])
            }
            "go_test" => choose(self.rng, &["file", "package", "default"]),
            "build_tags" => choose(self.rng, &["fuzz", "linux,cgo", "integration"]),
            "importmap_prefix" => format!("fuzz.example/{word}"),
            "go_generate_proto"
            | "python_validate_import_statements"
            | "cc_generate"
            | "cc_generate_proto"
            | "python_generation_mode_per_file_include_init"
            | "python_generation_mode_per_package_require_test_entry_point"
            | "python_resolve_sibling_imports"
            | "python_resolve_pytest_plugins"
            | "python_include_ancestor_conftest"
            | "python_generate_proto"
            | "python_generate_pyi_deps"
            | "python_generate_pyi_srcs" => choose(self.rng, &["true", "false"]),
            "go_grpc_compilers" => "@io_bazel_rules_go//proto:go_grpc".into(),
            "go_proto_compilers" => "@io_bazel_rules_go//proto:go_proto".into(),
            "external" => choose(self.rng, &["external", "static", "vendored"]),
            "go_search" => format!("{child} example.com/{word}"),
            "proto" => choose(
                self.rng,
                &[
                    "default",
                    "disable",
                    "disable_global",
                    "legacy",
                    "package",
                    "file",
                ],
            ),
            "proto_group" => choose(self.rng, &["go_package", "option", ""]),
            "proto_strip_import_prefix" => format!("/{d}"),
            "proto_import_prefix" => word.into(),
            "python_extension" => choose(self.rng, &["enabled", "disabled"]),
            "python_root" => String::new(),
            "python_generation_mode" => choose(self.rng, &["package", "file", "project"]),
            "python_ignore_files" => child,
            "python_ignore_dependencies" => choose(self.rng, &["os", "requests", "fuzz"]),
            "python_library_naming_convention" => "$package_name$_lib".into(),
            "python_binary_naming_convention" => "$package_name$_main".into(),
            "python_test_naming_convention" => "$package_name$_tests".into(),
            "python_proto_naming_convention" => choose(
                self.rng,
                &["$proto_name$_py_pb2", "py_$proto_name$", "fuzz_py_pb2"],
            ),
            "python_label_convention" => choose(
                self.rng,
                &[
                    "$distribution_name$",
                    "pip_$distribution_name$",
                    "$distribution_name$-Fuzz.Lib",
                ],
            ),
            "python_label_normalization" => {
                choose(self.rng, &["pep503", "snake_case", "none", "default"])
            }
            "python_manifest_file_name" => choose(
                self.rng,
                &[
                    "gazelle_python.yaml",
                    "fuzz_python.yaml",
                    "../gazelle_python.yaml",
                ],
            ),
            "python_test_file_pattern" => choose(self.rng, &["*_spec.py", "test_*.py,*_test.py"]),
            "cc_group" => choose(self.rng, &["directory", "unit"]),
            "cc_group_unit_cycles" => choose(self.rng, &["merge", "warn"]),
            "cc_unresolved_deps" | "cc_ambiguous_deps" => choose(
                self.rng,
                &["ignore", "warn", "error", "try_first", "force_first"],
            ),
            "cc_include_prefix" => word.into(),
            "cc_strip_include_prefix" => format!("/{d}"),
            "cc_search" => format!("{child} {word}"),
            "js" => choose(self.rng, &["enabled", "disabled"]),
            "js_generation_mode" => choose(self.rng, &["none", "directory"]),
            "js_tsconfig_file" => choose(self.rng, &["tsconfig.json", "tsconfig.fuzz.json"]),
            "js_ignore_imports" => choose(self.rng, &["*.css", "fs", "@fuzz/*"]),
            "js_resolve" => format!("{child} //fuzz:{word}"),
            "js_validate_import_statements" => choose(self.rng, &["off", "warn", "error"]),
            "js_project_naming_convention" => "{dirname}_lib".into(),
            "js_tests_naming_convention" => "{dirname}_specs".into(),
            "js_files" => choose(self.rng, &["**/*.ts", "*.js"]),
            "js_test_files" => choose(self.rng, &["**/*.spec.ts", "*.check.ts"]),
            "js_npm_package_target_name" => "{dirname}_pkg".into(),
            "js_package_rule_kind" => choose(self.rng, &["js_library", "npm_package"]),
            "js_proto" => choose(self.rng, &["enabled", "disabled"]),
            "js_asset_files" => choose(self.rng, &["*.svg", "**/*.css", "*.json", "*.{svg,png}"]),
            _ => word.into(),
        };
        Some((key.to_string(), value))
    }

    fn remove_directive(&mut self) -> Option<String> {
        let mut found = Vec::new();
        for path in self.build_files() {
            let Some(text) = self.view.read(&path) else {
                continue;
            };
            for (i, l) in text.lines().enumerate() {
                if l.starts_with("# gazelle:") || l.starts_with("# aspect:") {
                    found.push((path.clone(), i));
                }
            }
        }
        let (path, i) = self.rng.pick(&found)?.clone();
        let text = self.view.read(&path)?;
        let key = text.lines().nth(i)?.split_whitespace().nth(1)?.to_string();
        self.set(path, Some(remove_line(&text, i)));
        Some(format!("remove-directive:{key}"))
    }

    fn add_keep(&mut self) -> Option<String> {
        let files = self.build_files();
        let path = self.rng.pick(&files)?.clone();
        let text = self.view.read(&path)?;
        let lines: Vec<&str> = text.lines().collect();
        let mut spots = Vec::new();
        for (i, l) in lines.iter().enumerate() {
            let t = l.trim();
            if l.starts_with("    ") && t.starts_with('"') && t.ends_with("\",") {
                spots.push((i, "entry"));
            } else if is_rule_start(l) {
                spots.push((i, "rule"));
            } else if l.starts_with("    ") && t.contains(" = ") && t.ends_with(',') {
                spots.push((i, "attr"));
            }
        }
        let (i, what) = *self.rng.pick(&spots)?;
        let mut out: Vec<String> = lines.iter().map(|l| l.to_string()).collect();
        if what == "rule" {
            out.insert(i, "# keep".into());
        } else {
            out[i] += "  # keep";
        }
        self.set(path, Some(out.join("\n") + "\n"));
        Some(format!("add-keep:{what}"))
    }

    fn hand_rule(&mut self) -> Option<String> {
        let (path, text) = self.build_target()?;
        let d = dir(&path).to_string();
        let n = self.n;
        let names: Vec<String> = text
            .lines()
            .filter_map(|l| l.trim().strip_prefix("name = \""))
            .filter_map(|r| r.split('"').next())
            .map(str::to_string)
            .collect();
        let local: Vec<String> = self
            .view
            .files()
            .into_iter()
            .filter(|f| dir(f) == d && !is_build_name(base(f)))
            .map(|f| base(&f).to_string())
            .collect();
        let name = match self.rng.pick(&names) {
            Some(existing) if self.rng.chance(40) => existing.clone(),
            _ => format!("fuzz_{}{n}", self.word()),
        };
        let (what, rule) = match self.rng.below(20) {
            0..=6 => (
                "filegroup".to_string(),
                format!("filegroup(\n    name = \"{name}\",\n    srcs = glob([\"*\"]),\n)\n"),
            ),
            7..=13 => {
                let kinds: Vec<&String> = self.repo.kinds.keys().collect();
                let kind = self.rng.pick(&kinds)?.to_string();
                let srcs = self
                    .rng
                    .pick(&local)
                    .cloned()
                    .unwrap_or_else(|| "missing.go".into());
                let keep = if self.rng.chance(30) { "# keep\n" } else { "" };
                (
                    kind.clone(),
                    format!("{keep}{kind}(\n    name = \"{name}\",\n    srcs = [\"{srcs}\"],\n)\n"),
                )
            }
            14..=16 => {
                let ext = self
                    .rng
                    .pick(&self.repo.src.langs)
                    .map_or("go", |l| match l {
                        Lang::Go => "go",
                        Lang::Proto => "proto",
                        Lang::Python => "py",
                        Lang::Js => "ts",
                        Lang::Cc => "h",
                        Lang::Bzl => "bzl",
                    });
                (
                    "genrule".into(),
                    format!(
                        "genrule(\n    name = \"{name}\",\n    outs = [\"gen{n}.{ext}\"],\n    cmd = \"touch $@\",\n)\n"
                    ),
                )
            }
            _ => (
                "macro".into(),
                format!(
                    "load(\"//fuzz:defs.bzl\", \"fuzz_macro\")\n\nfuzz_macro(\n    name = \"{name}\",\n)\n"
                ),
            ),
        };
        let sep = if text.is_empty() {
            ""
        } else if text.ends_with('\n') {
            "\n"
        } else {
            "\n\n"
        };
        self.set(path, Some(format!("{text}{sep}{rule}")));
        Some(format!("hand-rule:{what}"))
    }

    fn edit_attr(&mut self) -> Option<String> {
        let files = self.build_files();
        let path = self.rng.pick(&files)?.clone();
        let text = self.view.read(&path)?;
        let d = dir(&path).to_string();
        let lines: Vec<&str> = text.lines().collect();
        let mut opens = Vec::new();
        let mut entries = Vec::new();
        for (i, l) in lines.iter().enumerate() {
            let t = l.trim();
            if l.starts_with(' ') && t.ends_with("= [") {
                opens.push(i);
            }
            if l.starts_with("        \"") && t.ends_with("\",") {
                entries.push(i);
            }
        }
        let mut out: Vec<String> = lines.iter().map(|l| l.to_string()).collect();
        let label = if !entries.is_empty() && self.rng.chance(35) {
            let i = *self.rng.pick(&entries)?;
            out.remove(i);
            "edit-attr:remove-entry".to_string()
        } else {
            let i = *self.rng.pick(&opens)?;
            let attr = lines[i].trim().split(' ').next().unwrap_or("").to_string();
            let indent = lines[i].len() - lines[i].trim_start().len() + 4;
            let value = match attr.as_str() {
                "srcs" | "data" | "hdrs" => self
                    .view
                    .files()
                    .into_iter()
                    .filter(|f| dir(f) == d && !is_build_name(base(f)))
                    .map(|f| base(&f).to_string())
                    .next()
                    .unwrap_or_else(|| "missing.go".into()),
                "visibility" => "//visibility:public".into(),
                _ => match self.rng.pick(&self.repo.src.labels) {
                    Some(l) if self.rng.chance(60) => l.clone(),
                    _ => self
                        .rng
                        .pick(&["//fuzz:dep", ":fuzz", "@fuzz//:dep"])
                        .expect("labels")
                        .to_string(),
                },
            };
            out.insert(i + 1, format!("{}\"{value}\",", " ".repeat(indent)));
            format!("edit-attr:add-entry:{attr}")
        };
        self.set(path, Some(out.join("\n") + "\n"));
        Some(label)
    }

    fn ignore_entry(&mut self) -> Option<String> {
        let dirs: Vec<String> = self
            .view
            .dirs()
            .into_iter()
            .filter(|d| !d.is_empty())
            .collect();
        let d = self.rng.pick(&dirs)?.clone();
        let (file, entry) = match self.rng.below(3) {
            0 => (".bazelignore", d.clone()),
            1 => (".gitignore", format!("{d}/")),
            _ => {
                let files = self.view.files();
                let f = self.rng.pick(&files)?.clone();
                let ext = base(&f).rsplit_once('.').map(|(_, e)| e.to_string())?;
                (".gitignore", format!("*.{ext}"))
            }
        };
        let text = self.view.read(file).unwrap_or_default();
        let sep = if text.is_empty() || text.ends_with('\n') {
            ""
        } else {
            "\n"
        };
        self.set(file.to_string(), Some(format!("{text}{sep}{entry}\n")));
        Some(format!("ignore-entry:{file}"))
    }

    fn garbage(&mut self) -> Option<String> {
        if self.rng.chance(30) {
            let files = self.build_files();
            let path = self.rng.pick(&files)?.clone();
            let text = self.view.read(&path)?;
            self.set(path, Some(format!("{text}\nfuzz_broken(\n")));
            return Some("garbage:build".into());
        }
        let lang = self.lang()?;
        let d = self.dir_for(lang);
        let (stem, suffix) = self.file_name(lang, &d);
        let path = self.fresh(&d, stem.as_deref(), &suffix)?;
        let content = match lang {
            Lang::Go => "packag broken\n\nimport (\n",
            Lang::Proto => "syntax = \"proto3\"\nmessage {\n",
            Lang::Python => "def broken(:\n    import\n",
            Lang::Js => "import { from ';\n",
            Lang::Cc => "#include \"unterminated\n#include <\n",
            Lang::Bzl => "load(\n",
        };
        self.set(path, Some(content.into()));
        Some(format!("garbage:{}", lang.name()))
    }

    /// Makes the run partial, as `aspect generate <dir>` runs it: lazy
    /// indexing, no recursion, on a directory below the root that holds a
    /// BUILD file or a source of an enabled language. Only where aspect-gazelle
    /// is the reference, once per step.
    fn partial_run(&mut self) -> Option<String> {
        if self.partial || self.repo.src.reference != "aspect-gazelle" {
            return None;
        }
        let dirs: BTreeSet<String> = self
            .view
            .files()
            .iter()
            .filter(|f| {
                let name = base(f);
                is_build_name(name)
                    || Lang::of_file(name).is_some_and(|l| self.repo.src.langs.contains(&l))
            })
            .map(|f| dir(f).to_string())
            .filter(|d| !d.is_empty())
            .collect();
        let d = self
            .rng
            .pick(&dirs.into_iter().collect::<Vec<_>>())?
            .clone();
        self.args = vec!["-index=lazy".into(), "-r=false".into(), d];
        Some("partial-run".into())
    }
}

/// Whether a line opens a rule call at the top level, such as `go_library(`.
fn is_rule_start(line: &str) -> bool {
    line.strip_suffix('(').is_some_and(|k| {
        !k.is_empty() && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') && k != "load"
    })
}

/// `text` without its line `i`.
fn remove_line(text: &str, i: usize) -> String {
    let mut out: Vec<&str> = text.lines().collect();
    out.remove(i);
    let mut s = out.join("\n");
    if text.ends_with('\n') && !s.is_empty() {
        s.push('\n');
    }
    s
}

/// A Go identifier from a directory name: invalid characters dropped, a
/// leading digit prefixed.
fn go_ident(name: &str) -> String {
    let mut s: String = name
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_')
        .collect::<String>()
        .to_lowercase();
    if s.is_empty() {
        s = "fuzz".into();
    }
    if s.starts_with(|c: char| c.is_ascii_digit()) {
        s.insert(0, 'p');
    }
    s
}

fn base_word(d: &str) -> String {
    go_ident(base(d))
}

/// A file's shape for an op label: its suffix after the first dot, or its
/// name when it is one generators treat specially.
fn file_shape(path: &str) -> String {
    let name = base(path);
    if [
        "__init__.py",
        "__main__.py",
        "conftest.py",
        "index.ts",
        "doc.go",
        "main.go",
    ]
    .contains(&name)
    {
        return name.to_string();
    }
    let lower = name.to_lowercase();
    for suffix in [
        "_test.go",
        ".spec.ts",
        ".test.js",
        "_test.py",
        "_test.cc",
        ".d.ts",
        "_linux.go",
    ] {
        if lower.ends_with(suffix) {
            return format!("*{suffix}");
        }
    }
    if lower.starts_with("test_") && lower.ends_with(".py") {
        return "test_*.py".into();
    }
    match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => format!("*.{ext}"),
        _ => "other".into(),
    }
}

/// A JS import specifier for `target` from a file in `from_dir`, with or
/// without its extension.
fn relative(from_dir: &str, target: &str, strip_ext: bool) -> String {
    let from: Vec<&str> = from_dir.split('/').filter(|c| !c.is_empty()).collect();
    let to: Vec<&str> = target.split('/').collect();
    let common = from.iter().zip(&to).take_while(|(a, b)| a == b).count();
    let mut parts: Vec<String> = Vec::new();
    for _ in common..from.len() {
        parts.push("..".into());
    }
    for c in &to[common..] {
        parts.push((*c).to_string());
    }
    let mut s = parts.join("/");
    if strip_ext
        && let Some((stem, _)) = s.rsplit_once('.')
        && !stem.ends_with('/')
    {
        s = stem.to_string();
    }
    if s.starts_with("..") {
        s
    } else {
        format!("./{s}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn fixture() -> (tempfile::TempDir, Source) {
        let tmp = tempfile::tempdir().unwrap();
        let w = |p: &str, s: &str| {
            let p = tmp.path().join(p);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, s).unwrap();
        };
        w("go.mod", "module example.com/m\n");
        w("BUILD.bazel", "# gazelle:prefix example.com/m\n");
        w(
            "a/BUILD.bazel",
            "go_library(\n    name = \"a\",\n    srcs = [\"a.go\"],\n    importpath = \"example.com/m/a\",\n    deps = [\n        \"//b\",\n    ],\n)\n",
        );
        w(
            "a/a.go",
            "package a\n\nimport (\n\t\"fmt\"\n\t\"example.com/m/b\"\n)\n",
        );
        w("b/b.go", "package b\n");
        w(
            "p/x.proto",
            "syntax = \"proto3\";\npackage p;\nimport \"q/y.proto\";\n",
        );
        let src = Source::load(
            tmp.path().to_path_buf(),
            &["go".into(), "proto".into(), "visibility".into()],
            "gazelle-v2",
            &mutate::scan(tmp.path()).unwrap(),
        )
        .unwrap();
        (tmp, src)
    }

    #[test]
    fn steps_replay_exactly_and_subsets_apply() {
        let (_tmp, src) = fixture();
        assert_eq!(src.pool(Lang::Go), ["example.com/m/b", "fmt"]);
        assert_eq!(src.go_local, ["example.com/m", "example.com/m/a"]);
        let info = KindInfo {
            mergeable: vec!["srcs".into()],
            resolve: vec!["deps".into()],
            ..KindInfo::default()
        };
        let kinds = BTreeMap::from([("go_library".to_string(), info)]);
        let hand = BTreeSet::new();
        let repo = Repo {
            src: &src,
            kinds: &kinds,
            hand_written: &hand,
        };
        let mut labels = BTreeSet::new();
        for step in 0..300 {
            let a = generate(&mut Rng::for_step(7, step, "r"), &repo, 4);
            let b = generate(&mut Rng::for_step(7, step, "r"), &repo, 4);
            assert_eq!(a, b);
            assert!(!a.is_empty() && a.len() <= 4, "step {step}: {a:?}");
            for op in &a {
                labels.insert(op.label.split(':').next().unwrap().to_string());
            }
            let all: Vec<&Op> = a.iter().collect();
            let applied = apply(&src, &all);
            assert!(
                applied.applied.iter().all(|a| *a),
                "step {step}: the whole step applies"
            );
            assert!(applied.args.is_empty(), "no partial run under gazelle-v2");
            for (path, content) in &applied.changes {
                assert!(!path.starts_with('/') && !path.contains("//"), "{path}");
                if content.is_none() {
                    assert!(src.files.contains(path));
                }
            }
            let _ = apply(&src, &all[1..]);
        }
        for kind in OP_KINDS.iter().map(|(k, _)| *k) {
            let aspect_gazelle_only = kind.starts_with("js-") || kind == "partial-run";
            assert_eq!(
                labels.contains(kind),
                !aspect_gazelle_only,
                "{kind}: {labels:?}"
            );
        }
    }

    fn js_fixture() -> (tempfile::TempDir, Source) {
        let tmp = tempfile::tempdir().unwrap();
        let w = |p: &str, s: &str| {
            let p = tmp.path().join(p);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, s).unwrap();
        };
        w("MODULE.bazel", "module(name = \"m\")\n");
        w(
            "package.json",
            r#"{"dependencies": {"jquery": "3", "@types/jquery": "3"}}"#,
        );
        w("BUILD.bazel", "");
        w(
            "lib/BUILD.bazel",
            "load(\"@aspect_rules_ts//ts:defs.bzl\", \"ts_project\")\n\nts_project(\n    name = \"lib\",\n    srcs = [\"index.ts\"],\n    assets = [\"logo.svg\"],\n)\n",
        );
        w(
            "lib/index.ts",
            "import \"./logo.svg\";\n\nexport const a = 1;\n",
        );
        w("lib/logo.svg", "<svg/>\n");
        w("app/main.ts", "import { a } from \"../lib\";\n");
        let src = Source::load(
            tmp.path().to_path_buf(),
            &["js".into()],
            "aspect-gazelle",
            &mutate::scan(tmp.path()).unwrap(),
        )
        .unwrap();
        (tmp, src)
    }

    #[test]
    fn js_ops_apply_where_aspect_gazelle_runs_js() {
        let (_tmp, src) = js_fixture();
        let kinds = BTreeMap::new();
        let hand = BTreeSet::new();
        let repo = Repo {
            src: &src,
            kinds: &kinds,
            hand_written: &hand,
        };
        let mut labels = BTreeSet::new();
        for step in 0..1500 {
            let ops = generate(&mut Rng::for_step(11, step, "js"), &repo, 4);
            assert_eq!(ops, generate(&mut Rng::for_step(11, step, "js"), &repo, 4));
            let all: Vec<&Op> = ops.iter().collect();
            let applied = apply(&src, &all);
            assert!(applied.applied.iter().all(|a| *a), "step {step}");
            assert!(
                ops.iter().filter(|o| !o.args.is_empty()).count() <= 1,
                "step {step}: one partial run at most"
            );
            for op in &ops {
                labels.insert(op.label.clone());
                if !op.label.starts_with("js-") {
                    continue;
                }
                for (path, content) in &op.edits {
                    let Some(text) = content else { continue };
                    let base_parses = op.bases.iter().any(|(p, b)| {
                        p == path
                            && b.as_ref()
                                .is_none_or(|b| bazel_starlark::parse(p, b).is_ok())
                    });
                    if is_build_name(base(path)) && base_parses {
                        assert!(
                            bazel_starlark::parse(path, text).is_ok(),
                            "step {step}: {} wrote a {path} that does not parse:\n{text}",
                            op.label
                        );
                    }
                }
            }
            if let Some(op) = ops.iter().find(|o| !o.args.is_empty()) {
                assert_eq!(op.args[..2], ["-index=lazy", "-r=false"]);
                assert_eq!(applied.args, op.args);
            }
        }
        let kinds: BTreeSet<&str> = labels
            .iter()
            .map(|l| l.split(':').next().unwrap())
            .collect();
        for kind in OP_KINDS
            .iter()
            .map(|(k, _)| *k)
            .filter(|k| k.starts_with("js-") || *k == "partial-run")
        {
            assert!(kinds.contains(kind), "{kind} never generated: {kinds:?}");
        }
        for pos in [
            "rule:rule-above",
            "rule:rule-close",
            "rule:rule-open",
            "srcs:attr-above",
            "assets:attr-suffix",
            "srcs:value-line",
            "assets:list-open",
            "srcs:entry",
        ] {
            assert!(
                labels
                    .iter()
                    .any(|l| l.starts_with(&format!("js-keep:{pos}"))),
                "no js-keep:{pos}: {labels:?}"
            );
        }
        for shape in [
            "glob-exclude-var",
            "list-select",
            "name",
            "parens",
            "glob-dotfiles",
        ] {
            assert!(
                labels
                    .iter()
                    .any(|l| l.starts_with("js-attr-value:") && l.ends_with(shape)),
                "no js-attr-value {shape}"
            );
        }
        for variant in ["identity-js", "chained", "same", "alias"] {
            assert!(
                labels
                    .iter()
                    .any(|l| l.starts_with(&format!("js-map-kind:{variant}"))),
                "no js-map-kind:{variant}"
            );
        }
        for shape in ["label", "non-ascii", "at-path", "dotfile", "braces"] {
            assert!(
                labels
                    .iter()
                    .any(|l| l.starts_with("js-package:") && l.ends_with(shape)),
                "no js-package {shape}"
            );
        }
        assert!(labels.contains("js-repo-name:labels"), "{labels:?}");
        assert!(labels.contains("js-import-spec:npm-dir:data"), "{labels:?}");
        assert!(
            labels.contains("js-import-spec:root-name:provided"),
            "{labels:?}"
        );
    }

    #[test]
    fn no_op_deletes_a_file_it_cannot_read_as_text() {
        let (tmp, _) = fixture();
        std::fs::write(tmp.path().join("b/bin.go"), b"package b\n\xff\xfe\n").unwrap();
        let src = Source::load(
            tmp.path().to_path_buf(),
            &["go".into(), "proto".into(), "visibility".into()],
            "gazelle-v2",
            &mutate::scan(tmp.path()).unwrap(),
        )
        .unwrap();
        let kinds = BTreeMap::new();
        let hand = BTreeSet::new();
        let repo = Repo {
            src: &src,
            kinds: &kinds,
            hand_written: &hand,
        };
        let mut removed = BTreeSet::new();
        for step in 0..400 {
            for op in generate(&mut Rng::for_step(3, step, "r"), &repo, 4) {
                for (path, content) in &op.edits {
                    if content.is_none() {
                        removed.insert(path.clone());
                    }
                }
            }
        }
        assert!(removed.contains("b/b.go"), "{removed:?}");
        assert!(!removed.contains("b/bin.go"), "{removed:?}");
    }

    #[test]
    fn python_directives_are_added_where_the_reference_knows_them() {
        let added = |reference: &str| {
            let tmp = tempfile::tempdir().unwrap();
            std::fs::write(tmp.path().join("BUILD.bazel"), "").unwrap();
            std::fs::create_dir(tmp.path().join("p")).unwrap();
            std::fs::write(tmp.path().join("p/a.py"), "import os\n").unwrap();
            let src = Source::load(
                tmp.path().to_path_buf(),
                &["python".into()],
                reference,
                &mutate::scan(tmp.path()).unwrap(),
            )
            .unwrap();
            let kinds = BTreeMap::new();
            let hand = BTreeSet::new();
            let repo = Repo {
                src: &src,
                kinds: &kinds,
                hand_written: &hand,
            };
            let mut keys = BTreeSet::new();
            for step in 0..3000 {
                for op in generate(&mut Rng::for_step(5, step, "r"), &repo, 4) {
                    if let Some(k) = op.label.strip_prefix("add-directive:") {
                        keys.insert(k.split_once(':').map_or(k, |(_, k)| k).to_string());
                    }
                }
            }
            keys
        };
        let both = [
            "python_include_ancestor_conftest",
            "python_generate_proto",
            "python_label_normalization",
            "python_generate_pyi_deps",
            "python_generate_pyi_srcs",
            "python_proto_naming_convention",
            "python_label_convention",
            "python_manifest_file_name",
        ];
        let v2 = added("gazelle-v2");
        for key in both.iter().chain(&["python_resolve_pytest_plugins"]) {
            assert!(v2.contains(*key), "{key}: {v2:?}");
        }
        let aspect = added("aspect-gazelle");
        for key in both {
            assert!(aspect.contains(key), "{key}: {aspect:?}");
        }
        assert!(
            !aspect.contains("python_resolve_pytest_plugins"),
            "{aspect:?}"
        );
    }

    #[test]
    fn helpers() {
        assert_eq!(relative("a/b", "a/c/x.ts", true), "../c/x");
        assert_eq!(relative("a", "a/x.ts", false), "./x.ts");
        assert_eq!(relative("", "x.d.ts", true), "./x.d");
        assert_eq!(go_ident("9-lives"), "p9lives");
        assert_eq!(go_ident("日本"), "fuzz");
        assert_eq!(file_shape("a/b_test.go"), "*_test.go");
        assert_eq!(file_shape("a/__init__.py"), "__init__.py");
        assert_eq!(file_shape("a/.hidden"), "other");
        assert!(is_rule_start("go_library(") && !is_rule_start("load(") && !is_rule_start("x"));
        assert_eq!(remove_line("a\nb\nc\n", 1), "a\nc\n");
    }
}
