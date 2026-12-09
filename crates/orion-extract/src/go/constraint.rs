//! Build constraints as Gazelle's Go language reads them: Go's
//! `go/build/constraint` parser for `//go:build` and `// +build` lines, the
//! file-header scan of `go/build` (`parseFileHeader`, `readComments`), and
//! Gazelle's normalisation (`newBuildTags`: negations pushed down to tags,
//! and dropped from the tags Gazelle always treats as satisfied).
//!
//! A normalised expression is returned in postfix form (see
//! [`Constraint::postfix`]): each token a tag, a tag negated with a leading
//! `!`, `&&` or `||`. Since negations sit on tags only, that list is all an
//! evaluator needs.

use std::sync::OnceLock;

use regex::Regex;

/// A build constraint expression.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Expr {
    Tag(String),
    Not(Box<Expr>),
    And(Box<Expr>, Box<Expr>),
    Or(Box<Expr>, Box<Expr>),
}

fn and(x: Expr, y: Expr) -> Expr {
    Expr::And(Box::new(x), Box::new(y))
}

fn or(x: Expr, y: Expr) -> Expr {
    Expr::Or(Box::new(x), Box::new(y))
}

fn not(x: Expr) -> Expr {
    Expr::Not(Box::new(x))
}

/// The largest expression `parse_expr` accepts, as Go's `maxSize`.
const MAX_SIZE: usize = 1000;

/// Whether `c` may appear in a tag: Go's `unicode.IsLetter`,
/// `unicode.IsDigit`, `_` or `.`.
fn is_tag_char(c: char) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    if c.is_ascii() {
        return c.is_ascii_alphanumeric() || c == '_' || c == '.';
    }
    let re = RE
        .get_or_init(|| Regex::new(r"^[\p{L}\p{Nd}]$").expect("the tag character class compiles"));
    re.is_match(c.encode_utf8(&mut [0; 4]))
}

/// Go's `strings.TrimSpace`.
pub(crate) fn trim_space(s: &str) -> &str {
    s.trim_matches(char::is_whitespace)
}

/// Go's `bytes.TrimSpace`: leading and trailing white space removed, where
/// bytes that are not valid UTF-8 are not white space.
pub(crate) fn trim_space_bytes(b: &[u8]) -> &[u8] {
    let mut start = 0;
    while start < b.len() {
        match decode(&b[start..]) {
            Some((c, n)) if c.is_whitespace() => start += n,
            _ => break,
        }
    }
    let mut end = b.len();
    'trim: while end > start {
        for k in (end.saturating_sub(4).max(start)..end).rev() {
            if b[k] & 0xC0 == 0x80 {
                continue;
            }
            match decode(&b[k..end]) {
                Some((c, n)) if k + n == end && c.is_whitespace() => {
                    end = k;
                    continue 'trim;
                }
                _ => break 'trim,
            }
        }
        break;
    }
    &b[start..end]
}

/// The first character of `b` and its length, or None for bytes that are
/// not valid UTF-8.
pub(crate) fn decode(b: &[u8]) -> Option<(char, usize)> {
    let n = match b.first()? {
        0x00..=0x7F => 1,
        0xC0..=0xDF => 2,
        0xE0..=0xEF => 3,
        0xF0..=0xF7 => 4,
        _ => return None,
    };
    let s = std::str::from_utf8(b.get(..n)?).ok()?;
    s.chars().next().map(|c| (c, n))
}

/// Go's `constraint.Parse`: a `//go:build` or `// +build` line.
pub fn parse(line: &str) -> Result<Expr, String> {
    if let Some(text) = split_go_build(line) {
        return parse_expr(text);
    }
    if let Some(text) = split_plus_build(line) {
        return parse_plus_build_expr(text);
    }
    Err("not a build constraint".to_owned())
}

fn split_go_build(line: &str) -> Option<&str> {
    let line = line.strip_suffix('\n').unwrap_or(line);
    if line.contains('\n') || !line.starts_with("//go:build") {
        return None;
    }
    let line = &trim_space(line)["//go:build".len()..];
    let trim = trim_space(line);
    if line.len() == trim.len() && !line.is_empty() {
        return None;
    }
    Some(trim)
}

/// Go's `constraint.IsPlusBuild`.
pub fn is_plus_build(line: &str) -> bool {
    split_plus_build(line).is_some()
}

fn split_plus_build(line: &str) -> Option<&str> {
    let line = line.strip_suffix('\n').unwrap_or(line);
    if line.contains('\n') {
        return None;
    }
    let line = trim_space(line.strip_prefix("//")?);
    let line = line.strip_prefix("+build")?;
    let trim = trim_space(line);
    if line.len() == trim.len() && !line.is_empty() {
        return None;
    }
    Some(trim)
}

struct ExprParser<'a> {
    s: &'a str,
    i: usize,
    tok: &'a str,
    is_tag: bool,
    size: usize,
}

fn parse_expr(text: &str) -> Result<Expr, String> {
    let mut p = ExprParser {
        s: text,
        i: 0,
        tok: "",
        is_tag: false,
        size: 0,
    };
    let x = p.or()?;
    if !p.tok.is_empty() {
        return Err(format!("unexpected token {}", p.tok));
    }
    Ok(x)
}

impl<'a> ExprParser<'a> {
    fn or(&mut self) -> Result<Expr, String> {
        let mut x = self.and()?;
        while self.tok == "||" {
            x = or(x, self.and()?);
        }
        Ok(x)
    }

    fn and(&mut self) -> Result<Expr, String> {
        let mut x = self.not()?;
        while self.tok == "&&" {
            x = and(x, self.not()?);
        }
        Ok(x)
    }

    fn not(&mut self) -> Result<Expr, String> {
        self.size += 1;
        if self.size > MAX_SIZE {
            return Err("build expression too large".to_owned());
        }
        self.lex()?;
        if self.tok == "!" {
            self.lex()?;
            if self.tok == "!" {
                return Err("double negation not allowed".to_owned());
            }
            return Ok(not(self.atom()?));
        }
        self.atom()
    }

    fn atom(&mut self) -> Result<Expr, String> {
        if self.tok == "(" {
            let x = self.or().map_err(|e| {
                if e == "unexpected end of expression" {
                    "missing close paren".to_owned()
                } else {
                    e
                }
            })?;
            if self.tok != ")" {
                return Err("missing close paren".to_owned());
            }
            self.lex()?;
            return Ok(x);
        }
        if !self.is_tag {
            if self.tok.is_empty() {
                return Err("unexpected end of expression".to_owned());
            }
            return Err(format!("unexpected token {}", self.tok));
        }
        let tok = self.tok.to_owned();
        self.lex()?;
        Ok(Expr::Tag(tok))
    }

    fn lex(&mut self) -> Result<(), String> {
        self.is_tag = false;
        let b = self.s.as_bytes();
        while self.i < b.len() && (b[self.i] == b' ' || b[self.i] == b'\t') {
            self.i += 1;
        }
        if self.i >= b.len() {
            self.tok = "";
            return Ok(());
        }
        match b[self.i] {
            b'(' | b')' | b'!' => {
                self.tok = &self.s[self.i..self.i + 1];
                self.i += 1;
                return Ok(());
            }
            c @ (b'&' | b'|') => {
                if self.i + 1 >= b.len() || b[self.i + 1] != c {
                    return Err(format!("invalid syntax at {}", c as char));
                }
                self.tok = &self.s[self.i..self.i + 2];
                self.i += 2;
                return Ok(());
            }
            _ => {}
        }
        let rest = &self.s[self.i..];
        let len = rest
            .char_indices()
            .find(|&(_, c)| !is_tag_char(c))
            .map_or(rest.len(), |(i, _)| i);
        if len == 0 {
            let c = rest.chars().next().unwrap_or('\u{fffd}');
            return Err(format!("invalid syntax at {c}"));
        }
        self.tok = &self.s[self.i..self.i + len];
        self.i += len;
        self.is_tag = true;
        Ok(())
    }
}

fn is_valid_tag(word: &str) -> bool {
    !word.is_empty() && word.chars().all(is_tag_char)
}

fn parse_plus_build_expr(text: &str) -> Result<Expr, String> {
    const MAX_OLD_SIZE: usize = 100;
    let mut size = 0;
    let mut x: Option<Expr> = None;
    for clause in text.split(char::is_whitespace).filter(|s| !s.is_empty()) {
        let mut y: Option<Expr> = None;
        for lit in clause.split(',') {
            let z = if lit.starts_with("!!") || lit == "!" {
                Expr::Tag("ignore".to_owned())
            } else {
                let (neg, lit) = match lit.strip_prefix('!') {
                    Some(rest) => (true, rest),
                    None => (false, lit),
                };
                let z = Expr::Tag(if is_valid_tag(lit) { lit } else { "ignore" }.to_owned());
                if neg { not(z) } else { z }
            };
            y = Some(match y {
                None => z,
                Some(y) => {
                    size += 1;
                    if size > MAX_OLD_SIZE {
                        return Err("expression too complex for // +build lines".to_owned());
                    }
                    and(y, z)
                }
            });
        }
        let y = y.expect("a clause has at least one literal");
        x = Some(match x {
            None => y,
            Some(x) => {
                size += 1;
                if size > MAX_OLD_SIZE {
                    return Err("expression too complex for // +build lines".to_owned());
                }
                or(x, y)
            }
        });
    }
    Ok(x.unwrap_or_else(|| Expr::Tag("ignore".to_owned())))
}

/// Gazelle's `isDefaultIgnoredTag`: tags whose value Gazelle leaves to the
/// compiler, `cgo`, `purego`, `race`, `msan`, `goexperiment.*` and release
/// tags such as `go1.21`.
pub fn is_default_ignored_tag(tag: &str) -> bool {
    if matches!(tag, "cgo" | "purego" | "race" | "msan") || tag.starts_with("goexperiment.") {
        return true;
    }
    let b = tag.as_bytes();
    if b.len() < 5 || !tag.starts_with("go") {
        return false;
    }
    if !b[2].is_ascii_digit() || b[3] != b'.' {
        return false;
    }
    b[4..].iter().all(u8::is_ascii_digit)
}

/// Gazelle's `pushNot`: De Morgan's laws applied until only tags are
/// negated.
fn push_not(x: Expr, negate: bool) -> Expr {
    match x {
        Expr::Not(inner) => match *inner {
            Expr::Tag(t) if !negate => not(Expr::Tag(t)),
            other => push_not(other, !negate),
        },
        Expr::Tag(t) => {
            if negate {
                not(Expr::Tag(t))
            } else {
                Expr::Tag(t)
            }
        }
        Expr::And(a, b) => {
            let (a, b) = (push_not(*a, negate), push_not(*b, negate));
            if negate { or(a, b) } else { and(a, b) }
        }
        Expr::Or(a, b) => {
            let (a, b) = (push_not(*a, negate), push_not(*b, negate));
            if negate { and(a, b) } else { or(a, b) }
        }
    }
}

/// Gazelle's `dropNegationForIgnoredTags` for its default ignored tags.
fn drop_ignored_negations(x: Expr) -> Expr {
    match x {
        Expr::Tag(t) => Expr::Tag(t),
        Expr::Not(inner) => match *inner {
            Expr::Tag(t) if is_default_ignored_tag(&t) => Expr::Tag(t),
            other => not(drop_ignored_negations(other)),
        },
        Expr::And(a, b) => and(drop_ignored_negations(*a), drop_ignored_negations(*b)),
        Expr::Or(a, b) => or(drop_ignored_negations(*a), drop_ignored_negations(*b)),
    }
}

/// A normalised constraint: Gazelle's `buildTags`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Constraint {
    pub expr: Expr,
}

impl Constraint {
    /// Gazelle's `newBuildTags`.
    pub fn new(x: Expr) -> Constraint {
        Constraint {
            expr: drop_ignored_negations(push_not(x, false)),
        }
    }

    /// The tags the expression names, in order, repeats included: Gazelle's
    /// `rawTags`.
    pub fn tags(&self) -> Vec<String> {
        fn walk(x: &Expr, out: &mut Vec<String>) {
            match x {
                Expr::Tag(t) => out.push(t.clone()),
                Expr::Not(x) => walk(x, out),
                Expr::And(a, b) | Expr::Or(a, b) => {
                    walk(a, out);
                    walk(b, out);
                }
            }
        }
        let mut out = Vec::new();
        walk(&self.expr, &mut out);
        out
    }

    /// The expression in postfix order: a tag, `!` and a tag, `&&` or `||`.
    pub fn postfix(&self) -> Vec<String> {
        fn walk(x: &Expr, out: &mut Vec<String>) {
            match x {
                Expr::Tag(t) => out.push(t.clone()),
                Expr::Not(x) => match &**x {
                    Expr::Tag(t) => out.push(format!("!{t}")),
                    _ => unreachable!("negations sit on tags once pushed down"),
                },
                Expr::And(a, b) => {
                    walk(a, out);
                    walk(b, out);
                    out.push("&&".to_owned());
                }
                Expr::Or(a, b) => {
                    walk(a, out);
                    walk(b, out);
                    out.push("||".to_owned());
                }
            }
        }
        let mut out = Vec::new();
        walk(&self.expr, &mut out);
        out
    }
}

/// Gazelle's `matchAuto`: the tags of a `#cgo` line read as a `//go:build`
/// expression when they use `&`, `|` or parentheses, else as a `// +build`
/// line.
pub fn match_auto(tokens: &[&str]) -> Result<Option<Constraint>, String> {
    if tokens.is_empty() {
        return Ok(None);
    }
    let text = tokens.join(" ");
    let line = if text.contains(['&', '|', '(', ')']) {
        format!("//go:build {text}")
    } else {
        format!("// +build {text}")
    };
    parse(&line).map(|x| Some(Constraint::new(x)))
}

const GO_BUILD_COMMENT: &[u8] = b"//go:build";

fn is_go_build_comment(line: &[u8]) -> bool {
    let Some(rest) = line.strip_prefix(GO_BUILD_COMMENT) else {
        return false;
    };
    rest.is_empty() || trim_space_bytes(rest).len() < rest.len()
}

/// `go/build`'s `parseFileHeader`: the leading run of comments and blank
/// lines up to the last blank line before the first other line, and the
/// `//go:build` line among them.
fn parse_file_header(content: &[u8]) -> Result<(&[u8], Option<&[u8]>), String> {
    let mut end = 0;
    let mut p = content;
    let mut ended = false;
    let mut in_slash_star = false;
    let mut go_build: Option<&[u8]> = None;
    'lines: while !p.is_empty() {
        let mut line = p;
        match p.iter().position(|&b| b == b'\n') {
            Some(i) => {
                line = &p[..i];
                p = &p[i + 1..];
            }
            None => p = &p[p.len()..],
        }
        line = trim_space_bytes(line);
        if line.is_empty() && !ended {
            end = content.len() - p.len();
            continue;
        }
        if !line.starts_with(b"//") {
            ended = true;
        }
        if !in_slash_star && is_go_build_comment(line) {
            if go_build.is_some() {
                return Err("multiple //go:build comments".to_owned());
            }
            go_build = Some(line);
        }
        while !line.is_empty() {
            if in_slash_star {
                match find(line, b"*/") {
                    Some(i) => {
                        in_slash_star = false;
                        line = trim_space_bytes(&line[i + 2..]);
                        continue;
                    }
                    None => continue 'lines,
                }
            }
            if line.starts_with(b"//") {
                continue 'lines;
            }
            if line.starts_with(b"/*") {
                in_slash_star = true;
                line = trim_space_bytes(&line[2..]);
                continue;
            }
            break 'lines;
        }
    }
    Ok((&content[..end], go_build))
}

pub(crate) fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// The longest line `bufio.Scanner` accepts, which bounds the `// +build`
/// scan as in Gazelle.
const MAX_SCAN_TOKEN_SIZE: usize = 64 * 1024;

/// Gazelle's `readTagsFromContent`: the `//go:build` line of the file
/// header, else its `// +build` lines combined with `&&`; None without
/// either.
pub fn read_tags(content: &[u8]) -> Result<Option<Constraint>, String> {
    let (mut content, go_build) = parse_file_header(content)?;
    if let Some(line) = go_build {
        let x = parse(&String::from_utf8_lossy(line))?;
        return Ok(Some(Constraint::new(x)));
    }
    let mut full: Option<Expr> = None;
    while !content.is_empty() {
        let line;
        match content.iter().position(|&b| b == b'\n') {
            Some(i) => {
                line = &content[..i];
                content = &content[i + 1..];
            }
            None => {
                line = content;
                content = &[];
            }
        }
        if line.len() >= MAX_SCAN_TOKEN_SIZE {
            return Err("bufio.Scanner: token too long".to_owned());
        }
        let line = trim_space_bytes(line);
        if !line.starts_with(b"//") || find(line, b"+build").is_none() {
            continue;
        }
        let text = String::from_utf8_lossy(line);
        if !is_plus_build(&text) {
            continue;
        }
        let x = parse(&text)?;
        full = Some(match full {
            Some(f) => and(f, x),
            None => x,
        });
    }
    Ok(full.map(Constraint::new))
}

/// `go/build`'s `readComments`: the leading comments and white space of a
/// file (after a UTF-8 byte order mark), or the error that ends them: a NUL
/// byte, an unterminated `/*` comment, or a `/` that starts no comment.
pub fn read_comments(content: &[u8]) -> Result<&[u8], String> {
    let src = content.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(content);
    let mut i = 0;
    let nul = || Err("unexpected NUL in input".to_owned());
    let syntax = || Err("syntax error".to_owned());
    loop {
        let Some(&c) = src.get(i) else { return Ok(src) };
        match c {
            0 => return nul(),
            b' ' | b'\x0c' | b'\t' | b'\r' | b'\n' | b';' => i += 1,
            b'/' => match src.get(i + 1) {
                None => return syntax(),
                Some(0) => return nul(),
                Some(b'/') => {
                    i += 2;
                    while let Some(&c) = src.get(i) {
                        if c == 0 {
                            return nul();
                        }
                        i += 1;
                        if c == b'\n' {
                            break;
                        }
                    }
                }
                Some(b'*') => {
                    i += 2;
                    loop {
                        match src.get(i) {
                            None => return syntax(),
                            Some(0) => return nul(),
                            Some(b'*') if src.get(i + 1) == Some(&b'/') => {
                                i += 2;
                                break;
                            }
                            Some(_) => i += 1,
                        }
                    }
                }
                Some(_) => return syntax(),
            },
            _ => return Ok(&src[..i]),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(s: &str) -> Expr {
        Expr::Tag(s.to_owned())
    }

    fn postfix(src: &str) -> Vec<String> {
        read_tags(src.as_bytes()).unwrap().unwrap().postfix()
    }

    #[test]
    fn parses_go_build_and_plus_build_lines() {
        assert_eq!(
            parse("//go:build linux && !cgo").unwrap(),
            and(t("linux"), not(t("cgo")))
        );
        assert_eq!(
            parse("// +build linux,386 darwin,!cgo").unwrap(),
            or(and(t("linux"), t("386")), and(t("darwin"), not(t("cgo"))))
        );
        assert_eq!(parse("// +build !!x").unwrap(), t("ignore"));
        assert_eq!(parse("// +build").unwrap(), t("ignore"));
        assert_eq!(
            parse("//go:build (a || b) && c").unwrap(),
            and(or(t("a"), t("b")), t("c"))
        );
        for (bad, err) in [
            ("//go:build !!a", "double negation not allowed"),
            ("//go:build (a", "missing close paren"),
            ("//go:build a &", "invalid syntax at &"),
            ("//go:build a b", "unexpected token b"),
            ("//go:build", "unexpected end of expression"),
            ("//go:buildx", "not a build constraint"),
            ("// x", "not a build constraint"),
        ] {
            assert_eq!(parse(bad).unwrap_err(), err, "{bad}");
        }
        assert!(parse("//go:build é_1").is_ok());
    }

    #[test]
    fn normalises_as_gazelle() {
        let c = Constraint::new(parse("//go:build !(linux && amd64) || !cgo").unwrap());
        assert_eq!(c.postfix(), vec!["!linux", "!amd64", "||", "cgo", "||"]);
        assert_eq!(c.tags(), vec!["linux", "amd64", "cgo"]);
        let c = Constraint::new(parse("//go:build !go1.21 && !foo").unwrap());
        assert_eq!(c.postfix(), vec!["go1.21", "!foo", "&&"]);
        assert!(is_default_ignored_tag("goexperiment.range"));
        assert!(is_default_ignored_tag("go1.21"));
        assert!(!is_default_ignored_tag("go1"));
        assert!(!is_default_ignored_tag("go1.x"));
    }

    /// Gazelle's `TestGoFileInfo` build tag cases and `go/build`'s header
    /// rules.
    #[test]
    fn reads_file_headers() {
        assert_eq!(
            postfix("// +build linux darwin\n\n// +build !ignore\n\npackage foo\n"),
            vec!["linux", "darwin", "||", "!ignore", "&&"]
        );
        assert_eq!(
            postfix(
                "// Copyright 2017\n\n// +build darwin dragonfly freebsd netbsd openbsd\n\n// Package route provides\n// facilities.\npackage route\n"
            ),
            vec![
                "darwin",
                "dragonfly",
                "||",
                "freebsd",
                "||",
                "netbsd",
                "||",
                "openbsd",
                "||"
            ]
        );
        assert_eq!(
            postfix("//go:build a\n// +build b\n\npackage x\n"),
            vec!["a"]
        );
        assert_eq!(read_tags(b"// +build a\npackage x\n").unwrap(), None);
        assert_eq!(read_tags(b"package x\n// +build a\n\n").unwrap(), None);
        assert_eq!(
            read_tags(b"//go:build a\n//go:build b\n").unwrap_err(),
            "multiple //go:build comments"
        );
        assert_eq!(postfix("/* x\n*/\n//go:build a\n\npackage x\n"), vec!["a"]);
        assert_eq!(
            read_tags(b"/*\n//go:build a\n*/\n\npackage x\n").unwrap(),
            None
        );
    }

    #[test]
    fn reads_leading_comments() {
        assert_eq!(
            read_comments(b"// a\n/* b */ ; x").unwrap(),
            b"// a\n/* b */ ; "
        );
        assert_eq!(read_comments(b"\xEF\xBB\xBF// a\n").unwrap(), b"// a\n");
        assert!(read_comments(b"/* a").is_err());
        assert!(read_comments(b"/ a").is_err());
        assert!(read_comments(b"// a\0").is_err());
        assert_eq!(read_comments(b"#include <a.h>").unwrap(), b"");
    }

    #[test]
    fn cgo_conditions() {
        let c = match_auto(&["foo", "bar,!baz"]).unwrap().unwrap();
        assert_eq!(c.postfix(), vec!["foo", "bar", "!baz", "&&", "||"]);
        assert_eq!(c.tags(), vec!["foo", "bar", "baz"]);
        let c = match_auto(&["linux", "&&", "!cgo"]).unwrap().unwrap();
        assert_eq!(c.postfix(), vec!["linux", "cgo", "&&"]);
        assert_eq!(match_auto(&[]).unwrap(), None);
    }

    #[test]
    fn trims_space_as_go() {
        assert_eq!(trim_space_bytes(b" \t a b \n"), b"a b");
        assert_eq!(trim_space_bytes("\u{a0}a\u{85}".as_bytes()), b"a");
        assert_eq!(trim_space_bytes(b"\xff "), b"\xff");
        assert_eq!(trim_space_bytes(b"   "), b"");
    }
}
