//! Bazel's `glob()`: its patterns, read and matched as Bazel matches them,
//! and its expansion over a package's files.
//!
//! Patterns follow Bazel's `UnixGlob` and `GlobValue`, unlike the
//! doublestar patterns of [`crate::glob`], which Gazelle matches its own
//! directives with. A pattern is `/`-separated segments:
//!
//! - an `include` pattern holding `?`, or that is empty, starts with `/`, has
//!   an empty, `.` or `..` segment or `**` inside a longer segment, is an
//!   error ([`validate_include`]); an `exclude` pattern is checked only when
//!   it is matched segment by segment ([`validate_exclude`]);
//! - `**` as a whole segment matches zero or more directories;
//! - an `include` segment without `*` names an entry literally;
//! - any other segment matches a name as `UnixGlob.matches` does
//!   ([`segment_matches`]): `*` alone matches every name; a name starting
//!   with `.` matches only a segment starting with `.`; a segment whose one
//!   `*` is its first or last character matches the names ending or
//!   starting with the rest, literally; any other segment is a regular
//!   expression in which `*` matches a run of bytes and `?` one byte, other
//!   than a line feed, carriage return or `0x85` byte (the line terminators
//!   Java's `.` refuses in Bazel's Latin-1 strings), `(` and `)` match
//!   nothing, and every other character, `[`, `{` and `\` among them,
//!   matches itself;
//! - an `exclude` pattern without `*` or `?` removes that path, and one of
//!   the form `<head>**/*<tail>`, with neither part holding a wildcard,
//!   removes every path starting with `<head>` and ending with `<tail>`,
//!   names starting with `.` included ([`exclude_matches`]).
//!
//! A glob expands ([`Tree::expand`]) to the files below its package's
//! directory that one of its `include` patterns matches and none of its
//! `exclude` patterns does, by path from the package, as Bazel lists them:
//! the directory listing as it is, `.gitignore`d files included; a
//! subpackage (a directory holding a `BUILD` or `BUILD.bazel` file) and a
//! directory `.bazelignore` or `REPO.bazel` leave out are not entered; a
//! symbolic link to a directory is entered, unless it, or a directory
//! reached through it, leads back to a directory on the way to it (a cycle,
//! which Bazel reports), a link to a file is a file, and a dangling link is
//! left out. Directories are results
//! only with `exclude_directories = 0`. Bazel's own exclusions of the output
//! base and `--deleted_packages`, and case-insensitive file systems, are not
//! modelled.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use starlark_cst::{CallExpr, Expr};

/// Why Bazel rejects `pattern` as an `include` pattern, or `Ok` when it
/// accepts it: `GlobValue`'s check for `?`, then `UnixGlob`'s
/// `checkPatternForError`.
pub fn validate_include(pattern: &str) -> Result<(), String> {
    if pattern.contains('?') {
        return Err("wildcard ? forbidden".to_owned());
    }
    check_pattern(pattern)
}

/// Why Bazel rejects `pattern` as an `exclude` pattern, or `Ok` when it
/// accepts it: `UnixGlob.removeExcludes` checks only a pattern it matches
/// segment by segment, neither one without a wildcard nor one of the
/// `<head>**/*<tail>` form ([`exclude_matches`]).
pub fn validate_exclude(pattern: &str) -> Result<(), String> {
    match exclude_form(pattern) {
        Exclude::Literal | Exclude::HeadTail(..) => Ok(()),
        Exclude::Segments => check_pattern(pattern),
    }
}

/// `UnixGlob.checkPatternForError`.
fn check_pattern(pattern: &str) -> Result<(), String> {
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

fn wildcard_free(pattern: &str) -> bool {
    !pattern.contains(['*', '?'])
}

/// How `UnixGlob.removeExcludes` matches an `exclude` pattern.
enum Exclude<'a> {
    /// A pattern without a wildcard, which removes that path.
    Literal,
    /// `<head>**/*<tail>`, at the first `**/*`, with neither part holding a
    /// wildcard: the paths starting with the head and ending with the tail.
    HeadTail(&'a str, &'a str),
    /// Any other pattern, matched segment by segment.
    Segments,
}

fn exclude_form(pattern: &str) -> Exclude<'_> {
    if wildcard_free(pattern) {
        return Exclude::Literal;
    }
    if let Some(at) = pattern.find("**/*") {
        let (head, tail) = (&pattern[..at], &pattern[at + 4..]);
        if wildcard_free(head) && wildcard_free(tail) {
            return Exclude::HeadTail(head, tail);
        }
    }
    Exclude::Segments
}

/// Whether the name `name` matches the pattern segment `pattern`, as
/// `UnixGlob.matches` decides it; see the module docs.
pub fn segment_matches(pattern: &str, name: &str) -> bool {
    if pattern.is_empty() || name.is_empty() {
        return false;
    }
    if pattern == "*" || pattern == "**" {
        return true;
    }
    if name.starts_with('.') && !pattern.starts_with('.') {
        return false;
    }
    let stars = pattern.matches('*').count();
    if stars == 1
        && let Some(suffix) = pattern.strip_prefix('*')
    {
        return name.ends_with(suffix);
    }
    if stars == 1
        && let Some(prefix) = pattern.strip_suffix('*')
    {
        return name.starts_with(prefix);
    }
    let bare: Vec<u8> = pattern
        .bytes()
        .filter(|b| !matches!(b, b'(' | b')'))
        .collect();
    regex_matches(&bare, name.as_bytes())
}

/// Whether `s` matches `p` as the regular expression Bazel makes of a
/// pattern segment, its `(` and `)` already dropped: `*` matches a run of
/// bytes and `?` one byte, other than one Java's `.` refuses.
fn regex_matches(p: &[u8], s: &[u8]) -> bool {
    let any = |b: u8| !matches!(b, b'\n' | b'\r' | 0x85);
    // can[j]: whether the pattern so far matches s[..j].
    let mut can = vec![false; s.len() + 1];
    can[0] = true;
    for &c in p {
        let mut next = vec![false; s.len() + 1];
        for j in 0..=s.len() {
            next[j] = match c {
                b'*' => can[j] || (j > 0 && next[j - 1] && any(s[j - 1])),
                b'?' => j > 0 && can[j - 1] && any(s[j - 1]),
                _ => j > 0 && can[j - 1] && s[j - 1] == c,
            };
        }
        can = next;
    }
    can[s.len()]
}

/// Whether `path`, relative to the package, matches the `include` pattern
/// `pattern`, a valid one; a malformed one matches nothing. Only the path's
/// spelling is read: whether the file exists, or lies in a subpackage, is
/// [`Tree::holds`]'s question.
pub fn include_matches(pattern: &str, path: &str) -> bool {
    if validate_include(pattern).is_err() || path.is_empty() {
        return false;
    }
    let p: Vec<&str> = pattern.split('/').collect();
    let s: Vec<&str> = path.split('/').collect();
    segments_match(&p, &s, true)
}

/// Whether the `exclude` pattern `pattern` removes `path`, relative to the
/// package, as `UnixGlob.removeExcludes` decides it; a pattern Bazel
/// rejects removes nothing.
pub fn exclude_matches(pattern: &str, path: &str) -> bool {
    match exclude_form(pattern) {
        Exclude::Literal => pattern == path,
        Exclude::HeadTail(head, tail) => path.starts_with(head) && path.ends_with(tail),
        Exclude::Segments => {
            if check_pattern(pattern).is_err() {
                return false;
            }
            let p: Vec<&str> = pattern.split('/').collect();
            let s: Vec<&str> = path.split('/').collect();
            segments_match(&p, &s, false)
        }
    }
}

/// Whether the path segments `s` match the pattern segments `p`; a segment
/// without `*` is a literal name when `literal_names`, as an `include`
/// pattern's is.
fn segments_match(p: &[&str], s: &[&str], literal_names: bool) -> bool {
    match p.split_first() {
        None => s.is_empty(),
        Some((&"**", rest)) => {
            segments_match(rest, s, literal_names)
                || (!s.is_empty() && segments_match(p, &s[1..], literal_names))
        }
        Some((first, rest)) => match s.split_first() {
            Some((name, names)) => {
                name_matches(first, name, literal_names)
                    && segments_match(rest, names, literal_names)
            }
            None => false,
        },
    }
}

fn name_matches(pattern: &str, name: &str, literal_names: bool) -> bool {
    if literal_names && !pattern.contains('*') {
        pattern == name
    } else {
        segment_matches(pattern, name)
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
        fn strings(e: &Expr, valid: fn(&str) -> Result<(), String>) -> Option<Vec<String>> {
            let Expr::List(l) = e else { return None };
            l.list
                .iter()
                .map(|x| x.as_str().filter(|p| valid(p).is_ok()).map(str::to_owned))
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
                    g.include = strings(value, validate_include)?;
                    has_include = true;
                }
                "exclude" => g.exclude = strings(value, validate_exclude)?,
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
    /// [`include_matches`] and [`exclude_matches`]).
    pub fn matches(&self, path: &str) -> bool {
        self.include.iter().any(|p| include_matches(p, path))
            && !self.exclude.iter().any(|p| exclude_matches(p, path))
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

/// What a directory's listing says an entry is, links not followed.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Listed {
    File,
    Dir,
    /// A link, or an entry whose type the listing does not give.
    Other,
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
    /// when there is none or it is a dangling link, which Bazel leaves out.
    fn entry(&self, rel: &str) -> Option<Entry> {
        self.listed_entry(rel, Listed::Other)
    }

    /// [`entry`](Self::entry), where `listed` is what its directory's
    /// listing says the entry is, which spares reading the entry again
    /// unless it is a link or of a type the listing does not give.
    fn listed_entry(&self, rel: &str, listed: Listed) -> Option<Entry> {
        let repo_rel = self.repo_rel(rel);
        let path = self.root.join(&repo_rel);
        let is_dir = match listed {
            Listed::File => false,
            Listed::Dir => true,
            Listed::Other => std::fs::metadata(&path).ok()?.is_dir(),
        };
        if !is_dir {
            return Some(Entry::File);
        }
        let is_build = |name: &str| path.join(name).metadata().is_ok_and(|m| !m.is_dir());
        if (self.ignored_dir)(&repo_rel) || is_build("BUILD.bazel") || is_build("BUILD") {
            return Some(Entry::Boundary);
        }
        Some(Entry::Dir)
    }

    /// The names of the entries of directory `rel`, relative to the
    /// package, with their types as the listing gives them, in the order
    /// the file system lists them, but for a name that is not UTF-8; none
    /// when the directory cannot be read.
    fn names(&self, rel: &str) -> Rc<Vec<(String, Listed)>> {
        let names = std::fs::read_dir(self.root.join(self.repo_rel(rel)))
            .map(|entries| {
                entries
                    .filter_map(Result::ok)
                    .filter_map(|e| {
                        let listed = match e.file_type() {
                            Ok(t) if t.is_dir() => Listed::Dir,
                            Ok(t) if t.is_file() => Listed::File,
                            _ => Listed::Other,
                        };
                        Some((e.file_name().into_string().ok()?, listed))
                    })
                    .collect()
            })
            .unwrap_or_default();
        Rc::new(names)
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
        self.expand_noting(g, &mut |_| {})
    }

    /// [`expand`](Self::expand), calling `dir` with each directory, relative
    /// to the package (`""` for its own), whose entries or BUILD files the
    /// expansion read, so a caller can tell which changes may change it.
    /// Each directory is listed, and each entry looked at, once, however
    /// many patterns or `**` levels reach it.
    pub fn expand_noting(&self, g: &Glob, dir: &mut dyn FnMut(&str)) -> BTreeSet<String> {
        let mut w = Walk {
            exclude_dirs: g.exclude_directories,
            out: BTreeSet::new(),
            above: vec![String::new()],
            links: 0,
            dir,
            names: HashMap::new(),
            entries: HashMap::new(),
            real_dirs: HashSet::new(),
            canonical: HashMap::new(),
        };
        for p in &g.include {
            let segments: Vec<&str> = p.split('/').collect();
            self.walk(&segments, "", &mut w);
        }
        let mut out = w.out;
        out.retain(|f| !g.exclude.iter().any(|p| exclude_matches(p, f)));
        out
    }

    /// Enters directory `rel` of the package, which its directory's
    /// listing says is a directory (`real`) or a link to one, with the
    /// pattern `segments`, unless it is where a directory above it on the
    /// way is, links resolved. Only a link, or a directory below one, can
    /// be, as a directory that is no link is deeper than its parent, so
    /// paths are resolved ([`canonical`](Self::canonical)) only then.
    fn enter(&self, segments: &[&str], real: bool, rel: &str, w: &mut Walk<'_>) {
        if real {
            w.real_dirs.insert(rel.to_owned());
        }
        if !real || w.links > 0 {
            let Some(dir) = self.canonical(rel, w) else {
                return;
            };
            let above = w.above.clone();
            if above
                .iter()
                .any(|a| self.canonical(a, w).as_ref() == Some(&dir))
            {
                return;
            }
        }
        w.above.push(rel.to_owned());
        w.links += usize::from(!real);
        self.walk(segments, rel, w);
        w.links -= usize::from(!real);
        w.above.pop();
    }

    /// The path of directory `rel` of the package (`""` for its own), links
    /// resolved, or `None` when it cannot be resolved: a directory that is
    /// no link is where its parent's leads, joined with its name.
    fn canonical(&self, rel: &str, w: &mut Walk<'_>) -> Option<PathBuf> {
        if let Some(c) = w.canonical.get(rel) {
            return c.clone();
        }
        let c = match rel.rsplit_once('/').unwrap_or(("", rel)) {
            (parent, name) if !rel.is_empty() && w.real_dirs.contains(rel) => {
                self.canonical(parent, w).map(|p| p.join(name))
            }
            _ => self.root.join(self.repo_rel(rel)).canonicalize().ok(),
        };
        w.canonical.insert(rel.to_owned(), c.clone());
        c
    }

    /// Adds the matches of the pattern `segments` in `dir`, a directory of
    /// the package relative to it (`""` for the package's own).
    fn walk(&self, segments: &[&str], dir: &str, w: &mut Walk<'_>) {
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
        (w.dir)(dir);
        let names = w
            .names
            .entry(dir.to_owned())
            .or_insert_with(|| self.names(dir))
            .clone();
        for (name, listed) in names.iter() {
            if !recursive && !name_matches(first, name, true) {
                continue;
            }
            let rel = if dir.is_empty() {
                name.clone()
            } else {
                format!("{dir}/{name}")
            };
            let entry = *w
                .entries
                .entry(rel.clone())
                .or_insert_with(|| self.listed_entry(&rel, *listed));
            if matches!(entry, Some(Entry::Dir | Entry::Boundary)) {
                (w.dir)(&rel);
            }
            let real = *listed == Listed::Dir;
            match entry {
                Some(Entry::Dir) if recursive => self.enter(segments, real, &rel, w),
                Some(Entry::File) if rest.is_empty() => {
                    w.out.insert(rel);
                }
                Some(Entry::Dir) if rest.is_empty() => {
                    if !w.exclude_dirs {
                        w.out.insert(rel);
                    }
                }
                Some(Entry::Dir) => self.enter(rest, real, &rel, w),
                Some(Entry::File | Entry::Boundary) | None => {}
            }
        }
    }
}

/// The state of one [`Tree::expand_noting`].
struct Walk<'d> {
    exclude_dirs: bool,
    out: BTreeSet<String>,
    /// The directories entered on the way to the current one, the
    /// package's own (`""`) first, by path from the package.
    above: Vec<String>,
    /// How many of `above` are links.
    links: usize,
    /// Called with each directory read.
    dir: &'d mut dyn FnMut(&str),
    /// Each directory listed so far, by path from the package: the names
    /// of its entries and their types ([`Tree::names`]).
    names: HashMap<String, Rc<Vec<(String, Listed)>>>,
    /// Each entry looked at so far, by path from the package
    /// ([`Tree::entry`]).
    entries: HashMap<String, Option<Entry>>,
    /// The directories entered so far that are no link, by path from the
    /// package.
    real_dirs: HashSet<String>,
    /// Each directory resolved so far, by path from the package: its path,
    /// links resolved, or `None` when it cannot be ([`Tree::canonical`]).
    canonical: HashMap<String, Option<PathBuf>>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patterns_are_validated_as_bazel_does() {
        for ok in ["*.go", "a/**/b", "**", "[x]", "{a,b}", "a\\b", ".x", "(a)"] {
            assert_eq!(validate_include(ok), Ok(()), "{ok}");
            assert_eq!(validate_exclude(ok), Ok(()), "{ok}");
        }
        for (bad, why) in [
            ("", "pattern cannot be empty"),
            ("/a*", "pattern cannot be absolute"),
            ("a//b*", "empty segment not permitted"),
            ("a*/", "empty segment not permitted"),
            ("./a*", "segment '.' not permitted"),
            ("a/../b*", "segment '..' not permitted"),
            ("a**", "recursive wildcard must be its own segment"),
            ("**b/c", "recursive wildcard must be its own segment"),
            ("?.txt", "wildcard ? forbidden"),
            ("a/?/c", "wildcard ? forbidden"),
            ("/?", "wildcard ? forbidden"),
        ] {
            assert_eq!(validate_include(bad), Err(why.to_owned()), "{bad}");
        }
        for bad in ["/a*", "a//b*", "a*/", "./a*", "a/../b*", "a**"] {
            assert!(validate_exclude(bad).is_err(), "{bad}");
        }
        // removeExcludes checks only the patterns it matches segment by
        // segment.
        for ok in ["", "/a", "a//b", "../x", "?.txt", "a/?/*", "../**/*.txt"] {
            assert_eq!(validate_exclude(ok), Ok(()), "{ok}");
        }
    }

    /// Bazel 7.6.0, 8.4.2 and 9.3.3 agree with each row, failing the glob
    /// for a pattern they reject.
    #[test]
    fn include_paths_match_as_bazel_matches_them() {
        let table: &[(&str, &str, bool)] = &[
            ("*.go", "a.go", true),
            ("*.go", "a/b.go", false),
            ("*", "a", true),
            ("*", ".hidden", true),
            ("*.txt", ".hidden.txt", false),
            (".*.txt", ".hidden.txt", true),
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
            ("?.go", "a.go", false),
            // A segment without `*` is a literal name.
            ("(a)", "(a)", true),
            ("(a)", "a", false),
            ("(d)/*.txt", "(d)/x.txt", true),
            ("(d)/*.txt", "d/x.txt", false),
            ("**/(a)/f", "q/(a)/f", true),
            // One `*`, first or last: a literal suffix or prefix.
            ("*(.foo)", "x(.foo)", true),
            ("*(.foo)", "x.foo", false),
            ("x(y)*", "x(y).z", true),
            ("x(y)*", "xy.z", false),
            ("(a)*", "(a)b", true),
            ("(a)*", "ab", false),
            ("*(b)c", "a(b)c", true),
            ("*(b)c", "abc", false),
            // Any other segment is a regular expression without `(` and `)`.
            ("(x)*(z)", "xaz", true),
            ("(x)*(z)", "(x)a(z)", false),
            ("a(b)*c", "abc", true),
            ("a(b)*c", "a(b)c", false),
            ("a(*b", "a(xb", true),
            ("(*.foo)", "a.foo", true),
            ("(.x*)", ".xy", false),
            // `*` in a regular expression crosses no line terminator.
            ("a*b", "aéb", true),
            ("a*b", "a\u{105}b", false),
            ("a*b", "a\nb", false),
            ("a*b*", "a\u{105}b", false),
            ("*b", "a\u{105}b", true),
            ("*b", "a\nb", true),
        ];
        for (pattern, path, want) in table {
            assert_eq!(include_matches(pattern, path), *want, "{pattern} {path:?}");
        }
    }

    /// Bazel 7.6.0, 8.4.2 and 9.3.3 agree with each row, failing the glob
    /// for a pattern they reject.
    #[test]
    fn exclude_paths_match_as_bazel_matches_them() {
        let table: &[(&str, &str, bool)] = &[
            // Without a wildcard: the path itself.
            ("(a)", "(a)", true),
            ("(a)", "a", false),
            // `<head>**/*<tail>`: by prefix and suffix, names starting with
            // `.` included.
            ("**/*.txt", ".h.txt", true),
            ("**/*.txt", "sub/.h.txt", true),
            ("p/**/*.txt", "p/.h.txt", true),
            ("p/**/*.txt", "q/a.txt", false),
            ("**/*(t)", "a(t)", true),
            ("**/*(t)", "at", false),
            // Any other pattern, segment by segment, a segment without `*`
            // matched as a regular expression too.
            ("sub/*.txt", "sub/.h.txt", false),
            ("sub/*.txt", "sub/b.txt", true),
            ("sub/**/*.txt", ".h.txt", false),
            ("(d)/*.txt", "d/x.txt", true),
            ("(d)/*.txt", "(d)/x.txt", false),
            ("*(t)", "a(t)", true),
            ("*(t)", "at", false),
            ("**/a(*", "a(xb", true),
            ("**/a(*", "axb", false),
            // `?`: one byte.
            ("?.txt", "a.txt", true),
            ("?.txt", "ab.txt", false),
            ("?.txt", "é.txt", false),
            ("a?b", "a\nb", false),
            // A pattern Bazel rejects removes nothing.
            ("a//*", "a//b", false),
        ];
        for (pattern, path, want) in table {
            assert_eq!(exclude_matches(pattern, path), *want, "{pattern} {path:?}");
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
        assert_eq!(
            Glob::from_call(&call(r#"glob(["*"], exclude = ["?.txt", "/a"])"#)).map(|g| g.exclude),
            Some(vec!["?.txt".to_owned(), "/a".to_owned()])
        );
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
            r#"glob(["?.txt"])"#,
            r#"glob(["*"], exclude = ["a//*"])"#,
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

    #[test]
    fn expansion_notes_the_directories_it_reads() {
        let d = tree();
        let ignored = |p: &str| p == "pkg/ignored";
        let t = Tree {
            root: d.path(),
            pkg: "pkg",
            ignored_dir: &ignored,
        };
        let noted = |include: &str| {
            let g = Glob {
                include: vec![include.to_owned()],
                exclude: Vec::new(),
                exclude_directories: true,
                allow_empty: None,
            };
            let mut dirs = BTreeSet::new();
            let files = t.expand_noting(&g, &mut |d| {
                dirs.insert(d.to_owned());
            });
            assert_eq!(files, t.expand(&g), "{include}");
            dirs.into_iter().collect::<Vec<_>>()
        };
        assert_eq!(noted("*.txt"), [""]);
        // Every directory examined, a subpackage or ignored one whose BUILD
        // file was looked for included, so a BUILD file added there counts.
        assert_eq!(
            noted("**/*.txt"),
            [
                "",
                "BUILD",
                "BUILD.bazel.d",
                "dir",
                "dir/deep",
                "ignored",
                "sub"
            ]
        );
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

    #[cfg(unix)]
    #[test]
    fn expansion_stops_at_a_directory_below_a_link_that_is_above_it() {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(d.path().join("pkg/sub")).unwrap();
        for f in ["top.txt", "pkg/a.txt", "pkg/sub/b.txt"] {
            std::fs::write(d.path().join(f), "").unwrap();
        }
        std::os::unix::fs::symlink("../..", d.path().join("pkg/sub/out")).unwrap();
        let t = Tree {
            root: d.path(),
            pkg: "pkg",
            ignored_dir: &|_| false,
        };
        let g = Glob {
            include: vec!["**/*.txt".into()],
            exclude: Vec::new(),
            exclude_directories: true,
            allow_empty: None,
        };
        let got: Vec<String> = t.expand(&g).into_iter().collect();
        assert_eq!(got, ["a.txt", "sub/b.txt", "sub/out/top.txt"]);
    }

    #[cfg(unix)]
    #[test]
    fn expansion_leaves_out_dangling_links() {
        let d = tree();
        std::os::unix::fs::symlink("missing", d.path().join("pkg/dangling.txt")).unwrap();
        std::os::unix::fs::symlink("missing", d.path().join("pkg/dir/gone")).unwrap();
        std::os::unix::fs::symlink("a.txt", d.path().join("pkg/link.txt")).unwrap();
        let t = Tree {
            root: d.path(),
            pkg: "pkg",
            ignored_dir: &|_| false,
        };
        for exclude_directories in [true, false] {
            let g = Glob {
                include: vec!["**".into()],
                exclude: Vec::new(),
                exclude_directories,
                allow_empty: None,
            };
            let got = t.expand(&g);
            assert!(got.contains("link.txt"));
            assert!(!got.contains("dangling.txt"));
            assert!(!got.contains("dir/gone"));
            assert!(!t.holds(&g, "dangling.txt"));
            assert!(t.holds(&g, "link.txt"));
        }
    }
}
