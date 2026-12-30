//! Bazel labels as Gazelle's `label` package reads and writes them: parsed
//! loosely, printed in their shortest form, made absolute against a package
//! and relative to one.

use std::fmt;

/// A label: `@repo//pkg:name`, or `:name` when relative.
#[derive(Debug, Clone, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Label {
    /// The repository name without `@`; `@` itself for the main repository
    /// spelled `@//`.
    pub repo: String,
    pub pkg: String,
    pub name: String,
    /// Written without a repository or package, as `:name` or `name`.
    pub relative: bool,
    /// Written with `@@`.
    pub canonical: bool,
}

/// Why a string is not a label.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseError(String);

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ParseError {}

fn is_repo_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '~' | '+' | '-')
}

/// Printable ASCII except `:` and `\`, the characters Gazelle accepts in a
/// package, and Gazelle v1 in a target name.
fn is_pkg_char(c: char) -> bool {
    matches!(c, '\x20'..='\x39' | '\x3B'..='\x5B' | '\x5D'..='\x7E')
}

/// Any character but an ASCII control character, `:` and `\`, the
/// characters Gazelle v2 accepts in a target name: the package characters
/// and any non-ASCII one.
fn is_name_char(c: char) -> bool {
    !matches!(c, '\x00'..='\x1F' | ':' | '\\' | '\x7F')
}

/// Which characters [`Label::parse_as`] accepts, and whether it takes an
/// empty name.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Check {
    /// Gazelle v2's: a name may hold non-ASCII characters.
    V2,
    /// The Gazelle v1 core aspect-gazelle runs on: a name takes only the
    /// characters a package does.
    V1,
    /// Any character.
    None,
    /// Any character, and a `:` with nothing after it is an empty name.
    Core,
}

impl Label {
    /// A label for target `name` in package `pkg` of repository `repo`.
    pub fn new(repo: &str, pkg: &str, name: &str) -> Label {
        Label {
            repo: repo.to_owned(),
            pkg: pkg.to_owned(),
            name: name.to_owned(),
            relative: false,
            canonical: false,
        }
    }

    /// Parses `s`, as Gazelle's `label.Parse`. The core runs under both
    /// references, so the error quotes `s` under the default
    /// [`orion_axl::go_quote::Unicode`], Gazelle v2's.
    pub fn parse(s: &str) -> Result<Label, ParseError> {
        Label::parse_as(s, Check::V2)
    }

    /// Parses `s` as [`Label::parse`] does, but as the Gazelle v1 core
    /// aspect-gazelle runs on: a name takes only the characters a package
    /// does, so a non-ASCII one is refused.
    pub fn parse_v1(s: &str) -> Result<Label, ParseError> {
        Label::parse_as(s, Check::V1)
    }

    /// Parses `s` as [`Label::parse`] does, but accepts any character in the
    /// repository, package and name, so a directory or file named with
    /// characters `label.Parse` refuses (such as a non-ASCII package) still
    /// makes a label. An empty name is refused, as Bazel refuses it: setup
    /// reads the labels a user writes with it.
    pub fn parse_unchecked(s: &str) -> Result<Label, ParseError> {
        Label::parse_as(s, Check::None)
    }

    /// Parses `s` as [`Label::parse_unchecked`] does, but takes a `:` with
    /// nothing after it as an empty name: for a label of a rule Orion itself
    /// names, which Gazelle holds as a `label.Label` it never parses, such as
    /// `//pkg:`, the `bzl_library` of a file named `.bzl`. AXL's
    /// `labels.parse_unchecked` splits a label the same way.
    pub fn parse_core(s: &str) -> Result<Label, ParseError> {
        Label::parse_as(s, Check::Core)
    }

    fn parse_as(s: &str, check: Check) -> Result<Label, ParseError> {
        let orig = s;
        let err = |what: &str| {
            Err(ParseError(format!(
                "label parse error: {what}: {}",
                orion_axl::go_quote::quote(orig, Default::default())
            )))
        };
        let checks_chars = matches!(check, Check::V2 | Check::V1);
        let mut s = s;
        let mut relative = true;
        let mut canonical = false;
        let mut repo = String::new();
        if s.starts_with("@@") {
            s = &s[1..];
            canonical = true;
        }
        let owned;
        if let Some(rest) = s.strip_prefix('@') {
            relative = false;
            match rest.find("//") {
                Some(0) => {
                    repo = "@".to_owned();
                    s = rest;
                }
                Some(end) => {
                    repo = rest[..end].to_owned();
                    s = &rest[end..];
                }
                None => {
                    repo = rest.to_owned();
                    owned = format!("//:{rest}");
                    s = &owned;
                }
            }
            if checks_chars && repo != "@" && !repo.chars().all(is_repo_char) {
                return err("repository has invalid characters");
            }
        }
        let mut pkg = String::new();
        if let Some(rest) = s.strip_prefix("//") {
            relative = false;
            match rest.find(':') {
                None => {
                    pkg = rest.to_owned();
                    s = "";
                }
                Some(end) => {
                    pkg = rest[..end].to_owned();
                    s = &rest[end..];
                }
            }
            if checks_chars && !pkg.chars().all(is_pkg_char) {
                return err("package has invalid characters");
            }
        }
        if s == ":" {
            if check == Check::Core {
                return Ok(Label {
                    repo,
                    pkg,
                    name: String::new(),
                    relative,
                    canonical,
                });
            }
            return err("empty name");
        }
        let mut name = s.strip_prefix(':').unwrap_or(s).to_owned();
        let name_char = match check {
            Check::V2 => is_name_char,
            Check::V1 => is_pkg_char,
            Check::None | Check::Core => |_| true,
        };
        if !name.chars().all(name_char) {
            return err("name has invalid characters");
        }
        if pkg.is_empty() && name.is_empty() {
            return err("empty package and name");
        }
        if name.is_empty() {
            name = base(&pkg).to_owned();
        }
        Ok(Label {
            repo,
            pkg,
            name,
            relative,
            canonical,
        })
    }

    /// The label with a relative one made absolute in package `pkg` of
    /// repository `repo`.
    pub fn abs(&self, repo: &str, pkg: &str) -> Label {
        if !self.relative {
            return self.clone();
        }
        Label::new(repo, pkg, &self.name)
    }

    /// The label written as briefly as it can be from package `pkg` of
    /// repository `repo`.
    pub fn rel(&self, repo: &str, pkg: &str) -> Label {
        if self.relative || self.repo != repo {
            return self.clone();
        }
        if self.pkg == pkg {
            return Label {
                name: self.name.clone(),
                relative: true,
                ..Label::default()
            };
        }
        Label {
            pkg: self.pkg.clone(),
            name: self.name.clone(),
            ..Label::default()
        }
    }

    /// Whether two labels name the same target the same way, ignoring
    /// `canonical`.
    pub fn same(&self, other: &Label) -> bool {
        self.repo == other.repo
            && self.pkg == other.pkg
            && self.name == other.name
            && self.relative == other.relative
    }
}

/// `path.Base` for a slash-separated path.
fn base(p: &str) -> &str {
    if p.is_empty() {
        return ".";
    }
    let p = p.trim_end_matches('/');
    if p.is_empty() {
        return "/";
    }
    p.rsplit('/').next().unwrap_or(p)
}

impl fmt::Display for Label {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.relative {
            return write!(f, ":{}", self.name);
        }
        let mut repo = if !self.repo.is_empty() && self.repo != "@" {
            format!("@{}", self.repo)
        } else {
            self.repo.clone()
        };
        if self.canonical && repo.starts_with('@') {
            repo.insert(0, '@');
        }
        if base(&self.pkg) == self.name {
            return write!(f, "{repo}//{}", self.pkg);
        }
        if self.pkg.is_empty() && !repo.is_empty() && repo[1..] == self.name {
            return f.write_str(&repo);
        }
        write!(f, "{repo}//{}:{}", self.pkg, self.name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_prints_like_gazelle() {
        for (input, printed) in [
            ("//:same_kind_1.bzl", "//:same_kind_1.bzl"),
            ("@rules_go//go:def.bzl", "@rules_go//go:def.bzl"),
            ("//foo/bar:bar", "//foo/bar"),
            ("//foo/bar", "//foo/bar"),
            ("@repo", "@repo"),
            ("@repo//:repo", "@repo"),
            (":x", ":x"),
            ("x", ":x"),
            ("@//a:b", "@//a:b"),
            ("@@canon//a:b", "@@canon//a:b"),
        ] {
            assert_eq!(Label::parse(input).unwrap().to_string(), printed, "{input}");
        }
        assert!(Label::parse(":").is_err());
        assert!(Label::parse("//a:b\\c").is_err());
        assert!(Label::parse("@a b//x").is_err());
        assert!(Label::parse("@r//naïve/x").is_err());
        assert!(Label::parse("//文:a").is_err());
        assert!(Label::parse("//:a\tb").is_err());
        assert!(Label::parse("//:a\u{7f}").is_err());
        for (input, pkg, name) in [
            ("//:文.csv", "", "文.csv"),
            ("@a//b:中文/文.csv", "b", "中文/文.csv"),
            (":n\u{e9}'", "", "n\u{e9}'"),
        ] {
            let l = Label::parse(input).unwrap();
            assert_eq!((l.pkg.as_str(), l.name.as_str()), (pkg, name), "{input}");
            assert!(Label::parse_v1(input).is_err(), "{input}");
        }
        assert_eq!(
            Label::parse_v1("//a:b").unwrap(),
            Label::parse("//a:b").unwrap()
        );
        let l = Label::parse_unchecked("@r//naïve/x").unwrap();
        assert_eq!(
            (l.repo.as_str(), l.pkg.as_str(), l.name.as_str()),
            ("r", "naïve/x", "x")
        );
        assert_eq!(l.rel("r", "naïve/x").to_string(), ":x");
        assert!(Label::parse_unchecked(":").is_err());
    }

    #[test]
    fn errors_quote_as_go_does() {
        for (input, err) in [
            ("//a:\u{1}", "name has invalid characters: \"//a:\\x01\""),
            (
                "//a\u{a0}",
                "package has invalid characters: \"//a\\u00a0\"",
            ),
            ("//p:", "empty name: \"//p:\""),
        ] {
            assert_eq!(
                Label::parse(input).unwrap_err().to_string(),
                format!("label parse error: {err}"),
                "{input:?}"
            );
        }
        assert_eq!(
            Label::parse_v1("//:n\u{e9}'").unwrap_err().to_string(),
            "label parse error: name has invalid characters: \"//:n\u{e9}'\""
        );
    }

    #[test]
    fn abs_and_rel() {
        let l = Label::parse(":x").unwrap().abs("", "a/b");
        assert_eq!(l.to_string(), "//a/b:x");
        assert_eq!(l.rel("", "a/b").to_string(), ":x");
        assert_eq!(l.rel("", "c").to_string(), "//a/b:x");
        assert_eq!(l.rel("other", "a/b").to_string(), "//a/b:x");
        assert_eq!(
            Label::new("", "", "same_kind_1.bzl").to_string(),
            "//:same_kind_1.bzl"
        );
    }

    #[test]
    fn core_labels_take_an_empty_name() {
        for (input, repo, pkg, from_pkg, rel) in [
            ("//p:", "", "p", "p", ":"),
            ("//p:", "", "p", "q", "//p:"),
            ("//:", "", "", "", ":"),
            ("//:", "", "", "q", "//:"),
            ("@m//:", "m", "", "", "@m//:"),
        ] {
            let l = Label::parse_core(input).unwrap();
            assert_eq!(
                (l.repo.as_str(), l.pkg.as_str(), l.name.as_str()),
                (repo, pkg, ""),
                "{input}"
            );
            assert_eq!(l.to_string(), input, "{input}");
            assert_eq!(
                l.rel("", from_pkg).to_string(),
                rel,
                "{input} from {from_pkg}"
            );
            assert!(Label::parse_unchecked(input).is_err(), "{input}");
            assert!(Label::parse(input).is_err(), "{input}");
        }
        assert_eq!(
            Label::parse_core("@r//naïve/x").unwrap(),
            Label::parse_unchecked("@r//naïve/x").unwrap()
        );
        assert!(Label::parse_core("//").is_err());
    }
}
