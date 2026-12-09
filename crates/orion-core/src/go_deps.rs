//! The Go repository configuration bazel-gazelle's `go_deps` module extension
//! writes under Bzlmod, rebuilt from the files the root module names.
//!
//! Under Bzlmod, bazel-gazelle's runner passes Gazelle `-repo_config` naming a
//! file the `go_deps` extension generates: one `go_repository` per Go module the
//! build uses. Gazelle resolves external Go imports through it; without it, it
//! guesses module roots and repository names from the import path. [`config`]
//! writes the same repositories, as `# gazelle:repository` directives, from what
//! `MODULE.bazel` declares on a `go_deps` extension (`use_extension(
//! "@gazelle//:extensions.bzl", "go_deps")`, under any apparent name of
//! bazel-gazelle), following its `include()`s:
//!
//! - every module the `go.mod` files of `go_deps.from_file(go_mod = ...)` and
//!   of the `use`d directories of `go_deps.from_file(go_work = ...)` require,
//!   and every `go_deps.module(path = ...)`, less the modules those files
//!   declare themselves, each named as `go_deps` names it ([`repo_name`]);
//! - with the `go_naming_convention` of a `go_deps.gazelle_override` for the
//!   module as its `build_naming_convention`.
//!
//! `go_deps` also lists the Go modules that Bazel modules provide themselves,
//! through a non-dev `go_deps.from_file` in their own `MODULE.bazel`, with the
//! Bazel module's name as `module_name`; Gazelle names their repositories by
//! the root module's apparent name for that `bazel_dep`. Those `MODULE.bazel`
//! files are not in the repository, so [`BAZEL_GO_MODULES`] lists the ones
//! known, read from their own `MODULE.bazel`, and each is written when the root
//! module has a `bazel_dep` on it.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use starlark_cst::Expr;

/// Bazel modules that provide a Go module through a non-dev `go_deps.from_file`
/// in their `MODULE.bazel`, and that module's path: bazel-gazelle (v0.54.0,
/// `go_work = "//:go.work"`), rules_go (v0.59.0, `go_mod = "//:go.mod"`) and
/// grpc-gateway (v2.31.0, `go_mod = ":go.mod"`).
pub const BAZEL_GO_MODULES: &[(&str, &str)] = &[
    ("gazelle", "github.com/bazelbuild/bazel-gazelle"),
    (
        "grpc_ecosystem_grpc_gateway",
        "github.com/grpc-ecosystem/grpc-gateway/v2",
    ),
    ("rules_go", "github.com/bazelbuild/rules_go"),
];

/// The repository configuration of the repository at `root` and the files it
/// was read from.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct GoDeps {
    /// The `# gazelle:repository go_repository ...` directives, one per line.
    pub config: String,
    /// Every file read, absolute: `MODULE.bazel`, the files it includes, and
    /// the `go.mod` and `go.work` files they name.
    pub files: Vec<PathBuf>,
}

/// What the module files declare on `go_deps`.
#[derive(Default)]
struct Declared {
    go_mods: Vec<String>,
    modules: Vec<String>,
    conventions: BTreeMap<String, String>,
    bazel_deps: Vec<String>,
}

/// The `go_deps` repository configuration of the repository at `root`; empty
/// when it has no `MODULE.bazel`. Fails when a file the module files name
/// cannot be read or parsed.
pub fn config(root: &Path) -> Result<GoDeps> {
    let mut out = GoDeps::default();
    if !root.join("MODULE.bazel").is_file() {
        return Ok(out);
    }
    let mut declared = Declared::default();
    let mut proxies = BTreeSet::new();
    read_module_file(
        root,
        "MODULE.bazel",
        &mut declared,
        &mut proxies,
        &mut out.files,
    )?;
    let mut own = Vec::new();
    let mut required = BTreeSet::new();
    for go_mod in &declared.go_mods {
        let path = root.join(go_mod);
        let text = fs::read_to_string(&path)
            .with_context(|| format!("reading {go_mod}, which MODULE.bazel names"))?;
        out.files.push(path);
        let parsed = parse_go_mod(&text);
        own.extend(parsed.module);
        required.extend(parsed.require);
    }
    required.extend(declared.modules.iter().cloned());
    let provided: Vec<(&str, &str)> = BAZEL_GO_MODULES
        .iter()
        .copied()
        .filter(|(module, _)| declared.bazel_deps.iter().any(|d| d == module))
        .collect();
    for (module, path) in &provided {
        out.config.push_str(&format!(
            "# gazelle:repository go_repository name=@{module}+ importpath={path} module_name={module}\n"
        ));
    }
    for path in required
        .iter()
        .filter(|p| !own.contains(p) && !provided.iter().any(|(_, bp)| bp == p))
    {
        out.config.push_str(&format!(
            "# gazelle:repository go_repository name={} importpath={path}",
            repo_name(path)
        ));
        if let Some(c) = declared.conventions.get(path) {
            out.config
                .push_str(&format!(" build_naming_convention={c}"));
        }
        out.config.push('\n');
    }
    Ok(out)
}

/// Reads the module file `rel` and the files it includes into `declared`;
/// `proxies` are the names bound to a `go_deps` extension so far.
fn read_module_file(
    root: &Path,
    rel: &str,
    declared: &mut Declared,
    proxies: &mut BTreeSet<String>,
    files: &mut Vec<PathBuf>,
) -> Result<()> {
    let path = root.join(rel);
    let text = fs::read_to_string(&path).with_context(|| format!("reading {rel}"))?;
    files.push(path);
    let f = bazel_starlark::parse(rel, &text).map_err(|e| anyhow::anyhow!("{rel}: {e}"))?;
    for stmt in &f.file.stmts {
        if let Expr::Assign(a) = stmt
            && let Expr::Ident(lhs) = &a.lhs
            && let Some(call) = a.rhs.as_call()
            && call.function_name().as_deref() == Some("use_extension")
        {
            let args: Vec<&str> = call.positional().filter_map(Expr::as_str).collect();
            if args.len() == 2 && args[0].ends_with("//:extensions.bzl") && args[1] == "go_deps" {
                proxies.insert(lhs.name.clone());
            }
            continue;
        }
        let Some(call) = stmt.as_call() else {
            continue;
        };
        let Some(name) = call.function_name() else {
            continue;
        };
        if name == "bazel_dep" {
            if let Some(dep) = call.kwarg("name").and_then(Expr::as_str) {
                declared.bazel_deps.push(dep.to_owned());
            }
            continue;
        }
        if name == "include" {
            if let Some(label) = call.positional().next().and_then(Expr::as_str) {
                read_module_file(root, &label_path(label), declared, proxies, files)?;
            }
            continue;
        }
        let Some((proxy, method)) = name.split_once('.') else {
            continue;
        };
        if !proxies.contains(proxy) {
            continue;
        }
        match method {
            "from_file" => {
                if let Some(label) = call.kwarg("go_mod").and_then(Expr::as_str) {
                    declared.go_mods.push(label_path(label));
                }
                if let Some(label) = call.kwarg("go_work").and_then(Expr::as_str) {
                    let work = label_path(label);
                    let dir = Path::new(&work)
                        .parent()
                        .unwrap_or(Path::new(""))
                        .to_path_buf();
                    let path = root.join(&work);
                    let text = fs::read_to_string(&path)
                        .with_context(|| format!("reading {work}, which MODULE.bazel names"))?;
                    files.push(path);
                    for used in go_work_uses(&text) {
                        let p = dir.join(used.trim_start_matches("./")).join("go.mod");
                        declared.go_mods.push(p.to_string_lossy().into_owned());
                    }
                }
            }
            "module" => {
                if let Some(path) = call.kwarg("path").and_then(Expr::as_str) {
                    declared.modules.push(path.to_owned());
                }
            }
            "gazelle_override" => {
                let Some(path) = call.kwarg("path").and_then(Expr::as_str) else {
                    continue;
                };
                if let Some(Expr::List(l)) = call.kwarg("directives") {
                    for d in l.list.iter().filter_map(Expr::as_str) {
                        if let Some(c) = d.strip_prefix("gazelle:go_naming_convention ") {
                            declared
                                .conventions
                                .insert(path.to_owned(), c.trim().to_owned());
                        }
                    }
                }
            }
            _ => {}
        }
    }
    Ok(())
}

/// `//pkg:name` (or `//:name`, `:name`) as a path relative to the root.
pub(crate) fn label_path(label: &str) -> String {
    let rest = label.trim_start_matches('@').trim_start_matches("//");
    let rest = rest.strip_prefix(':').unwrap_or(rest);
    match rest.split_once(':') {
        Some(("", n)) => n.to_owned(),
        Some((p, n)) => format!("{p}/{n}"),
        None => rest.to_owned(),
    }
}

/// go_deps' `_repo_name`: the host's labels reversed, then the path, joined
/// with `_`, every non-alphanumeric character `_`, lowercased.
pub fn repo_name(importpath: &str) -> String {
    let mut parts = importpath.split('/');
    let host = parts.next().unwrap_or("");
    let mut segments: Vec<&str> = host.split('.').rev().collect();
    segments.extend(parts);
    segments
        .join("_")
        .chars()
        .map(|c| {
            if c.is_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect()
}

#[derive(Debug, Default, PartialEq, Eq)]
struct GoMod {
    module: Option<String>,
    require: Vec<String>,
}

/// The `module` path and `require`d module paths of a `go.mod`.
fn parse_go_mod(text: &str) -> GoMod {
    let mut out = GoMod::default();
    let mut block: Option<String> = None;
    for line in text.lines() {
        let line = line.split("//").next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        let words: Vec<&str> = line.split_whitespace().collect();
        if let Some(b) = &block {
            if line == ")" {
                block = None;
            } else if b == "require" {
                out.require.push(unquote(words[0]));
            }
            continue;
        }
        match words.as_slice() {
            [kw, "("] => block = Some((*kw).to_owned()),
            ["module", path, ..] => out.module = Some(unquote(path)),
            ["require", path, ..] => out.require.push(unquote(path)),
            _ => {}
        }
    }
    out
}

/// The directories a `go.work` `use`s.
fn go_work_uses(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut in_use = false;
    for line in text.lines() {
        let line = line.split("//").next().unwrap_or("").trim();
        if in_use {
            if line == ")" {
                in_use = false;
            } else if !line.is_empty() {
                out.push(unquote(line));
            }
            continue;
        }
        match line.split_whitespace().collect::<Vec<_>>().as_slice() {
            ["use", "("] => in_use = true,
            ["use", dir] => out.push(unquote(dir)),
            _ => {}
        }
    }
    out
}

fn unquote(s: &str) -> String {
    s.trim_matches('"').trim_matches('`').to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_repositories_as_go_deps_does() {
        assert_eq!(
            repo_name("github.com/Foo-Bar/baz.v2"),
            "com_github_foo_bar_baz_v2"
        );
        assert_eq!(repo_name("golang.org/x/sys"), "org_golang_x_sys");
    }

    #[test]
    fn writes_a_directive_per_required_module() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::write(
            root.join("MODULE.bazel"),
            r#"bazel_dep(name = "rules_go", version = "0.59.0")
deps = use_extension("@bazel_gazelle//:extensions.bzl", "go_deps")
deps.from_file(go_work = "//:go.work")
deps.gazelle_override(path = "golang.org/x/sys", directives = ["gazelle:go_naming_convention import_alias"])
include("//tools:go.MODULE.bazel")
other = use_extension("//:other.bzl", "go_deps")
other.module(path = "example.com/ignored")
"#,
        )
        .unwrap();
        fs::create_dir(root.join("tools")).unwrap();
        fs::write(
            root.join("tools/go.MODULE.bazel"),
            "deps.module(path = \"example.com/declared\", version = \"v1.0.0\", sum = \"h1:x\")\n",
        )
        .unwrap();
        fs::write(root.join("go.work"), "go 1.22\n\nuse (\n\t.\n\t./sub\n)\n").unwrap();
        fs::write(
            root.join("go.mod"),
            "module example.com/m\n\nrequire (\n\tgolang.org/x/sys v0.1.0 // indirect\n\texample.com/m/sub v0.0.0\n\tgithub.com/bazelbuild/rules_go v0.59.0\n)\n",
        )
        .unwrap();
        fs::create_dir(root.join("sub")).unwrap();
        fs::write(
            root.join("sub/go.mod"),
            "module example.com/m/sub\n\nrequire github.com/a/b v1.0.0\n",
        )
        .unwrap();
        let got = config(root).unwrap();
        assert_eq!(
            got.config,
            "# gazelle:repository go_repository name=@rules_go+ importpath=github.com/bazelbuild/rules_go module_name=rules_go\n\
             # gazelle:repository go_repository name=com_example_declared importpath=example.com/declared\n\
             # gazelle:repository go_repository name=com_github_a_b importpath=github.com/a/b\n\
             # gazelle:repository go_repository name=org_golang_x_sys importpath=golang.org/x/sys build_naming_convention=import_alias\n"
        );
        let files: Vec<String> = got
            .files
            .iter()
            .map(|f| f.strip_prefix(root).unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            files,
            [
                "MODULE.bazel",
                "go.work",
                "tools/go.MODULE.bazel",
                "go.mod",
                "sub/go.mod"
            ]
        );
    }

    #[test]
    fn a_repository_without_a_module_file_has_none() {
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(config(tmp.path()).unwrap(), GoDeps::default());
    }

    #[test]
    fn a_go_mod_that_is_not_there_fails_the_config() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(
            tmp.path().join("MODULE.bazel"),
            "go_deps = use_extension(\"@gazelle//:extensions.bzl\", \"go_deps\")\ngo_deps.from_file(go_mod = \"//:go.mod\")\n",
        )
        .unwrap();
        let err = config(tmp.path()).unwrap_err();
        assert!(format!("{err:#}").contains("reading go.mod, which MODULE.bazel names"));
    }
}
