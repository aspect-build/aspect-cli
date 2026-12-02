//! The repository configuration Gazelle reads for its Go language's external
//! dependencies: the rules of the repo config file (`-repo_config`; under
//! Bzlmod, by default, the one [`crate::go_deps`] rebuilds; else the
//! WORKSPACE file) that have a name, its `# gazelle:repository` directives,
//! and the repositories of the macros its `# gazelle:repository_macro`
//! directives name, as Gazelle's `repo.ListRepositories` lists them.
//! Languages see them as `ctx.repos` in `configure`.
//!
//! A `repository` directive is `kind attr=value ...` and needs a `name`. A
//! `repository_macro` directive is `file%def`: the rules called in the body
//! of the function `def` of the `.bzl` file at `file` (relative to the repo
//! config file's directory) and the `repository` directives in that body.
//! With a `+` before `file`, a call without a name to a function loaded from
//! another file reads that function's repositories too, one level deep.
//!
//! When two repositories share a name, a later one with another `prefix_dir`
//! is kept beside it (another Go module in the same Bazel repository), one
//! from a directive replaces one from a rule or an earlier directive, and two
//! rules are an error.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[cfg(test)]
use bazel_starlark::Buildtools;
use bazel_starlark::{IntoProfile, Profile};
use orion_axl::{AttrValue, ExprValue, RuleView};

use crate::directive::Directive;
use crate::rule::{File, Load, Rule};
use crate::walk;

/// The repositories of the repo config file at `path`; none when it does
/// not exist or is a directory.
pub fn load(path: &Path, profile: impl IntoProfile) -> Result<Vec<Arc<RuleView>>, String> {
    if !path.is_file() {
        return Ok(Vec::new());
    }
    let profile = profile.into_profile();
    let f = File::load(path, "", &profile).map_err(|e| e.to_string())?;
    from_file(path, f, profile)
}

/// The repositories of `data`, read as a repo config file at `path`, whose
/// directory `repository_macro` paths are relative to.
pub fn load_data(
    path: &Path,
    data: Vec<u8>,
    profile: impl IntoProfile,
) -> Result<Vec<Arc<RuleView>>, String> {
    let profile = profile.into_profile();
    let f = File::from_data_with(path, "", data, &profile).map_err(|e| e.to_string())?;
    from_file(path, f, profile)
}

fn from_file(path: &Path, f: File, profile: Arc<Profile>) -> Result<Vec<Arc<RuleView>>, String> {
    let mut l = Loader {
        root: path.parent().map(Path::to_owned).unwrap_or_default(),
        profile,
        repos: Vec::new(),
        visited: HashSet::new(),
    };
    for r in &f.rules {
        l.add(view(r), false)?;
    }
    l.add_directives(&f.directives)?;
    for d in f.directives.iter().filter(|d| d.key == "repository_macro") {
        let macro_ = parse_macro_directive(&d.value)?;
        l.load_macro(&macro_)?;
    }
    Ok(l.repos.into_iter().map(|(r, _)| Arc::new(r)).collect())
}

/// A `repository_macro`: Gazelle's `RepoMacro`.
struct Macro {
    path: String,
    def_name: String,
    /// Whether calls to loaded macros are followed (a `+` before the path).
    leveled: bool,
}

/// `ParseRepositoryMacroDirective`.
fn parse_macro_directive(value: &str) -> Result<Macro, String> {
    let vals: Vec<&str> = value.split('%').collect();
    if vals.len() != 2 {
        return Err(format!(
            "Failure parsing repository_macro: {value}, expected format is macroFile%defName"
        ));
    }
    let f = vals[0];
    if f.starts_with("..") {
        return Err(format!(
            "Failure parsing repository_macro: {value}, macro file path {f} should not start with \"..\""
        ));
    }
    Ok(Macro {
        path: f.strip_prefix('+').unwrap_or(f).to_owned(),
        def_name: vals[1].to_owned(),
        leveled: f.starts_with('+'),
    })
}

/// Gazelle's repository `loader`: the repositories so far, each with whether
/// a directive declared it, and the macros read.
struct Loader {
    root: PathBuf,
    profile: Arc<Profile>,
    repos: Vec<(RuleView, bool)>,
    visited: HashSet<(PathBuf, String)>,
}

impl Loader {
    fn add(&mut self, repo: RuleView, from_directive: bool) -> Result<(), String> {
        if repo.name.is_empty() {
            return Ok(());
        }
        match self.repos.iter().position(|(r, _)| r.name == repo.name) {
            Some(i) if prefix_dir(&self.repos[i].0) != prefix_dir(&repo) => {
                self.repos.push((repo, from_directive))
            }
            Some(i) => {
                let existing = self.repos[i].1;
                if !existing && !from_directive {
                    return Err(format!("found duplicate repo {:?}", repo.name));
                }
                if existing && !from_directive {
                    return Ok(());
                }
                self.repos[i] = (repo, from_directive);
            }
            None => self.repos.push((repo, from_directive)),
        }
        Ok(())
    }

    /// The `repository` directives among `directives` (`loadExtraRepos`).
    fn add_directives(&mut self, directives: &[Directive]) -> Result<(), String> {
        for d in directives.iter().filter(|d| d.key == "repository") {
            self.add(parse_repository_directive(&d.value)?, true)?;
        }
        Ok(())
    }

    /// `loadRepositoriesFromMacro`: each function of each file is read once.
    fn load_macro(&mut self, m: &Macro) -> Result<(), String> {
        let f = self.root.join(walk::clean(&m.path).trim_start_matches('/'));
        if !self.visited.insert((f.clone(), m.def_name.clone())) {
            return Ok(());
        }
        let file = File::load_macro(&f, &m.def_name, &self.profile).map_err(|e| {
            format!(
                "failed to load {} in repoRoot {}: {e}",
                f.display(),
                self.root.display()
            )
        })?;
        let mut loads: BTreeMap<String, &Load> = BTreeMap::new();
        for load in &file.loads {
            for sym in load.symbols() {
                loads.insert(sym, load);
            }
        }
        for r in &file.rules {
            if !r.name().is_empty() {
                self.add(view(r), false)?;
                continue;
            }
            if !m.leveled {
                continue;
            }
            let Some(load) = loads.get(r.kind()) else {
                continue;
            };
            let path = walk::clean(load.name()).replacen(':', "/", 1);
            let def_name = load.unalias(r.kind()).unwrap_or_default();
            self.load_macro(&Macro {
                path,
                def_name,
                leveled: false,
            })?;
        }
        self.add_directives(&file.directives)
    }
}

/// A repository rule as languages see it.
fn view(r: &Rule) -> RuleView {
    let attrs = r
        .attr_keys()
        .into_iter()
        .map(|k| {
            let e = r.attr(&k).cloned().expect("a listed key is an attribute");
            (k, AttrValue::Expr(ExprValue::new(e)))
        })
        .collect();
    RuleView {
        kind: r.kind().to_owned(),
        name: r.name(),
        index: r.index(),
        attrs,
        ..RuleView::default()
    }
}

fn prefix_dir(r: &RuleView) -> String {
    match r
        .attrs
        .iter()
        .find(|(k, _)| k == "prefix_dir")
        .map(|(_, v)| v)
    {
        Some(AttrValue::String(s)) => s.clone(),
        Some(AttrValue::Expr(e)) => crate::rule::string_value(e.expr()).unwrap_or_default(),
        _ => String::new(),
    }
}

/// A `repository` directive's repository.
fn parse_repository_directive(value: &str) -> Result<RuleView, String> {
    let vals: Vec<&str> = value.split_whitespace().collect();
    if vals.len() < 2 {
        return Err(format!(
            "failure parsing repository: {value}, expected repository kind and attributes"
        ));
    }
    let mut view = RuleView {
        kind: vals[0].to_owned(),
        ..RuleView::default()
    };
    for val in &vals[1..] {
        let Some((k, v)) = val.split_once('=') else {
            return Err(format!(
                "failure parsing repository: {value}, expected format for attributes is attr1_name=attr1_value"
            ));
        };
        if k == "name" {
            view.name = v.to_owned();
        }
        match view.attrs.iter_mut().find(|(key, _)| key == k) {
            Some(slot) => slot.1 = AttrValue::String(v.to_owned()),
            None => view
                .attrs
                .push((k.to_owned(), AttrValue::String(v.to_owned()))),
        }
    }
    if view.name.is_empty() {
        return Err(format!(
            "failure parsing repository: {value}, expected a name attribute for the given repository"
        ));
    }
    Ok(view)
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
        assert!(
            load(&dir.path().join("missing"), Buildtools::default())
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn duplicates_follow_gazelle() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("WORKSPACE");
        std::fs::write(
            &ws,
            "go_repository(name = \"a\")\ngo_repository(name = \"a\")\n",
        )
        .unwrap();
        assert!(load(&ws, Buildtools::default()).is_err());
        std::fs::write(
            &ws,
            "go_repository(name = \"a\")\n# gazelle:repository go_repository name=a prefix_dir=x\n",
        )
        .unwrap();
        assert_eq!(load(&ws, Buildtools::default()).unwrap().len(), 2);
    }

    #[test]
    fn follows_repository_macros() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("WORKSPACE");
        std::fs::write(
            &ws,
            "go_repository(name = \"a\")\n\
             # gazelle:repository_macro +deps.bzl%go_deps\n\
             # gazelle:repository_macro deps.bzl%go_deps\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("deps.bzl"),
            "load(\"//third_party:more.bzl\", more = \"more_deps\")\n\
             go_repository(name = \"top\")\n\
             def go_deps():\n    \
                 # gazelle:repository go_repository name=c importpath=example.com/c\n    \
                 go_repository(name = \"b\", importpath = \"example.com/b\")\n    \
                 more()\n",
        )
        .unwrap();
        std::fs::create_dir(dir.path().join("third_party")).unwrap();
        std::fs::write(
            dir.path().join("third_party/more.bzl"),
            "def more_deps():\n    go_repository(name = \"d\")\n",
        )
        .unwrap();
        let names = |ws: &Path| -> Vec<String> {
            load(ws, Buildtools::default())
                .unwrap()
                .iter()
                .map(|r| r.name.clone())
                .collect()
        };
        assert_eq!(names(&ws), vec!["a", "b", "d", "c"]);

        std::fs::write(&ws, "# gazelle:repository_macro deps.bzl%go_deps\n").unwrap();
        assert_eq!(names(&ws), vec!["b", "c"]);

        std::fs::write(&ws, "# gazelle:repository_macro deps.bzl%other\n").unwrap();
        assert_eq!(names(&ws), vec!["top"]);

        std::fs::write(
            &ws,
            "go_repository(name = \"b\")\n# gazelle:repository_macro deps.bzl%go_deps\n",
        )
        .unwrap();
        assert_eq!(
            load(&ws, Buildtools::default()).unwrap_err(),
            "found duplicate repo \"b\""
        );

        std::fs::write(&ws, "# gazelle:repository_macro missing.bzl%go_deps\n").unwrap();
        assert!(
            load(&ws, Buildtools::default())
                .unwrap_err()
                .starts_with("failed to load ")
        );
    }
}
