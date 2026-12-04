//! Bazel's `glob()`: its patterns, read and matched as Bazel matches them,
//! and its expansion over a package's files.
//!
//! Patterns follow Bazel's `UnixGlob`, unlike the doublestar patterns of
//! [`crate::glob`], which Gazelle matches its own directives with:
//!
//! - a pattern is `/`-separated segments; an empty pattern, a leading `/`,
//!   an empty segment, a `.` or `..` segment, or `**` inside a longer
//!   segment is an error ([`validate`]);
//! - `**` as a whole segment matches zero or more directories;
//! - in a segment, `*` matches any run of characters and `?` one character;
//!   `(` and `)` match nothing, as Bazel drops them; every other character,
//!   `[`, `{` and `\` among them, matches itself;
//! - a name starting with `.` matches only a segment starting with `.`,
//!   except that `*` and `**` alone match every name.
//!
//! A glob expands ([`Tree::expand`]) to the files below its package's
//! directory that one of its `include` patterns matches and none of its
//! `exclude` patterns does, by path from the package, as Bazel lists them:
//! the directory listing as it is, `.gitignore`d files included; a
//! subpackage (a directory holding a `BUILD` or `BUILD.bazel` file) and a
//! directory `.bazelignore` or `REPO.bazel` leave out are not entered; a
//! symbolic link to a directory is entered, unless it leads back to a
//! directory on the way to it (a cycle, which Bazel reports), and any other
//! link is a file, a dangling one included. Directories are results only with
//! `exclude_directories = 0`. Bazel's own exclusions of the output base
//! and `--deleted_packages` are not modelled.

use std::collections::BTreeSet;
use std::path::Path;

use starlark_cst::{CallExpr, Expr};

/// Why Bazel rejects `pattern`, or `Ok` when it accepts it: `UnixGlob`'s
/// `checkPatternForError`.
pub fn validate(pattern: &str) -> Result<(), String> {
    if pattern.is_empty() {
        return Err("pattern cannot be empty".to_owned());
    }
    if pattern.starts_with('/') {
        return Err("pattern cannot be absolute".to_owned());
    }
    for segment in pattern.split('/') {
        if segment.is_empty() {
            return Err("empty segment not permitted".to_owned());
        }
        if segment == "." || segment == ".." {
            return Err(format!("segment '{segment}' not permitted"));
        }
        if segment.contains("**") && segment != "**" {
            return Err("recursive wildcard must be its own segment".to_owned());
        }
    }
    Ok(())
}

/// Whether the name `name` matches the pattern segment `pattern`:
/// `UnixGlob.matches`, which drops `(` and `)` from a pattern, a legacy of
/// matching it as a regular expression.
pub fn segment_matches(pattern: &str, name: &str) -> bool {
    if pattern.is_empty() || name.is_empty() {
        return false;
    }
    let parens = pattern.contains(['(', ')']);
    if !parens && !pattern.contains(['*', '?']) {
        return pattern == name;
    }
    if pattern == "*" || pattern == "**" {
        return true;
    }
    if name.starts_with('.') && !pattern.starts_with('.') {
        return false;
    }
    if parens {
        let bare: String = pattern
            .chars()
            .filter(|c| !matches!(c, '(' | ')'))
            .collect();
        return wildcard(bare.as_bytes(), name.as_bytes());
    }
    wildcard(pattern.as_bytes(), name.as_bytes())
}

/// `*` and `?` matching over bytes of UTF-8 text, `?` one character.
fn wildcard(p: &[u8], s: &[u8]) -> bool {
    let (mut pi, mut si) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while si < s.len() {
        if pi < p.len() && p[pi] == b'*' {
            star = Some((pi, si));
            pi += 1;
        } else if pi < p.len() && p[pi] == b'?' {
            pi += 1;
            si += char_len(s[si]);
        } else if pi < p.len() && p[pi] == s[si] {
            pi += 1;
            si += 1;
        } else if let Some((sp, ss)) = star {
            let next = ss + char_len(s[ss]);
            star = Some((sp, next));
            pi = sp + 1;
            si = next;
        } else {
            return false;
        }
    }
    p[pi..].iter().all(|&b| b == b'*')
}

/// The byte length of the UTF-8 character starting with `b`.
fn char_len(b: u8) -> usize {
    match b {
        b if b < 0x80 => 1,
        b if b >> 5 == 0b110 => 2,
        b if b >> 4 == 0b1110 => 3,
        _ => 4,
    }
}

/// Whether `path`, relative to the package, matches `pattern`, a valid
/// pattern; a malformed one matches nothing. Only the path's spelling is
/// read: whether the file exists, or lies in a subpackage, is
/// [`Tree::holds`]'s question.
pub fn matches(pattern: &str, path: &str) -> bool {
    if validate(pattern).is_err() || path.is_empty() {
        return false;
    }
    let p: Vec<&str> = pattern.split('/').collect();
    let s: Vec<&str> = path.split('/').collect();
    segments_match(&p, &s)
}

fn segments_match(p: &[&str], s: &[&str]) -> bool {
    match p.split_first() {
        None => s.is_empty(),
        Some((&"**", rest)) => {
            segments_match(rest, s) || (!s.is_empty() && segments_match(p, &s[1..]))
        }
        Some((first, rest)) => match s.split_first() {
            Some((name, names)) => segment_matches(first, name) && segments_match(rest, names),
            None => false,
        },
    }
}

/// A `glob()` call whose arguments are all literals.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Glob {
    pub include: Vec<String>,
    pub exclude: Vec<String>,
    /// Whether directories are left out of the results: Bazel's default,
    /// `exclude_directories = 1`.
    pub exclude_directories: bool,
    /// `allow_empty`, when given.
    pub allow_empty: Option<bool>,
}

impl Glob {
    /// The glob a call reads as, when it is `glob(...)` with literal
    /// arguments: string lists for `include` and `exclude` (the first two
    /// positional arguments, or named), an integer or boolean for
    /// `exclude_directories` and a boolean for `allow_empty`, each valid;
    /// `None` for anything else, such as `glob(SRCS)` or a malformed
    /// pattern, whose expansion is unknown.
    pub fn from_call(c: &CallExpr) -> Option<Glob> {
        if c.x.as_ident() != Some("glob") {
            return None;
        }
        fn strings(e: &Expr) -> Option<Vec<String>> {
            let Expr::List(l) = e else { return None };
            l.list
                .iter()
                .map(|x| {
                    x.as_str()
                        .filter(|p| validate(p).is_ok())
                        .map(str::to_owned)
                })
                .collect()
        }
        fn boolean(e: &Expr) -> Option<bool> {
            match e.as_ident()? {
                "True" => Some(true),
                "False" => Some(false),
                _ => None,
            }
        }
        fn flag(e: &Expr) -> Option<bool> {
            match e {
                Expr::Literal(l) if l.token == "1" => Some(true),
                Expr::Literal(l) if l.token == "0" => Some(false),
                _ => boolean(e),
            }
        }
        let mut g = Glob {
            include: Vec::new(),
            exclude: Vec::new(),
            exclude_directories: true,
            allow_empty: None,
        };
        let mut has_include = false;
        for (i, arg) in c.list.iter().enumerate() {
            let (key, value) = match arg {
                Expr::Assign(a) => (a.lhs.as_ident()?, &a.rhs),
                _ if i == 0 => ("include", arg),
                _ if i == 1 => ("exclude", arg),
                _ => return None,
            };
            match key {
                "include" => {
                    g.include = strings(value)?;
                    has_include = true;
                }
                "exclude" => g.exclude = strings(value)?,
                "exclude_directories" => g.exclude_directories = flag(value)?,
                "allow_empty" => g.allow_empty = Some(boolean(value)?),
                _ => return None,
            }
        }
        has_include.then_some(g)
    }

    /// Whether the two globs expand alike whatever the files, as written:
    /// the same `include` and `exclude` patterns in any order, the same
    /// `exclude_directories`, and the same `allow_empty`, a missing one
    /// read as `False`.
    pub fn same(&self, other: &Glob) -> bool {
        fn set(v: &[String]) -> BTreeSet<&str> {
            v.iter().map(String::as_str).collect()
        }
        set(&self.include) == set(&other.include)
            && set(&self.exclude) == set(&other.exclude)
            && self.exclude_directories == other.exclude_directories
            && self.allow_empty.unwrap_or(false) == other.allow_empty.unwrap_or(false)
    }

    /// Whether `path`, relative to the package, matches an `include`
    /// pattern and no `exclude` pattern, by its spelling only (see
    /// [`matches`]).
    pub fn matches(&self, path: &str) -> bool {
        self.include.iter().any(|p| matches(p, path))
            && !self.exclude.iter().any(|p| matches(p, path))
    }
}

/// The files of one package, as a glob in its BUILD file sees them.
pub struct Tree<'a> {
    /// The repository root.
    pub root: &'a Path,
    /// The package, relative to the root (`""` for the root package).
    pub pkg: &'a str,
    /// Whether `.bazelignore` or `REPO.bazel` leave out the directory, by
    /// path from the repository root.
    pub ignored_dir: &'a dyn Fn(&str) -> bool,
}

/// What a directory entry is, links followed.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Entry {
    File,
    Dir,
    /// A subpackage or an ignored directory, which a glob never reaches.
    Boundary,
}

impl Tree<'_> {
    fn repo_rel(&self, rel: &str) -> String {
        match (self.pkg.is_empty(), rel.is_empty()) {
            (true, _) => rel.to_owned(),
            (false, true) => self.pkg.to_owned(),
            (false, false) => format!("{}/{rel}", self.pkg),
        }
    }

    /// What the entry at `rel`, relative to the package, is, or `None`
    /// when there is none.
    fn entry(&self, rel: &str) -> Option<Entry> {
        let repo_rel = self.repo_rel(rel);
        let path = self.root.join(&repo_rel);
        let meta = match std::fs::metadata(&path) {
            Ok(m) => m,
            Err(_) => return std::fs::symlink_metadata(&path).ok().map(|_| Entry::File),
        };
        if !meta.is_dir() {
            return Some(Entry::File);
        }
        let is_build = |name: &str| path.join(name).metadata().is_ok_and(|m| !m.is_dir());
        if (self.ignored_dir)(&repo_rel) || is_build("BUILD.bazel") || is_build("BUILD") {
            return Some(Entry::Boundary);
        }
        Some(Entry::Dir)
    }

    /// Whether `g` expands to `path`, relative to the package: `g` matches
    /// it, and it is a file of the package (a directory only with
    /// `exclude_directories = 0`), below no subpackage or ignored
    /// directory.
    pub fn holds(&self, g: &Glob, path: &str) -> bool {
        if !g.matches(path) {
            return false;
        }
        let mut dir = String::new();
        let mut parts = path.split('/').peekable();
        while let Some(part) = parts.next() {
            if !dir.is_empty() {
                dir.push('/');
            }
            dir.push_str(part);
            let last = parts.peek().is_none();
            match self.entry(&dir) {
                Some(Entry::File) => return last,
                Some(Entry::Dir) if last => return !g.exclude_directories,
                Some(Entry::Dir) => {}
                Some(Entry::Boundary) | None => return false,
            }
        }
        false
    }

    /// The paths, relative to the package, that `g` expands to, sorted. A
    /// link to a directory above it on the way, which Bazel reports as a
    /// cycle, is not entered.
    pub fn expand(&self, g: &Glob) -> BTreeSet<String> {
        let mut w = Walk {
            exclude_dirs: g.exclude_directories,
            out: BTreeSet::new(),
            above: Vec::new(),
        };
        if let Ok(pkg) = self.root.join(self.pkg).canonicalize() {
            w.above.push(pkg);
        }
        for p in &g.include {
            let segments: Vec<&str> = p.split('/').collect();
            self.walk(&segments, "", &mut w);
        }
        let mut out = w.out;
        out.retain(|f| !g.exclude.iter().any(|p| matches(p, f)));
        out
    }

    /// Enters directory `rel` of the package with the pattern `segments`,
    /// unless it is a link to a directory above it.
    fn enter(&self, segments: &[&str], rel: &str, w: &mut Walk) {
        let Ok(dir) = self.root.join(self.repo_rel(rel)).canonicalize() else {
            return;
        };
        if w.above.contains(&dir) {
            return;
        }
        w.above.push(dir);
        self.walk(segments, rel, w);
        w.above.pop();
    }

    /// Adds the matches of the pattern `segments` in `dir`, a directory of
    /// the package relative to it (`""` for the package's own).
    fn walk(&self, segments: &[&str], dir: &str, w: &mut Walk) {
        let Some((&first, rest)) = segments.split_first() else {
            return;
        };
        let recursive = first == "**";
        if recursive {
            match rest.is_empty() {
                true if !dir.is_empty() && !w.exclude_dirs => {
                    w.out.insert(dir.to_owned());
                }
                true => {}
                false => self.walk(rest, dir, w),
            }
        }
        let Ok(entries) = std::fs::read_dir(self.root.join(self.repo_rel(dir))) else {
            return;
        };
        for e in entries.filter_map(Result::ok) {
            let Ok(name) = e.file_name().into_string() else {
                continue;
            };
            if !recursive && !segment_matches(first, &name) {
                continue;
            }
            let rel = if dir.is_empty() {
                name
            } else {
                format!("{dir}/{name}")
            };
            match self.entry(&rel) {
                Some(Entry::Dir) if recursive => self.enter(segments, &rel, w),
                Some(Entry::File) if rest.is_empty() => {
                    w.out.insert(rel);
                }
                Some(Entry::Dir) if rest.is_empty() => {
                    if !w.exclude_dirs {
                        w.out.insert(rel);
                    }
                }
                Some(Entry::Dir) => self.enter(rest, &rel, w),
                Some(Entry::File | Entry::Boundary) | None => {}
            }
        }
    }
}

/// The state of one [`Tree::expand`].
struct Walk {
    exclude_dirs: bool,
    out: BTreeSet<String>,
    /// The directories entered on the way to the current one, links
    /// resolved.
    above: Vec<std::path::PathBuf>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patterns_are_validated_as_bazel_does() {
        for ok in [
            "*.go", "a/**/b", "**", "a/?/c", "[x]", "{a,b}", "a\\b", ".x",
        ] {
            assert_eq!(validate(ok), Ok(()), "{ok}");
        }
        for (bad, why) in [
            ("", "pattern cannot be empty"),
            ("/a", "pattern cannot be absolute"),
            ("a//b", "empty segment not permitted"),
            ("a/", "empty segment not permitted"),
            ("./a", "segment '.' not permitted"),
            ("a/../b", "segment '..' not permitted"),
            ("a**", "recursive wildcard must be its own segment"),
            ("**b/c", "recursive wildcard must be its own segment"),
        ] {
            assert_eq!(validate(bad), Err(why.to_owned()), "{bad}");
        }
    }

    #[test]
    fn paths_match_as_bazel_matches_them() {
        let table: &[(&str, &str, bool)] = &[
            ("*.go", "a.go", true),
            ("*.go", "a/b.go", false),
            ("*", "a", true),
            ("*", ".hidden", true),
            ("*.txt", ".hidden.txt", false),
            (".*.txt", ".hidden.txt", true),
            ("?.go", "a.go", true),
            ("?.go", "ab.go", false),
            ("?.go", "é.go", true),
            ("?x", ".x", false),
            ("**", "a/b/c", true),
            ("**", ".git/x", true),
            ("**/*.go", "a.go", true),
            ("**/*.go", "a/b/c.go", true),
            ("a/**", "a", true),
            ("a/**", "a/b/c", true),
            ("a/**/b", "a/b", true),
            ("a/**/b", "a/x/y/b", true),
            ("a/**/b", "a/x/y/c", false),
            ("a*b*c", "aXbYc", true),
            ("a*b*c", "abc", true),
            ("a*b*c", "acb", false),
            ("[ab].go", "a.go", false),
            ("[ab].go", "[ab].go", true),
            ("{a,b}.go", "{a,b}.go", true),
            ("{a,b}.go", "a.go", false),
            ("a\\b", "a\\b", true),
            ("x.go", "x.go", true),
            ("x.go", "y.go", false),
            ("a/../b", "b", false),
            ("(*.foo)", "a.foo", true),
            ("(a)", "a", true),
            ("(.x)", ".x", false),
        ];
        for (pattern, path, want) in table {
            assert_eq!(matches(pattern, path), *want, "{pattern} {path}");
        }
    }

    fn call(src: &str) -> CallExpr {
        let f = starlark_cst::parse("BUILD", &format!("x = {src}\n")).unwrap();
        let Expr::Assign(a) = &f.stmts[0] else {
            panic!()
        };
        let Expr::Call(c) = &a.rhs else { panic!() };
        (**c).clone()
    }

    #[test]
    fn calls_read_only_with_literal_arguments() {
        let g = Glob::from_call(&call(
            r#"glob(["b", "a"], exclude = ["c"], exclude_directories = 0, allow_empty = True)"#,
        ))
        .unwrap();
        assert_eq!(g.include, ["b", "a"]);
        assert_eq!(g.exclude, ["c"]);
        assert!(!g.exclude_directories);
        assert_eq!(g.allow_empty, Some(true));
        assert_eq!(
            Glob::from_call(&call(r#"glob(include = ["a"])"#)).map(|g| g.include),
            Some(vec!["a".to_owned()])
        );
        for unread in [
            "glob(SRCS)",
            r#"glob(["a"], exclude = EX)"#,
            r#"glob(["a/"])"#,
            r#"glob(["a"], allow_empty = 1)"#,
            r#"glob(["a"], other = True)"#,
            "glob()",
            r#"select({})"#,
        ] {
            assert_eq!(Glob::from_call(&call(unread)), None, "{unread}");
        }
    }

    #[test]
    fn globs_are_the_same_whatever_their_order_and_a_missing_allow_empty_is_false() {
        let g = |s: &str| Glob::from_call(&call(s)).unwrap();
        assert!(g(r#"glob(["a", "b"])"#).same(&g(r#"glob(["b", "a"])"#)));
        assert!(g(r#"glob(["a"])"#).same(&g(r#"glob(["a"], allow_empty = False)"#)));
        assert!(!g(r#"glob(["a"])"#).same(&g(r#"glob(["a"], allow_empty = True)"#)));
        assert!(!g(r#"glob(["a"])"#).same(&g(r#"glob(["a"], exclude = ["b"])"#)));
        assert!(!g(r#"glob(["a"])"#).same(&g(r#"glob(["a", "b"])"#)));
        assert!(!g(r#"glob(["a"])"#).same(&g(r#"glob(["a"], exclude_directories = 0)"#)));
        assert!(g(r#"glob(["a"])"#).same(&g(r#"glob(["a"], exclude_directories = 1)"#)));
    }

    fn tree() -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        for f in [
            "pkg/BUILD.bazel",
            "pkg/a.txt",
            "pkg/.hidden.txt",
            "pkg/b.go",
            "pkg/dir/c.txt",
            "pkg/dir/deep/d.txt",
            "pkg/sub/BUILD",
            "pkg/sub/e.txt",
            "pkg/ignored/f.txt",
            "pkg/BUILD.bazel.d/g.txt",
            "pkg/BUILD/h.txt",
        ] {
            let p = d.path().join(f);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, "").unwrap();
        }
        d
    }

    #[test]
    fn expansion_stops_at_subpackages_and_ignored_directories() {
        let d = tree();
        let ignored = |p: &str| p == "pkg/ignored";
        let t = Tree {
            root: d.path(),
            pkg: "pkg",
            ignored_dir: &ignored,
        };
        let g = |include: &[&str], exclude: &[&str], exclude_directories: bool| Glob {
            include: include.iter().map(|s| s.to_string()).collect(),
            exclude: exclude.iter().map(|s| s.to_string()).collect(),
            exclude_directories,
            allow_empty: None,
        };
        let set = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<BTreeSet<_>>();
        assert_eq!(
            t.expand(&g(&["**/*.txt"], &[], true)),
            set(&[
                "BUILD.bazel.d/g.txt",
                "BUILD/h.txt",
                "a.txt",
                "dir/c.txt",
                "dir/deep/d.txt"
            ])
        );
        assert_eq!(
            t.expand(&g(&["*"], &["*.go"], true)),
            set(&[".hidden.txt", "BUILD.bazel", "a.txt"])
        );
        assert_eq!(
            t.expand(&g(&["dir/**"], &[], false)),
            set(&["dir", "dir/c.txt", "dir/deep", "dir/deep/d.txt"])
        );
        assert_eq!(
            t.expand(&g(&["dir/**"], &["dir/deep/**"], true)),
            set(&["dir/c.txt"])
        );
        assert_eq!(t.expand(&g(&["sub/*", "ignored/*"], &[], true)), set(&[]));
        assert_eq!(
            t.expand(&g(&["*"], &[], false)),
            set(&[
                ".hidden.txt",
                "BUILD",
                "BUILD.bazel",
                "BUILD.bazel.d",
                "a.txt",
                "b.go",
                "dir",
            ])
        );

        let txt = g(&["**/*.txt"], &["dir/deep/*"], true);
        for (path, want) in [
            ("a.txt", true),
            ("dir/c.txt", true),
            ("dir/deep/d.txt", false),
            ("sub/e.txt", false),
            ("ignored/f.txt", false),
            ("missing.txt", false),
            ("b.go", false),
        ] {
            assert_eq!(t.holds(&txt, path), want, "{path}");
            assert_eq!(t.expand(&txt).contains(path), want, "{path}");
        }
        assert!(!t.holds(&g(&["dir"], &[], true), "dir"));
        assert!(t.holds(&g(&["dir"], &[], false), "dir"));
    }

    #[cfg(unix)]
    #[test]
    fn expansion_follows_links_to_directories_but_not_around_a_cycle() {
        let d = tree();
        std::os::unix::fs::symlink(d.path().join("pkg/dir"), d.path().join("pkg/link")).unwrap();
        std::os::unix::fs::symlink("..", d.path().join("pkg/dir/up")).unwrap();
        let t = Tree {
            root: d.path(),
            pkg: "pkg",
            ignored_dir: &|_| false,
        };
        let g = Glob {
            include: vec!["**/c.txt".into()],
            exclude: Vec::new(),
            exclude_directories: true,
            allow_empty: None,
        };
        let got: Vec<String> = t.expand(&g).into_iter().collect();
        assert_eq!(got, ["dir/c.txt", "link/c.txt"]);
    }
}
