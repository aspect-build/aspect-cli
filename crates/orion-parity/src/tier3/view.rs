//! What the fuzzer knows about a repository: its files at the pinned commit,
//! the languages its invocation enables, and pools of import specs harvested
//! from its own sources ([`Source`]); and the tree as a step's mutations leave
//! it ([`View`]), an overlay of changes on the checkout.
//!
//! Harvesting reads at most [`HARVEST_FILES`] files per language, chosen by a
//! fixed stride over the sorted list, so a large repository costs no more than
//! a small one and the pools are the same on every run.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};

use crate::tier2::mutate::BuildFile;

/// Files read per language to harvest import specs.
const HARVEST_FILES: usize = 1500;
/// Specs kept per pool.
const POOL_SIZE: usize = 400;
/// Bytes of a file the fuzzer reads; longer files are treated as unreadable.
const MAX_FILE: u64 = 256 * 1024;

/// A source language the fuzzer writes files in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Lang {
    Go,
    Proto,
    Python,
    Js,
    Cc,
    Bzl,
}

impl Lang {
    pub const ALL: [Lang; 6] = [
        Lang::Go,
        Lang::Proto,
        Lang::Python,
        Lang::Js,
        Lang::Cc,
        Lang::Bzl,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Lang::Go => "go",
            Lang::Proto => "proto",
            Lang::Python => "python",
            Lang::Js => "js",
            Lang::Cc => "cc",
            Lang::Bzl => "bzl",
        }
    }

    /// The language of an Orion language name, if the fuzzer writes it.
    pub fn of_orion(name: &str) -> Option<Lang> {
        Lang::ALL.into_iter().find(|l| l.name() == name)
    }

    /// The language a file belongs to, by its name.
    pub fn of_file(name: &str) -> Option<Lang> {
        let ext = name.rsplit_once('.').map(|(_, e)| e)?;
        Some(match ext {
            "go" => Lang::Go,
            "proto" => Lang::Proto,
            "py" | "pyi" => Lang::Python,
            "ts" | "tsx" | "js" | "jsx" | "mjs" | "cjs" | "mts" | "cts" => Lang::Js,
            "h" | "hh" | "hpp" | "hxx" | "c" | "cc" | "cpp" | "cxx" => Lang::Cc,
            "bzl" => Lang::Bzl,
            _ => return None,
        })
    }
}

/// A repository at its pinned commit, as the fuzzer sees it.
pub struct Source {
    pub pristine: PathBuf,
    /// Every regular file, relative to the root; `.git` and symlinks left out.
    pub files: BTreeSet<String>,
    /// The languages the repository's invocation enables that the fuzzer writes.
    pub langs: Vec<Lang>,
    /// The reference the repository settles against.
    pub reference: String,
    /// The BUILD files Gazelle reads at the pinned commit, with their inherited
    /// kind maps, by path.
    pub scan: BTreeMap<String, BuildFile>,
    /// Harvested import specs per language: Go import paths, proto import
    /// paths, Python import statements, JS module specifiers, C/C++ include
    /// specs with their delimiters, and Starlark load statements.
    pub pools: BTreeMap<Lang, Vec<String>>,
    /// Go import paths of the repository's own packages, from `importpath`
    /// attributes and the `go.mod` module path.
    pub go_local: Vec<String>,
    /// `go_package` options of the repository's proto files.
    pub go_packages: Vec<String>,
    /// npm package names of the root `package.json`.
    pub npm: Vec<String>,
    /// Labels in the repository's BUILD files, for hand edits of `deps`.
    pub labels: Vec<String>,
}

impl Source {
    pub fn load(
        pristine: PathBuf,
        languages: &[String],
        reference: &str,
        scan: &[BuildFile],
    ) -> Result<Source> {
        let mut files = BTreeSet::new();
        walk(&pristine, "", &mut files)?;
        let langs: Vec<Lang> = languages.iter().filter_map(|l| Lang::of_orion(l)).collect();
        let mut src = Source {
            pristine,
            files,
            langs,
            reference: reference.to_string(),
            scan: scan.iter().map(|f| (f.path.clone(), f.clone())).collect(),
            pools: BTreeMap::new(),
            go_local: Vec::new(),
            go_packages: Vec::new(),
            npm: Vec::new(),
            labels: Vec::new(),
        };
        src.harvest();
        Ok(src)
    }

    /// Reads a checkout file, or `None` when it is missing, too large or not
    /// UTF-8.
    pub fn read(&self, path: &str) -> Option<String> {
        let p = self.pristine.join(path);
        let meta = fs::metadata(&p).ok()?;
        if meta.len() > MAX_FILE {
            return None;
        }
        fs::read_to_string(p).ok()
    }

    fn harvest(&mut self) {
        let mut by_lang: BTreeMap<Lang, Vec<&String>> = BTreeMap::new();
        for f in &self.files {
            if let Some(l) = Lang::of_file(base(f)) {
                by_lang.entry(l).or_default().push(f);
            }
        }
        let mut pools: BTreeMap<Lang, BTreeSet<String>> = BTreeMap::new();
        let mut go_packages = BTreeSet::new();
        for (lang, list) in &by_lang {
            let stride = list.len().div_ceil(HARVEST_FILES).max(1);
            for f in list.iter().step_by(stride) {
                let Some(text) = self.read(f) else { continue };
                let pool = pools.entry(*lang).or_default();
                match lang {
                    Lang::Go => pool.extend(go_imports(&text)),
                    Lang::Proto => {
                        pool.extend(quoted_after(&text, "import "));
                        go_packages.extend(proto_go_package(&text));
                    }
                    Lang::Python => pool.extend(py_imports(&text)),
                    Lang::Js => pool.extend(
                        js_specs(&text)
                            .into_iter()
                            .filter(|s| !s.starts_with('.') && !s.starts_with('/')),
                    ),
                    Lang::Cc => pool.extend(cc_includes(&text)),
                    Lang::Bzl => pool.extend(
                        text.lines()
                            .filter(|l| l.starts_with("load(") && l.ends_with(')'))
                            .map(str::to_string),
                    ),
                }
            }
        }
        self.pools = pools
            .into_iter()
            .map(|(l, set)| (l, thin(set.into_iter().collect())))
            .collect();
        self.go_packages = thin(go_packages.into_iter().collect());

        let mut go_local = BTreeSet::new();
        let mut labels = BTreeSet::new();
        for path in self.scan.keys() {
            let Some(text) = self.read(path) else {
                continue;
            };
            for line in text.lines() {
                let t = line.trim();
                if let Some(rest) = t.strip_prefix("importpath = \"") {
                    go_local.extend(rest.split('"').next().map(str::to_string));
                }
                if let Some(s) = t.strip_prefix('"') {
                    let s = s.trim_end_matches(',').trim_end_matches('"');
                    if s.starts_with("//") || s.starts_with(':') || s.starts_with('@') {
                        labels.insert(s.to_string());
                    }
                }
            }
        }
        if let Some(text) = self.read("go.mod") {
            for line in text.lines() {
                if let Some(m) = line.strip_prefix("module ") {
                    go_local.insert(m.trim().trim_matches('"').to_string());
                }
            }
        }
        self.go_local = thin(go_local.into_iter().collect());
        self.labels = thin(labels.into_iter().collect());
        if let Some(text) = self.read("package.json")
            && let Ok(json) = serde_json::from_str::<serde_json::Value>(&text)
        {
            let mut npm = BTreeSet::new();
            for key in ["dependencies", "devDependencies", "peerDependencies"] {
                if let Some(deps) = json.get(key).and_then(|d| d.as_object()) {
                    npm.extend(deps.keys().cloned());
                }
            }
            self.npm = npm.into_iter().collect();
        }
    }

    pub fn pool(&self, lang: Lang) -> &[String] {
        self.pools.get(&lang).map_or(&[], Vec::as_slice)
    }
}

/// Every `POOL_SIZE`-th of a long sorted list, so pools stay small.
fn thin(items: Vec<String>) -> Vec<String> {
    let stride = items.len().div_ceil(POOL_SIZE).max(1);
    items.into_iter().step_by(stride).collect()
}

fn walk(root: &Path, rel: &str, out: &mut BTreeSet<String>) -> Result<()> {
    let dir = if rel.is_empty() {
        root.to_path_buf()
    } else {
        root.join(rel)
    };
    for entry in fs::read_dir(&dir).with_context(|| format!("reading {}", dir.display()))? {
        let entry = entry?;
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        let path = join(rel, &name);
        let ty = entry.file_type()?;
        if ty.is_dir() {
            if !(rel.is_empty() && name == ".git") {
                walk(root, &path, out)?;
            }
        } else if ty.is_file() {
            out.insert(path);
        }
    }
    Ok(())
}

/// `rel/name`, or `name` at the root.
pub fn join(rel: &str, name: &str) -> String {
    if rel.is_empty() {
        name.to_string()
    } else {
        format!("{rel}/{name}")
    }
}

/// The directory of a path, `""` for the root.
pub fn dir(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(d, _)| d)
}

/// The last component of a path.
pub fn base(path: &str) -> &str {
    path.rsplit_once('/').map_or(path, |(_, b)| b)
}

/// Whether a file name is one Gazelle reads as a BUILD file by default.
pub fn is_build_name(name: &str) -> bool {
    name == "BUILD.bazel" || name == "BUILD"
}

/// The repository as a step's mutations leave it: the checkout with `changes`
/// over it, a path to its new content or to `None` for a deletion.
pub struct View<'a> {
    pub src: &'a Source,
    pub changes: BTreeMap<String, Option<String>>,
}

impl<'a> View<'a> {
    pub fn new(src: &'a Source) -> View<'a> {
        View {
            src,
            changes: BTreeMap::new(),
        }
    }

    pub fn exists(&self, path: &str) -> bool {
        match self.changes.get(path) {
            Some(c) => c.is_some(),
            None => self.src.files.contains(path),
        }
    }

    pub fn read(&self, path: &str) -> Option<String> {
        match self.changes.get(path) {
            Some(c) => c.clone(),
            None if self.src.files.contains(path) => self.src.read(path),
            None => None,
        }
    }

    /// Records a write, or a deletion with `None`. Writing a checkout file's own
    /// content, or deleting a file the checkout lacks, leaves no change.
    pub fn set(&mut self, path: &str, content: Option<String>) {
        let pristine = self.src.files.contains(path);
        match &content {
            None if !pristine => {
                self.changes.remove(path);
            }
            Some(c) if pristine && self.src.read(path).as_deref() == Some(c.as_str()) => {
                self.changes.remove(path);
            }
            _ => {
                self.changes.insert(path.to_string(), content);
            }
        }
    }

    /// Every file, sorted.
    pub fn files(&self) -> Vec<String> {
        let mut out: BTreeSet<&String> = self
            .src
            .files
            .iter()
            .filter(|f| !matches!(self.changes.get(*f), Some(None)))
            .collect();
        out.extend(
            self.changes
                .iter()
                .filter(|(_, c)| c.is_some())
                .map(|(p, _)| p),
        );
        out.into_iter().cloned().collect()
    }

    /// Every directory holding a file, with its ancestors and the root, sorted.
    pub fn dirs(&self) -> Vec<String> {
        let mut out = BTreeSet::from([String::new()]);
        for f in self.files() {
            let mut d = dir(&f);
            while !d.is_empty() && out.insert(d.to_string()) {
                d = dir(d);
            }
        }
        out.into_iter().collect()
    }

    /// Whether `name` in directory `parent` would clash with an entry there on a
    /// case-insensitive file system.
    pub fn clashes(&self, parent: &str, name: &str) -> bool {
        let want = name.to_lowercase();
        let prefix = if parent.is_empty() {
            String::new()
        } else {
            format!("{parent}/")
        };
        self.files().iter().any(|f| {
            f.strip_prefix(&prefix)
                .map(|rest| rest.split('/').next().unwrap_or("").to_lowercase() == want)
                .unwrap_or(false)
        })
    }

    /// The BUILD file Gazelle reads in `d`: `BUILD.bazel`, else `BUILD`.
    pub fn build_file(&self, d: &str) -> Option<String> {
        ["BUILD.bazel", "BUILD"]
            .into_iter()
            .map(|n| join(d, n))
            .find(|p| self.exists(p))
    }
}

/// The import paths of a Go file's import declarations.
pub fn go_imports(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut block = false;
    for line in text.lines() {
        let t = line.trim();
        if block {
            if t.starts_with(')') {
                block = false;
            } else if let Some(s) = first_quoted(t) {
                out.push(s);
            }
        } else if t.starts_with("import (") {
            block = true;
        } else if t.starts_with("import ") {
            out.extend(first_quoted(t));
        } else if ["func ", "type ", "var ", "const "]
            .iter()
            .any(|k| line.starts_with(k))
        {
            break;
        }
    }
    out
}

/// A Go file's package name.
pub fn go_package(text: &str) -> Option<String> {
    text.lines()
        .find_map(|l| l.strip_prefix("package "))
        .and_then(|rest| rest.split_whitespace().next())
        .map(str::to_string)
}

/// A proto file's `go_package` option.
fn proto_go_package(text: &str) -> Option<String> {
    text.lines()
        .find(|l| l.trim_start().starts_with("option go_package"))
        .and_then(first_quoted)
}

/// A proto file's package.
pub fn proto_package(text: &str) -> Option<String> {
    text.lines()
        .find_map(|l| l.trim().strip_prefix("package "))
        .map(|p| p.trim_end_matches(';').trim().to_string())
}

/// Each quoted string that follows `keyword` at the start of a line.
fn quoted_after(text: &str, keyword: &str) -> Vec<String> {
    text.lines()
        .filter(|l| l.starts_with(keyword))
        .filter_map(first_quoted)
        .collect()
}

/// Single-line `import` and `from ... import` statements at the start of a line.
pub fn py_imports(text: &str) -> Vec<String> {
    text.lines()
        .filter(|l| {
            (l.starts_with("import ") || l.starts_with("from "))
                && !l.ends_with('(')
                && !l.ends_with('\\')
        })
        .map(|l| l.trim_end().to_string())
        .collect()
}

/// The module specifiers of a JS or TS file's single-line imports, exports and
/// `require` calls.
pub fn js_specs(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in text.lines() {
        let t = line.trim();
        if let Some(i) = t.find(" from ") {
            if t.starts_with("import ") || t.starts_with("export ") {
                out.extend(first_quoted(&t[i..]));
            }
        } else if t.starts_with("import '") || t.starts_with("import \"") {
            out.extend(first_quoted(t));
        } else if let Some(i) = t.find("require(") {
            out.extend(first_quoted(&t[i..]));
        }
    }
    out
}

/// The include specs of a C/C++ file, with their delimiters: `"a/b.h"` or
/// `<vector>`.
pub fn cc_includes(text: &str) -> Vec<String> {
    text.lines()
        .filter_map(|l| l.trim_start().strip_prefix("#include"))
        .map(|rest| rest.trim().to_string())
        .filter(|s| {
            (s.starts_with('"') && s[1..].contains('"')) || (s.starts_with('<') && s.contains('>'))
        })
        .collect()
}

/// The first string between double, single or back quotes.
fn first_quoted(s: &str) -> Option<String> {
    let start = s.find(['"', '\'', '`'])?;
    let q = s[start..].chars().next()?;
    let rest = &s[start + 1..];
    let end = rest.find(q)?;
    Some(rest[..end].to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn harvests_import_specs() {
        let go = "package a\n\nimport (\n\t\"fmt\"\n\tx \"example.com/x\"\n)\n\nimport \"os\"\n\nfunc f() {}\nimport \"late\"\n";
        assert_eq!(go_imports(go), ["fmt", "example.com/x", "os"]);
        assert_eq!(go_package(go).as_deref(), Some("a"));
        let js = "import a from './a';\nimport { b } from \"pkg/b\";\nimport 'side';\nconst c = require('c');\nexport * from \"./d\";\n";
        assert_eq!(js_specs(js), ["./a", "pkg/b", "side", "c", "./d"]);
        let py = "import os\nfrom a.b import (\n  c,\n)\nfrom x import y\n  import z\n";
        assert_eq!(py_imports(py), ["import os", "from x import y"]);
        let cc = "#include \"a/b.h\"\n#include <vector>\n# include <x\n";
        assert_eq!(cc_includes(cc), ["\"a/b.h\"", "<vector>"]);
        let proto = "syntax = \"proto3\";\npackage a.b;\noption go_package = \"example.com/a\";\nimport \"c.proto\";\n";
        assert_eq!(proto_package(proto).as_deref(), Some("a.b"));
        assert_eq!(proto_go_package(proto).as_deref(), Some("example.com/a"));
        assert_eq!(quoted_after(proto, "import "), ["c.proto"]);
    }

    #[test]
    fn views_overlay_the_checkout() {
        let tmp = tempfile::tempdir().unwrap();
        fs::create_dir_all(tmp.path().join("a/b")).unwrap();
        fs::write(tmp.path().join("a/b/x.go"), "package b\n").unwrap();
        fs::write(tmp.path().join("BUILD.bazel"), "").unwrap();
        let src =
            Source::load(tmp.path().to_path_buf(), &["go".into()], "gazelle-v2", &[]).unwrap();
        assert_eq!(src.langs, [Lang::Go]);
        let mut v = View::new(&src);
        assert!(v.exists("a/b/x.go"));
        v.set("a/b/x.go", Some("package b\n".into()));
        assert!(v.changes.is_empty());
        v.set("a/b/x.go", None);
        v.set("c/y.go", Some("package c\n".into()));
        assert_eq!(v.files(), ["BUILD.bazel", "c/y.go"]);
        assert_eq!(v.dirs(), ["", "c"]);
        v.set("c/y.go", None);
        assert_eq!(v.changes.len(), 1);
        assert!(v.clashes("", "build.BAZEL"));
        assert!(!v.clashes("", "a"));
        assert_eq!(v.build_file("").as_deref(), Some("BUILD.bazel"));
        assert_eq!(v.build_file("a"), None);
    }
}
