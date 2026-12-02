//! Generator inputs a Bazel build would hand the reference, rebuilt from the
//! repository's own files.
//!
//! Under Bzlmod, bazel-gazelle's runner passes `-repo_config` naming the file
//! the `go_deps` module extension writes from the root module's `go.mod` (or
//! `go.work`): one `# gazelle:repository go_repository name=... importpath=...`
//! directive per Go module the build uses. Gazelle resolves external Go imports
//! through it; without it, it guesses module roots and repository names from
//! the import path. [`go_repository_config`] writes the same directives from the
//! files `MODULE.bazel` names in `go_deps.from_file(go_mod = ..., go_work = ...)`:
//! every `require`d module, each named as `go_deps` names it, with the
//! `go_naming_convention` of a `go_deps.gazelle_override` for it.
//!
//! `go_deps` also lists the Go modules that Bazel modules provide themselves,
//! through a non-dev `go_deps.from_file` in their own `MODULE.bazel`, with the
//! Bazel module's name as `module_name`; Gazelle names their repositories by the
//! root module's apparent name for that `bazel_dep`. Those modules are not in the
//! repository, so [`BAZEL_GO_MODULES`] lists the ones the corpus depends on,
//! read from their own `MODULE.bazel`, and each is written when the root `MODULE.bazel` has a
//! `bazel_dep` on it.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use anyhow::{Context, Result};
use bazel_starlark::starlark_cst::Expr;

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

/// The `-repo_config` file for the repository at `root`.
pub fn go_repository_config(root: &Path) -> Result<String> {
    let module = root.join("MODULE.bazel");
    if !module.is_file() {
        return Ok(String::new());
    }
    let text = fs::read_to_string(&module)?;
    let f = bazel_starlark::parse("MODULE.bazel", &text)
        .map_err(|e| anyhow::anyhow!("MODULE.bazel: {e}"))?;
    let mut go_mods = Vec::new();
    let mut conventions = BTreeMap::new();
    let mut bazel_deps = Vec::new();
    for call in f.file.calls() {
        if call.function_name().as_deref() == Some("bazel_dep")
            && let Some(name) = call.kwarg("name").and_then(Expr::as_str)
        {
            bazel_deps.push(name.to_string());
        }
        let Some(name) = call.function_name() else {
            continue;
        };
        let method = name.rsplit('.').next().unwrap_or("");
        match method {
            "from_file" => {
                if let Some(label) = call.kwarg("go_mod").and_then(Expr::as_str) {
                    go_mods.push(label_path(label));
                }
                if let Some(label) = call.kwarg("go_work").and_then(Expr::as_str) {
                    let work = label_path(label);
                    let dir = Path::new(&work)
                        .parent()
                        .unwrap_or(Path::new(""))
                        .to_path_buf();
                    let text = fs::read_to_string(root.join(&work))
                        .with_context(|| format!("reading {work}"))?;
                    for used in go_work_uses(&text) {
                        let p = dir.join(used.trim_start_matches("./")).join("go.mod");
                        go_mods.push(p.to_string_lossy().into_owned());
                    }
                }
            }
            "gazelle_override" => {
                let Some(path) = call.kwarg("path").and_then(Expr::as_str) else {
                    continue;
                };
                if let Some(Expr::List(l)) = call.kwarg("directives") {
                    for d in l.list.iter().filter_map(Expr::as_str) {
                        if let Some(c) = d.strip_prefix("gazelle:go_naming_convention ") {
                            conventions.insert(path.to_string(), c.trim().to_string());
                        }
                    }
                }
            }
            _ => {}
        }
    }
    let mut own = Vec::new();
    let mut required = BTreeMap::new();
    for go_mod in &go_mods {
        let text = fs::read_to_string(root.join(go_mod))
            .with_context(|| format!("reading {go_mod}, which MODULE.bazel names"))?;
        let parsed = parse_go_mod(&text);
        own.extend(parsed.module);
        for path in parsed.require {
            required.insert(path, ());
        }
    }
    let mut out = String::new();
    let provided: Vec<(&str, &str)> = BAZEL_GO_MODULES
        .iter()
        .copied()
        .filter(|(module, _)| bazel_deps.iter().any(|d| d == module))
        .collect();
    for (module, path) in &provided {
        out.push_str(&format!(
            "# gazelle:repository go_repository name=@{module}+ importpath={path} module_name={module}\n"
        ));
    }
    for path in required
        .keys()
        .filter(|p| !own.contains(p) && !provided.iter().any(|(_, bp)| bp == p))
    {
        out.push_str(&format!(
            "# gazelle:repository go_repository name={} importpath={path}",
            repo_name(path)
        ));
        if let Some(c) = conventions.get(path) {
            out.push_str(&format!(" build_naming_convention={c}"));
        }
        out.push('\n');
    }
    Ok(out)
}

/// `//pkg:name` (or `//:name`, `:name`) as a path relative to the root.
fn label_path(label: &str) -> String {
    let rest = label.trim_start_matches('@').trim_start_matches("//");
    let rest = rest.strip_prefix(':').unwrap_or(rest);
    match rest.split_once(':') {
        Some(("", n)) => n.to_string(),
        Some((p, n)) => format!("{p}/{n}"),
        None => rest.to_string(),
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
            [kw, "("] => block = Some(kw.to_string()),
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
    s.trim_matches('"').trim_matches('`').to_string()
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
go_deps = use_extension("@gazelle//:extensions.bzl", "go_deps")
go_deps.from_file(go_work = "//:go.work")
go_deps.gazelle_override(path = "golang.org/x/sys", directives = ["gazelle:go_naming_convention import_alias"])
"#,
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
        assert_eq!(
            go_repository_config(root).unwrap(),
            "# gazelle:repository go_repository name=@rules_go+ importpath=github.com/bazelbuild/rules_go module_name=rules_go\n\
             # gazelle:repository go_repository name=com_github_a_b importpath=github.com/a/b\n\
             # gazelle:repository go_repository name=org_golang_x_sys importpath=golang.org/x/sys build_naming_convention=import_alias\n"
        );
    }
}
