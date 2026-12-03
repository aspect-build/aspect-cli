//! The tier-2 mutations: edits that delete generated content from a checked-in
//! BUILD file, so a case passes only if the engine puts it back.
//!
//! Edits go through `starlark-cst`: a file is parsed, the edit changes its
//! syntax tree, and it is printed without rewriting (`bazel_starlark::print`), so
//! everything the edit does not touch keeps its layout and comments.
//!
//! A mutation only touches a rule when all of these hold:
//!
//! - its kind is one the reference generates for the repository's languages, or
//!   is mapped to one by an inherited `map_kind` or `alias_kind` directive;
//! - its name is a string literal;
//! - it is not marked `# keep` (Gazelle's `ShouldKeep`: a `# keep` or `# keep: ...`
//!   comment before it or at the end of its line);
//! - it is not hand-written: not among the rules the reference leaves out when it
//!   regenerates the whole repository ([`super::cases`] probes for them).
//!
//! The mutations:
//!
//! - [`blank_attributes`]: each touchable rule loses the values of its kind's
//!   `mergeable` and `resolve` attributes. An attribute marked `# keep` stays; in a
//!   list, string entries go unless they carry a comment, other entries stay, and a
//!   list left empty is removed with its attribute. Other values go only when a
//!   generator could have written them: strings, `select()`s and sums of those
//!   and lists; a `glob()` or a name stays.
//! - [`remove_rules`]: every touchable rule is removed. The whole-line comments
//!   before and after it stay in its place.
//! - [`removable`]: whether the whole file may be deleted: its directory has no
//!   directives and is not under `generation_mode update_only`, the file has no
//!   comments, and every statement is a `load` or a touchable rule.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use anyhow::{Context as _, Result, bail};
use bazel_starlark::starlark_cst::{CallExpr, CommentBlock, Comments, Expr, File, walk};
use serde::{Deserialize, Serialize};

use super::kinds::KindInfo;

/// What a case does to the checked-in tree.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[serde(rename_all = "kebab-case")]
pub enum Mutation {
    /// Nothing.
    Noop,
    /// [`remove_rules`] on every BUILD file.
    Regenerate,
    /// [`blank_attributes`] on one file.
    BlankAttributes,
    /// [`remove_rules`] on one file.
    RemoveRules,
    /// Deletes one file that [`removable`] allows.
    RemoveBuildFile,
    /// A tier-3 case: the recorded input patch of a minimised fuzz finding
    /// ([`crate::tier3`]), which may change any file.
    Fuzz,
}

impl Mutation {
    pub fn as_str(self) -> &'static str {
        match self {
            Mutation::Noop => "noop",
            Mutation::Regenerate => "regenerate",
            Mutation::BlankAttributes => "blank-attributes",
            Mutation::RemoveRules => "remove-rules",
            Mutation::RemoveBuildFile => "remove-build-file",
            Mutation::Fuzz => "fuzz",
        }
    }

    /// The mutations applied to one file at a time.
    pub const PER_FILE: [Mutation; 3] = [
        Mutation::BlankAttributes,
        Mutation::RemoveRules,
        Mutation::RemoveBuildFile,
    ];
}

/// A rule in a BUILD file, by kind as written and name.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RuleRef {
    pub path: String,
    pub kind: String,
    pub name: String,
}

/// What the mutations need to know about the repository.
pub struct Context<'a> {
    /// Kinds the reference generates for the repository's languages.
    pub kinds: &'a BTreeMap<String, KindInfo>,
    /// Rules the reference does not generate, by path, kind and name.
    pub hand_written: &'a BTreeSet<RuleRef>,
}

/// One BUILD file Gazelle reads, with the configuration inherited from its
/// ancestors' directives.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BuildFile {
    /// Relative to the repository root.
    pub path: String,
    /// The names of the file's own `# gazelle:` and `# aspect:` directives, sorted
    /// and unique.
    pub directives: Vec<String>,
    /// Whether `generation_mode update_only` applies here.
    pub update_only: bool,
    /// Kind as written to the generated kind it stands for, from inherited
    /// `map_kind` and `alias_kind` directives.
    pub kind_map: BTreeMap<String, String>,
}

#[derive(Clone)]
struct DirConfig {
    build_file_names: Vec<String>,
    update_only: bool,
    kind_map: BTreeMap<String, String>,
}

/// The BUILD files under `root` that Gazelle reads, one per directory: the first
/// of the inherited `build_file_name` list (default `BUILD.bazel,BUILD`) that
/// exists. Sorted by path. Symlinked directories and `.git` are not entered.
pub fn scan(root: &Path) -> Result<Vec<BuildFile>> {
    let mut out = Vec::new();
    let config = DirConfig {
        build_file_names: vec!["BUILD.bazel".into(), "BUILD".into()],
        update_only: false,
        kind_map: BTreeMap::new(),
    };
    scan_dir(root, "", config, &mut out)?;
    out.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(out)
}

fn scan_dir(root: &Path, rel: &str, mut config: DirConfig, out: &mut Vec<BuildFile>) -> Result<()> {
    let dir = if rel.is_empty() {
        root.to_path_buf()
    } else {
        root.join(rel)
    };
    let mut names = BTreeSet::new();
    let mut subdirs: Vec<String> = Vec::new();
    for entry in fs::read_dir(&dir).with_context(|| format!("reading {}", dir.display()))? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let ty = entry.file_type()?;
        if ty.is_dir() {
            if !(rel.is_empty() && name == ".git") {
                subdirs.push(name);
            }
        } else if ty.is_file() {
            names.insert(name);
        }
    }
    if let Some(file) = config
        .build_file_names
        .iter()
        .find(|n| names.contains(n.as_str()))
        .cloned()
    {
        let path = join(rel, &file);
        let text =
            fs::read_to_string(dir.join(&file)).with_context(|| format!("reading {path}"))?;
        let directives = match bazel_starlark::parse(&path, &text) {
            Ok(f) => directives(&f.file),
            Err(_) => Vec::new(),
        };
        for (key, value) in &directives {
            let words: Vec<&str> = value.split_whitespace().collect();
            match (key.as_str(), words.as_slice()) {
                ("build_file_name", _) => {
                    config.build_file_names =
                        value.split(',').map(|s| s.trim().to_string()).collect()
                }
                ("generation_mode", [mode]) => config.update_only = *mode == "update_only",
                ("map_kind", [from, to, ..]) => {
                    let generated = config.kind_map.get(*from).cloned();
                    config.kind_map.insert(
                        to.to_string(),
                        generated.unwrap_or_else(|| from.to_string()),
                    );
                }
                ("alias_kind", [wrapper, kind]) => {
                    config
                        .kind_map
                        .insert(wrapper.to_string(), kind.to_string());
                }
                _ => {}
            }
        }
        out.push(BuildFile {
            path,
            directives: directives
                .iter()
                .map(|(k, _)| k.clone())
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect(),
            update_only: config.update_only,
            kind_map: config.kind_map.clone(),
        });
    }
    subdirs.sort();
    for sub in subdirs {
        scan_dir(root, &join(rel, &sub), config.clone(), out)?;
    }
    Ok(())
}

fn join(rel: &str, name: &str) -> String {
    if rel.is_empty() {
        name.to_string()
    } else {
        format!("{rel}/{name}")
    }
}

/// The `# gazelle:key value` and `# aspect:key value` directives among the
/// whole-line comments of `file`'s top-level statements, in order.
pub fn directives(file: &File) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let comments = file
        .stmts
        .iter()
        .flat_map(|s| s.comments().before.iter().chain(&s.comments().after))
        .chain(&file.comments.after);
    for c in comments {
        let text = c.token.trim_start_matches('#').trim_start();
        let Some(rest) = text
            .strip_prefix("gazelle:")
            .or_else(|| text.strip_prefix("aspect:"))
        else {
            continue;
        };
        let (key, value) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
        if !key.is_empty() && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            out.push((key.to_string(), value.trim().to_string()));
        }
    }
    out
}

/// Gazelle's `ShouldKeep`: a `# keep` or `# keep: <reason>` comment before the
/// node or at the end of its line.
pub fn should_keep(comments: &Comments) -> bool {
    comments.before.iter().chain(&comments.suffix).any(|c| {
        let t = c.token.trim();
        t == "# keep" || t.starts_with("# keep: ")
    })
}

/// A top-level rule call's kind and literal name.
fn rule_of(stmt: &Expr) -> Option<(&CallExpr, String, String)> {
    let call = stmt.as_call()?;
    let kind = call.function_name()?;
    let name = call.kwarg("name")?.as_str()?.to_string();
    Some((call, kind, name))
}

/// The generated kind's merge information for a rule mutations may touch, or
/// `None` for one they must leave alone.
fn touchable<'c>(
    stmt: &Expr,
    path: &str,
    kind_map: &BTreeMap<String, String>,
    cx: &Context<'c>,
) -> Option<&'c KindInfo> {
    let (call, kind, name) = rule_of(stmt)?;
    if should_keep(&call.comments) {
        return None;
    }
    let generated = kind_map.get(&kind).unwrap_or(&kind);
    let info = cx.kinds.get(generated)?;
    let id = RuleRef {
        path: path.to_string(),
        kind,
        name,
    };
    if cx.hand_written.contains(&id) {
        return None;
    }
    Some(info)
}

/// Every rule in the file of a generated kind (directly or through the kind
/// map) that is not marked `# keep`: what the probe removes.
pub fn generated_rules(
    text: &str,
    file: &BuildFile,
    kinds: &BTreeMap<String, KindInfo>,
) -> Result<Vec<RuleRef>> {
    let parsed = parse(&file.path, text)?;
    Ok(parsed
        .stmts
        .iter()
        .filter_map(rule_of)
        .filter(|(call, kind, _)| {
            !should_keep(&call.comments)
                && kinds.contains_key(file.kind_map.get(kind).unwrap_or(kind))
        })
        .map(|(_, kind, name)| RuleRef {
            path: file.path.clone(),
            kind,
            name,
        })
        .collect())
}

/// Every top-level rule in the file with a literal name, by kind as written.
pub fn all_rules(path: &str, text: &str) -> Result<BTreeSet<(String, String)>> {
    Ok(parse(path, text)?
        .stmts
        .iter()
        .filter_map(rule_of)
        .map(|(_, kind, name)| (kind, name))
        .collect())
}

fn parse(path: &str, text: &str) -> Result<File> {
    match bazel_starlark::parse(path, text) {
        Ok(f) => Ok(f.file),
        Err(e) => bail!("parsing {path}: {e}"),
    }
}

fn print(path: &str, file: File) -> String {
    bazel_starlark::print(&bazel_starlark::BazelFile {
        file,
        ty: bazel_starlark::file_type(path),
        profile: bazel_starlark::IntoProfile::into_profile(bazel_starlark::Buildtools::default()),
    })
}

/// [`Mutation::BlankAttributes`] on `text`, or `None` when no touchable rule has
/// an attribute to blank.
pub fn blank_attributes(text: &str, file: &BuildFile, cx: &Context<'_>) -> Result<Option<String>> {
    let mut parsed = parse(&file.path, text)?;
    let mut changed = false;
    for stmt in &mut parsed.stmts {
        let Some(info) = touchable(stmt, &file.path, &file.kind_map, cx) else {
            continue;
        };
        let attrs: BTreeSet<String> = info
            .mergeable
            .iter()
            .chain(&info.resolve)
            .filter(|a| a.as_str() != "name")
            .cloned()
            .collect();
        let call = stmt.as_call_mut().expect("touchable rules are calls");
        let mut remove = Vec::new();
        for arg in &mut call.list {
            let Some(key) = arg.kwarg_name().map(str::to_string) else {
                continue;
            };
            if !attrs.contains(&key) {
                continue;
            }
            let Expr::Assign(assign) = arg else { continue };
            if should_keep(&assign.comments) || should_keep(assign.rhs.comments()) {
                continue;
            }
            match &mut assign.rhs {
                Expr::List(list) => {
                    let before = list.list.len();
                    list.list
                        .retain(|e| !e.comments().is_empty() || e.as_str().is_none());
                    if list.list.is_empty() {
                        remove.push(key);
                        changed = true;
                    } else if list.list.len() != before {
                        changed = true;
                    }
                }
                rhs if generated_value(rhs) => {
                    remove.push(key);
                    changed = true;
                }
                _ => {}
            }
        }
        for key in remove {
            call.remove_kwarg(&key);
        }
    }
    Ok(changed.then(|| print(&file.path, parsed)))
}

/// Whether a non-list value has the shape a generator writes: a string, a
/// `select()`, or a `+` of those and lists. A `glob()`, a name or any other
/// expression is hand-written, and the references keep it when they merge.
fn generated_value(x: &Expr) -> bool {
    match x {
        Expr::String(_) | Expr::List(_) => true,
        Expr::Call(c) => c.function_name().as_deref() == Some("select"),
        Expr::Binary(b) => b.op == "+" && generated_value(&b.x) && generated_value(&b.y),
        _ => false,
    }
}

/// [`Mutation::RemoveRules`] on `text`, or `None` when it has no touchable rule.
pub fn remove_rules(text: &str, file: &BuildFile, cx: &Context<'_>) -> Result<Option<String>> {
    let mut parsed = parse(&file.path, text)?;
    let mut changed = false;
    let stmts = std::mem::take(&mut parsed.stmts);
    for stmt in stmts {
        if touchable(&stmt, &file.path, &file.kind_map, cx).is_none() {
            parsed.stmts.push(stmt);
            continue;
        }
        changed = true;
        let comments = stmt.comments();
        let kept: Vec<_> = comments
            .before
            .iter()
            .chain(&comments.after)
            .cloned()
            .collect();
        if let Some(first) = kept.first() {
            parsed.stmts.push(Expr::CommentBlock(Box::new(CommentBlock {
                start: first.start,
                comments: Comments::new(Vec::new(), Vec::new(), kept),
            })));
        }
    }
    Ok(changed.then(|| print(&file.path, parsed)))
}

/// Whether [`Mutation::RemoveBuildFile`] may delete the file.
pub fn removable(text: &str, file: &BuildFile, cx: &Context<'_>) -> Result<bool> {
    if !file.directives.is_empty() || file.update_only {
        return Ok(false);
    }
    let parsed = parse(&file.path, text)?;
    if !parsed.comments.is_empty() {
        return Ok(false);
    }
    let mut any_rule = false;
    for stmt in &parsed.stmts {
        let mut commented = false;
        walk(stmt, &mut Vec::new(), &mut |x, _| {
            commented |= !x.comments().is_empty();
            !commented
        });
        if commented {
            return Ok(false);
        }
        match stmt {
            Expr::Load(_) => {}
            _ if touchable(stmt, &file.path, &file.kind_map, cx).is_some() => any_rule = true,
            _ => return Ok(false),
        }
    }
    Ok(any_rule)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn go_kinds() -> BTreeMap<String, KindInfo> {
        let lib = KindInfo {
            match_attrs: vec!["importpath".into()],
            mergeable: vec!["srcs".into(), "importpath".into(), "copts".into()],
            resolve: vec!["deps".into()],
            ..KindInfo::default()
        };
        BTreeMap::from([
            ("go_library".to_string(), lib.clone()),
            ("go_test".to_string(), lib),
        ])
    }

    fn file(path: &str) -> BuildFile {
        BuildFile {
            path: path.into(),
            ..BuildFile::default()
        }
    }

    const SRC: &str = r#"load("@rules_go//go:def.bzl", "go_library", "go_test")

# The library.
go_library(
    name = "a",
    srcs = [
        "a.go",
        "gen.go",  # keep
    ],
    importpath = "example.com/a",
    visibility = ["//visibility:public"],
    deps = ["//b"],
)

go_test(
    name = "a_test",
    srcs = ["a_test.go"],  # keep
    deps = ["//c"],
)

go_library(
    name = "kept",
    srcs = ["k.go"],
)  # keep

go_library(
    name = "globbed",
    srcs = glob(["*.go"]),
    copts = COPTS,
    deps = [":a"] + DEPS,
    importpath = "example.com/g",
)

genrule(
    name = "g",
    outs = ["g.go"],
    cmd = "x",
)
"#;

    #[test]
    fn blanks_mergeable_and_resolve_attributes_but_keeps_marked_values() {
        let kinds = go_kinds();
        let none = BTreeSet::new();
        let cx = Context {
            kinds: &kinds,
            hand_written: &none,
        };
        let got = blank_attributes(SRC, &file("BUILD.bazel"), &cx)
            .unwrap()
            .unwrap();
        assert!(got.contains("\"gen.go\",  # keep"), "{got}");
        assert!(!got.contains("\"a.go\""));
        assert!(!got.contains("importpath"));
        assert!(!got.contains("\"//b\""));
        assert!(got.contains("visibility = [\"//visibility:public\"]"));
        assert!(got.contains("srcs = [\"a_test.go\"],  # keep"));
        assert!(!got.contains("\"//c\""));
        assert!(got.contains("srcs = [\"k.go\"]"));
        assert!(got.contains("srcs = glob([\"*.go\"])"), "{got}");
        assert!(got.contains("deps = [\":a\"] + DEPS"), "{got}");
        assert!(!got.contains("example.com/g"));
        assert!(got.contains("cmd = \"x\""));
        assert!(got.contains("# The library."));
    }

    #[test]
    fn removes_generated_rules_but_keeps_comments_kept_and_hand_written_rules() {
        let kinds = go_kinds();
        let hand = BTreeSet::from([RuleRef {
            path: "BUILD.bazel".into(),
            kind: "go_test".into(),
            name: "a_test".into(),
        }]);
        let cx = Context {
            kinds: &kinds,
            hand_written: &hand,
        };
        let got = remove_rules(SRC, &file("BUILD.bazel"), &cx)
            .unwrap()
            .unwrap();
        assert!(got.contains("# The library."), "{got}");
        assert!(!got.contains("name = \"a\""));
        assert!(got.contains("name = \"a_test\""));
        assert!(got.contains("name = \"kept\""));
        assert!(got.contains("genrule("));
        assert!(got.starts_with("load("));
        let all = generated_rules(SRC, &file("BUILD.bazel"), &kinds).unwrap();
        assert_eq!(all.len(), 3);
        assert!(!removable(SRC, &file("BUILD.bazel"), &cx).unwrap());
    }

    #[test]
    fn map_kind_and_alias_kind_are_inherited() {
        let tmp = tempfile::tempdir().unwrap();
        let w = |p: &str, s: &str| {
            let p = tmp.path().join(p);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, s).unwrap();
        };
        w(
            "BUILD.bazel",
            "# gazelle:map_kind go_library my_library //:def.bzl\n# gazelle:build_file_name BUILD\n",
        );
        w("a/BUILD", "my_library(name = \"a\", srcs = [\"a.go\"])\n");
        w("a/BUILD.bazel", "ignored()\n");
        w(
            "b/BUILD",
            "# gazelle:generation_mode update_only\n# gazelle:alias_kind wrap go_test\n",
        );
        w("b/c/BUILD", "wrap(name = \"c\")\n");
        let files = scan(tmp.path()).unwrap();
        let paths: Vec<_> = files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(paths, ["BUILD.bazel", "a/BUILD", "b/BUILD", "b/c/BUILD"]);
        assert_eq!(files[0].directives, ["build_file_name", "map_kind"]);
        assert!(files[1].directives.is_empty());
        assert_eq!(
            files[1].kind_map.get("my_library").map(String::as_str),
            Some("go_library")
        );
        assert!(!files[1].update_only && files[3].update_only);
        assert_eq!(
            files[3].kind_map.get("wrap").map(String::as_str),
            Some("go_test")
        );

        let kinds = go_kinds();
        let none = BTreeSet::new();
        let cx = Context {
            kinds: &kinds,
            hand_written: &none,
        };
        let text = fs::read_to_string(tmp.path().join("a/BUILD")).unwrap();
        assert!(removable(&text, &files[1], &cx).unwrap());
        assert_eq!(remove_rules(&text, &files[1], &cx).unwrap().unwrap(), "");
        let text = fs::read_to_string(tmp.path().join("b/c/BUILD")).unwrap();
        assert!(!removable(&text, &files[3], &cx).unwrap());
    }
}
