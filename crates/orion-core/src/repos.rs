//! The repository configuration Gazelle reads for its Go language's external
//! dependencies: the rules of the repo config file (`-repo_config`, else the
//! WORKSPACE file) that have a name, and its `# gazelle:repository`
//! directives, as Gazelle's `repo.ListRepositories` lists them. Languages see
//! them as `ctx.repos` in `configure`.
//!
//! A `repository` directive is `kind attr=value ...` and needs a `name`. When
//! two repositories share a name, a later one with another `prefix_dir` is
//! kept beside it (another Go module in the same Bazel repository), and one
//! from a directive replaces one from a rule or an earlier directive; two
//! rules of one name fail to load, as any BUILD file's do.
//! `repository_macro` directives, which point at `.bzl` macros declaring
//! more repositories, are not followed.

use std::path::Path;
use std::sync::Arc;

use bazel_starlark::IntoProfile;
#[cfg(test)]
use bazel_starlark::Buildtools;
use orion_axl::{AttrValue, ExprValue, RuleView};

use crate::rule::File;

/// The repositories of the repo config file at `path`; none when it does
/// not exist or is a directory.
pub fn load(path: &Path, profile: impl IntoProfile) -> Result<Vec<Arc<RuleView>>, String> {
    if !path.is_file() {
        return Ok(Vec::new());
    }
    let f = File::load(path, "", profile).map_err(|e| e.to_string())?;
    let mut repos: Vec<(RuleView, bool)> = Vec::new();
    let mut add = |repo: RuleView, from_directive: bool| -> Result<(), String> {
        if repo.name.is_empty() {
            return Ok(());
        }
        let prefix_dir = |r: &RuleView| match r.attrs.iter().find(|(k, _)| k == "prefix_dir").map(|(_, v)| v) {
            Some(AttrValue::String(s)) => s.clone(),
            Some(AttrValue::Expr(e)) => crate::rule::string_value(e.expr()).unwrap_or_default(),
            _ => String::new(),
        };
        match repos.iter().position(|(r, _)| r.name == repo.name) {
            Some(i) if prefix_dir(&repos[i].0) != prefix_dir(&repo) => repos.push((repo, from_directive)),
            Some(i) => {
                if repos[i].1 && !from_directive {
                    return Ok(());
                }
                repos[i] = (repo, from_directive);
            }
            None => repos.push((repo, from_directive)),
        }
        Ok(())
    };
    for r in &f.rules {
        let attrs = r
            .attr_keys()
            .into_iter()
            .map(|k| {
                let e = r.attr(&k).cloned().expect("a listed key is an attribute");
                (k, AttrValue::Expr(ExprValue::new(e)))
            })
            .collect();
        add(
            RuleView {
                kind: r.kind().to_owned(),
                name: r.name(),
                index: r.index(),
                attrs,
                ..RuleView::default()
            },
            false,
        )?;
    }
    for d in f.directives.iter().filter(|d| d.key == "repository") {
        let vals: Vec<&str> = d.value.split_whitespace().collect();
        if vals.len() < 2 {
            return Err(format!(
                "failure parsing repository: {}, expected repository kind and attributes",
                d.value
            ));
        }
        let mut view = RuleView {
            kind: vals[0].to_owned(),
            ..RuleView::default()
        };
        for val in &vals[1..] {
            let Some((k, v)) = val.split_once('=') else {
                return Err(format!(
                    "failure parsing repository: {}, expected format for attributes is attr1_name=attr1_value",
                    d.value
                ));
            };
            if k == "name" {
                view.name = v.to_owned();
            }
            match view.attrs.iter_mut().find(|(key, _)| key == k) {
                Some(slot) => slot.1 = AttrValue::String(v.to_owned()),
                None => view.attrs.push((k.to_owned(), AttrValue::String(v.to_owned()))),
            }
        }
        if view.name.is_empty() {
            return Err(format!(
                "failure parsing repository: {}, expected a name attribute for the given repository",
                d.value
            ));
        }
        add(view, true)?;
    }
    Ok(repos.into_iter().map(|(r, _)| Arc::new(r)).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn attr(r: &RuleView, key: &str) -> String {
        match r.attrs.iter().find(|(k, _)| k == key).map(|(_, v)| v) {
            Some(AttrValue::String(s)) => s.clone(),
            Some(AttrValue::Expr(e)) => crate::rule::string_value(e.expr()).unwrap(),
            _ => String::new(),
        }
    }

    #[test]
    fn lists_rules_and_repository_directives() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("WORKSPACE");
        std::fs::write(
            &ws,
            "go_repository(name = \"a\", importpath = \"example.com/a\")\nhttp_archive(name = \"b\")\nfoo()\n\
             # gazelle:repository go_repository name=a importpath=example.com/a2\n\
             # gazelle:repository go_repository name=c importpath=example.com/c build_naming_convention=import\n",
        )
        .unwrap();
        let repos = load(&ws, Buildtools::default()).unwrap();
        let names: Vec<&str> = repos.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, vec!["a", "b", "c"]);
        assert_eq!(attr(&repos[0], "importpath"), "example.com/a2");
        assert_eq!(repos[1].kind, "http_archive");
        assert_eq!(attr(&repos[2], "build_naming_convention"), "import");
        assert!(load(&dir.path().join("missing"), Buildtools::default()).unwrap().is_empty());
    }

    #[test]
    fn duplicates_follow_gazelle() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("WORKSPACE");
        std::fs::write(&ws, "go_repository(name = \"a\")\ngo_repository(name = \"a\")\n").unwrap();
        assert!(load(&ws, Buildtools::default()).is_err());
        std::fs::write(
            &ws,
            "go_repository(name = \"a\")\n# gazelle:repository go_repository name=a prefix_dir=x\n",
        )
        .unwrap();
        assert_eq!(load(&ws, Buildtools::default()).unwrap().len(), 2);
    }
}
