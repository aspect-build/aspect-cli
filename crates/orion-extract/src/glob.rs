//! Path globs with doublestar semantics, as Gazelle matches `exclude`,
//! `follow` and `ignore_directories` patterns (bmatcuk/doublestar v4):
//!
//! - `*` matches any run of characters other than `/`, `?` one of them;
//! - `**` as a whole path segment matches zero or more segments, so `a/**`
//!   matches `a` itself; inside a segment it is `*`;
//! - `[abc]`, `[a-z]` and `[!a]` or `[^a]` match one character of a class;
//! - `{x,y}` matches either alternative, which may contain `/`;
//! - `\` escapes the next character.

/// Why a pattern is malformed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BadPattern;

impl std::fmt::Display for BadPattern {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("syntax error in pattern")
    }
}

impl std::error::Error for BadPattern {}

/// Checks that `pattern` is well formed, as `doublestar.Match(pattern, "x")`
/// does before Gazelle accepts a pattern.
pub fn validate(pattern: &str) -> Result<(), BadPattern> {
    let b = pattern.as_bytes();
    let mut i = 0;
    let mut braces = 0usize;
    while i < b.len() {
        match b[i] {
            b'\\' => {
                if i + 1 >= b.len() {
                    return Err(BadPattern);
                }
                i += 2;
                continue;
            }
            b'[' => {
                let end = class_end(b, i).ok_or(BadPattern)?;
                i = end + 1;
                continue;
            }
            b'{' => braces += 1,
            b'}' if braces > 0 => braces -= 1,
            _ => {}
        }
        i += 1;
    }
    if braces > 0 {
        return Err(BadPattern);
    }
    Ok(())
}

/// Whether `path` matches `pattern`; a malformed pattern matches nothing.
pub fn matches(pattern: &str, path: &str) -> bool {
    matches_any(&[pattern], path)
}

/// Whether any of `patterns` matches `path`. The walk asks this of every
/// file and directory against every inherited `exclude`, so a pattern
/// without metacharacters is compared as a string, and `path` is split
/// into segments at most once.
pub fn matches_any<S: AsRef<str>>(patterns: &[S], path: &str) -> bool {
    let mut names: Option<Vec<&str>> = None;
    patterns.iter().any(|p| {
        let pattern = p.as_ref();
        if is_literal(pattern) {
            return pattern == path;
        }
        if validate(pattern).is_err() {
            return false;
        }
        let names = names.get_or_insert_with(|| path.split('/').collect());
        let alt_matches = |alt: &str| {
            let segs: Vec<&str> = alt.split('/').collect();
            match_segments(&segs, names)
        };
        if pattern.contains('{') {
            expand_braces(pattern).iter().any(|alt| alt_matches(alt))
        } else {
            alt_matches(pattern)
        }
    })
}

/// Whether `pattern` has no metacharacter, so it matches only itself.
fn is_literal(pattern: &str) -> bool {
    !pattern
        .bytes()
        .any(|b| matches!(b, b'*' | b'?' | b'[' | b'{' | b'\\'))
}

fn match_segments(pat: &[&str], names: &[&str]) -> bool {
    match pat.split_first() {
        None => names.is_empty(),
        Some((&"**", rest)) => (0..=names.len()).any(|i| match_segments(rest, &names[i..])),
        Some((seg, rest)) => match names.split_first() {
            Some((name, names)) => {
                match_segment(seg.as_bytes(), name.as_bytes()) && match_segments(rest, names)
            }
            None => false,
        },
    }
}

/// The index of the `]` closing the class that opens at `start`.
fn class_end(b: &[u8], start: usize) -> Option<usize> {
    let mut i = start + 1;
    if i < b.len() && (b[i] == b'!' || b[i] == b'^') {
        i += 1;
    }
    let first = i;
    while i < b.len() {
        match b[i] {
            b'\\' => i += 2,
            b']' if i > first => return Some(i),
            _ => i += 1,
        }
    }
    None
}

fn match_segment(p: &[u8], s: &[u8]) -> bool {
    let Some((&c, rest)) = p.split_first() else {
        return s.is_empty();
    };
    match c {
        b'*' => {
            let rest = {
                let mut r = rest;
                while let Some((b'*', more)) = r.split_first() {
                    r = more;
                }
                r
            };
            (0..=s.len()).any(|i| match_segment(rest, &s[i..]))
        }
        b'?' => {
            let n = char_len(s);
            n > 0 && match_segment(rest, &s[n..])
        }
        b'[' => {
            let Some(end) = class_end(p, 0) else {
                return false;
            };
            let n = char_len(s);
            n > 0 && class_matches(&p[1..end], &s[..n]) && match_segment(&p[end + 1..], &s[n..])
        }
        b'\\' if !rest.is_empty() => {
            !s.is_empty() && s[0] == rest[0] && match_segment(&rest[1..], &s[1..])
        }
        _ => !s.is_empty() && s[0] == c && match_segment(rest, &s[1..]),
    }
}

/// The byte length of the first UTF-8 character of `s`.
fn char_len(s: &[u8]) -> usize {
    std::str::from_utf8(s)
        .ok()
        .and_then(|t| t.chars().next())
        .map(char::len_utf8)
        .unwrap_or(usize::from(!s.is_empty()))
}

fn class_matches(class: &[u8], ch: &[u8]) -> bool {
    let (negated, class) = match class.first() {
        Some(b'!' | b'^') => (true, &class[1..]),
        _ => (false, class),
    };
    let c = std::str::from_utf8(ch).ok().and_then(|t| t.chars().next());
    let Some(c) = c else { return false };
    let text = String::from_utf8_lossy(class);
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0;
    let mut found = false;
    while i < chars.len() {
        let mut lo = chars[i];
        if lo == '\\' && i + 1 < chars.len() {
            i += 1;
            lo = chars[i];
        }
        if i + 2 < chars.len() && chars[i + 1] == '-' {
            let mut hi = chars[i + 2];
            let mut step = 3;
            if hi == '\\' && i + 3 < chars.len() {
                hi = chars[i + 3];
                step = 4;
            }
            if lo <= c && c <= hi {
                found = true;
            }
            i += step;
        } else {
            if lo == c {
                found = true;
            }
            i += 1;
        }
    }
    found != negated
}

/// Every pattern `{x,y}` alternatives produce, outermost first.
fn expand_braces(pattern: &str) -> Vec<String> {
    let b = pattern.as_bytes();
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'\\' => i += 2,
            b'[' => i = class_end(b, i).map_or(b.len(), |e| e + 1),
            b'{' => {
                let mut depth = 0;
                let mut j = i;
                let mut parts = Vec::new();
                let mut start = i + 1;
                while j < b.len() {
                    match b[j] {
                        b'\\' => {
                            j += 2;
                            continue;
                        }
                        b'{' => depth += 1,
                        b'}' => {
                            depth -= 1;
                            if depth == 0 {
                                parts.push(&pattern[start..j]);
                                break;
                            }
                        }
                        b',' if depth == 1 => {
                            parts.push(&pattern[start..j]);
                            start = j + 1;
                        }
                        _ => {}
                    }
                    j += 1;
                }
                if j >= b.len() {
                    return vec![pattern.to_owned()];
                }
                let (head, tail) = (&pattern[..i], &pattern[j + 1..]);
                return parts
                    .into_iter()
                    .flat_map(|part| expand_braces(&format!("{head}{part}{tail}")))
                    .collect();
            }
            _ => i += 1,
        }
    }
    vec![pattern.to_owned()]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn doublestar_semantics() {
        let yes = [
            ("repo1", "repo1"),
            ("**/repo2", "repo2"),
            ("**/repo2", "sub2/repo2"),
            ("**/repo3/**", "repo3"),
            ("**/repo3/**", "a/repo3/b/c"),
            ("sub*/repo4-*", "sub2/repo4-a"),
            ("*", "anything"),
            ("**", "a/b/c"),
            ("a/**", "a"),
            ("a?c", "abc"),
            ("[a-c]x", "bx"),
            ("[!a]x", "bx"),
            ("{foo,bar}/x", "bar/x"),
            ("{a/b,c}", "a/b"),
            ("a\\*", "a*"),
            ("a**b", "axxb"),
        ];
        for (p, s) in yes {
            assert!(matches(p, s), "{p} should match {s}");
        }
        let no = [
            ("repo1", "sub2/repo1"),
            ("*", "a/b"),
            ("sub*/repo4-*", "x/sub2/repo4-a"),
            ("a?c", "a/c"),
            ("[!a]x", "ax"),
            ("a\\*", "ab"),
            ("a**b", "a/b"),
        ];
        for (p, s) in no {
            assert!(!matches(p, s), "{p} should not match {s}");
        }
    }

    #[test]
    fn literal_patterns_match_only_themselves() {
        assert!(is_literal("pkg/kv/kvpb/batch_generated.go"));
        assert!(is_literal("a]b}c"));
        assert!(!is_literal("**/x.go"));
        assert!(!is_literal("a\\b"));
        assert!(matches("a]b}c", "a]b}c"));
        assert!(matches("a/b", "a/b"));
        assert!(!matches("a/b", "a/b/c"));
        assert!(!matches("a/b", "a"));
        assert!(matches_any(&["x", "**/*.eg.go", "{p,q}/r"], "q/r"));
        assert!(matches_any(&["x", "**/*.eg.go"], "a/b.eg.go"));
        assert!(!matches_any(&["x", "[abc", "**/*.eg.go"], "a/b.go"));
        assert!(!matches_any::<&str>(&[], "a"));
    }

    #[test]
    fn malformed_patterns_are_refused() {
        assert!(validate("[abc").is_err());
        assert!(validate("{a,b").is_err());
        assert!(validate("a\\").is_err());
        assert!(validate("a/**/[bc]{d,e}").is_ok());
        assert!(!matches("[abc", "a"));
    }
}
