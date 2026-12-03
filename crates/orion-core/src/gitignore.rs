//! `.gitignore` files, as aspect-gazelle's walk honours them (its
//! `-gitignore` flag, on by default there; Gazelle has no such option).
//!
//! The walk reads the `.gitignore` of each directory it lists and adds its
//! patterns to those its parent's walk configuration carries; an entry of a
//! directory the patterns exclude is not listed, so nothing below an ignored
//! directory is either. Patterns follow aspect-gazelle's reading, which is
//! go-git's `plumbing/format/gitignore`:
//!
//! - lines are read with leading spaces and tabs trimmed; empty ones and
//!   those starting with `#` are skipped; trailing spaces go unless escaped;
//! - `!` negates, a trailing `/` matches directories only;
//! - a pattern without `/` matches the entry's name; with `/`, the path below
//!   the `.gitignore`'s directory, component by component, where `**` spans
//!   any number of components and other components match as Go's
//!   `filepath.Match` matches a name ([`go_match`]);
//! - the last pattern that matches decides; one that is malformed matches
//!   nothing.

use std::sync::Arc;

/// One pattern of a `.gitignore` file.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Pattern {
    /// The components of the `.gitignore`'s directory.
    domain: Vec<String>,
    /// The pattern's components; one for a pattern without `/`, which
    /// matches the entry's name.
    parts: Vec<String>,
    is_glob: bool,
    inclusion: bool,
    dir_only: bool,
}

/// What a pattern says about a path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Match {
    None,
    Exclude,
    Include,
}

impl Pattern {
    /// go-git's `ParsePattern`. A pattern without `/` matches the entry's name
    /// alone, as aspect-gazelle's own `simplePattern` does; go-git tries every
    /// component of the path, which comes to the same in a walk that does not
    /// list what an excluded directory holds.
    fn parse(line: &str, domain: &[String]) -> Pattern {
        let mut p = line;
        let inclusion = p.starts_with('!');
        if inclusion {
            p = &p[1..];
        }
        if !p.ends_with("\\ ") {
            p = p.trim_end_matches(' ');
        }
        let dir_only = p.ends_with('/');
        if dir_only {
            p = &p[..p.len() - 1];
        }
        Pattern {
            domain: domain.to_vec(),
            parts: p.split('/').map(str::to_owned).collect(),
            is_glob: p.contains('/'),
            inclusion,
            dir_only,
        }
    }

    fn matches(&self, path: &[&str], is_dir: bool) -> Match {
        if path.len() <= self.domain.len() || self.domain.iter().zip(path).any(|(d, p)| d != p) {
            return Match::None;
        }
        let path = &path[self.domain.len()..];
        let matched = if self.is_glob {
            self.glob_match(path, is_dir)
        } else {
            let name = path[path.len() - 1];
            !(self.dir_only && !is_dir) && go_match(&self.parts[0], name) == Ok(true)
        };
        match (matched, self.inclusion) {
            (false, _) => Match::None,
            (true, true) => Match::Include,
            (true, false) => Match::Exclude,
        }
    }

    /// go-git's `globMatch`: the pattern's components against the path's
    /// leading ones; the rest of the path need not match.
    fn glob_match(&self, mut path: &[&str], is_dir: bool) -> bool {
        let mut matched = false;
        let mut can_traverse = false;
        for (i, part) in self.parts.iter().enumerate() {
            if part.is_empty() {
                can_traverse = false;
                continue;
            }
            if part == "**" {
                if i == self.parts.len() - 1 {
                    break;
                }
                can_traverse = true;
                continue;
            }
            if part.contains("**") || path.is_empty() {
                return false;
            }
            if can_traverse {
                can_traverse = false;
                while let Some((e, rest)) = path.split_first() {
                    path = rest;
                    match go_match(part, e) {
                        Err(()) => return false,
                        Ok(true) => {
                            matched = true;
                            break;
                        }
                        Ok(false) if path.is_empty() => matched = false,
                        Ok(false) => {}
                    }
                }
            } else {
                if go_match(part, path[0]) != Ok(true) {
                    return false;
                }
                matched = true;
                path = &path[1..];
            }
        }
        !(matched && self.dir_only && !is_dir && path.is_empty()) && matched
    }
}

/// The `.gitignore` patterns in effect in a directory: its ancestors' and
/// its own, in that order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GitIgnore {
    patterns: Arc<Vec<Pattern>>,
}

impl GitIgnore {
    /// These patterns followed by those of `text`, the `.gitignore` of
    /// directory `rel`.
    pub fn with_file(&self, rel: &str, text: &str) -> GitIgnore {
        let domain: Vec<String> = if rel.is_empty() {
            Vec::new()
        } else {
            rel.split('/').map(str::to_owned).collect()
        };
        let mut patterns = (*self.patterns).clone();
        for line in text.split('\n') {
            let line = line.strip_suffix('\r').unwrap_or(line);
            let p = line.trim_start_matches([' ', '\t']);
            if p.is_empty() || p.starts_with('#') {
                continue;
            }
            patterns.push(Pattern::parse(p, &domain));
        }
        GitIgnore {
            patterns: Arc::new(patterns),
        }
    }

    /// Whether the patterns exclude `rel`, a path relative to the repository
    /// root, a directory when `is_dir`.
    pub fn excludes(&self, rel: &str, is_dir: bool) -> bool {
        if self.patterns.is_empty() {
            return false;
        }
        let path: Vec<&str> = rel.split('/').collect();
        for p in self.patterns.iter().rev() {
            match p.matches(&path, is_dir) {
                Match::None => continue,
                m => return m == Match::Exclude,
            }
        }
        false
    }
}

/// Go's `path/filepath.Match` on Unix: whether `name` matches the shell
/// pattern `pattern` (`*`, `?`, `[...]` classes with `^` negation and
/// ranges, `\` escapes), neither crossing a `/`; `Err(())` for a malformed
/// pattern, which Go reports as `ErrBadPattern`. Like Go, it works on bytes
/// and decodes UTF-8 only where `?` or a class reads one character.
pub fn go_match(pattern: &str, name: &str) -> Result<bool, ()> {
    let mut pattern = pattern.as_bytes();
    let mut name = name.as_bytes();
    'pattern: while !pattern.is_empty() {
        let (star, chunk, rest) = scan_chunk(pattern);
        pattern = rest;
        if star && chunk.is_empty() {
            return Ok(!name.contains(&b'/'));
        }
        let (t, ok) = match_chunk(chunk, name)?;
        if ok && (t.is_empty() || !pattern.is_empty()) {
            name = t;
            continue;
        }
        if star {
            let mut i = 0;
            while i < name.len() && name[i] != b'/' {
                let (t, ok) = match_chunk(chunk, &name[i + 1..])?;
                if ok {
                    if pattern.is_empty() && !t.is_empty() {
                        i += 1;
                        continue;
                    }
                    name = t;
                    continue 'pattern;
                }
                i += 1;
            }
        }
        return Ok(false);
    }
    Ok(name.is_empty())
}

/// Go's `scanChunk`: leading stars, then the pattern up to the next star
/// outside a class.
fn scan_chunk(pattern: &[u8]) -> (bool, &[u8], &[u8]) {
    let stars = pattern.iter().take_while(|&&b| b == b'*').count();
    let b = &pattern[stars..];
    let mut in_range = false;
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'\\' => {
                if i + 1 < b.len() {
                    i += 1;
                }
            }
            b'[' => in_range = true,
            b']' => in_range = false,
            b'*' if !in_range => break,
            _ => {}
        }
        i += 1;
    }
    (stars > 0, &b[..i], &b[i..])
}

/// Go's `utf8.DecodeRune`: the first character of `b` and its length, or
/// U+FFFD and 1 when `b` does not start with valid UTF-8.
fn decode_rune(b: &[u8]) -> (char, usize) {
    for n in 1..=b.len().min(4) {
        if let Ok(s) = std::str::from_utf8(&b[..n]) {
            return (s.chars().next().expect("n > 0"), n);
        }
    }
    ('\u{FFFD}', 1)
}

/// Go's `matchChunk`: whether `chunk` matches a prefix of `s`, and the rest
/// of `s`. The whole chunk is checked for well-formedness even after a
/// mismatch.
fn match_chunk<'a>(chunk: &[u8], s: &'a [u8]) -> Result<(&'a [u8], bool), ()> {
    let mut chunk = chunk;
    let mut s = s;
    let mut failed = false;
    while let Some(&c) = chunk.first() {
        if !failed && s.is_empty() {
            failed = true;
        }
        match c {
            b'[' => {
                let mut r = '\0';
                if !failed {
                    let (next, n) = decode_rune(s);
                    r = next;
                    s = &s[n..];
                }
                chunk = &chunk[1..];
                let negated = chunk.first() == Some(&b'^');
                if negated {
                    chunk = &chunk[1..];
                }
                let mut matched = false;
                let mut ranges = 0;
                loop {
                    if chunk.first() == Some(&b']') && ranges > 0 {
                        chunk = &chunk[1..];
                        break;
                    }
                    let (lo, rest) = get_esc(chunk)?;
                    chunk = rest;
                    let mut hi = lo;
                    if chunk.first() == Some(&b'-') {
                        let (h, rest) = get_esc(&chunk[1..])?;
                        hi = h;
                        chunk = rest;
                    }
                    if lo <= r && r <= hi {
                        matched = true;
                    }
                    ranges += 1;
                }
                if matched == negated {
                    failed = true;
                }
            }
            b'?' => {
                if !failed {
                    if s[0] == b'/' {
                        failed = true;
                    }
                    s = &s[decode_rune(s).1..];
                }
                chunk = &chunk[1..];
            }
            _ => {
                if c == b'\\' {
                    chunk = &chunk[1..];
                    if chunk.is_empty() {
                        return Err(());
                    }
                }
                if !failed {
                    if chunk[0] != s[0] {
                        failed = true;
                    }
                    s = &s[1..];
                }
                chunk = &chunk[1..];
            }
        }
    }
    Ok(if failed { (&[], false) } else { (s, true) })
}

/// Go's `getEsc`: one character of a class, possibly escaped, which must be
/// followed by more of the class.
fn get_esc(chunk: &[u8]) -> Result<(char, &[u8]), ()> {
    let mut chunk = chunk;
    if chunk.is_empty() || chunk[0] == b'-' || chunk[0] == b']' {
        return Err(());
    }
    if chunk[0] == b'\\' {
        chunk = &chunk[1..];
        if chunk.is_empty() {
            return Err(());
        }
    }
    let (c, n) = decode_rune(chunk);
    if c == '\u{FFFD}' && n == 1 {
        return Err(());
    }
    let rest = &chunk[n..];
    if rest.is_empty() {
        return Err(());
    }
    Ok((c, rest))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    /// Go's own `filepath.Match` test table.
    fn go_match_follows_filepath_match() {
        for (pattern, name, want) in [
            ("abc", "abc", Ok(true)),
            ("*", "abc", Ok(true)),
            ("*c", "abc", Ok(true)),
            ("a*", "a", Ok(true)),
            ("a*", "abc", Ok(true)),
            ("a*", "ab/c", Ok(false)),
            ("a*/b", "abc/b", Ok(true)),
            ("a*/b", "a/c/b", Ok(false)),
            ("a*b*c*d*e*/f", "axbxcxdxe/f", Ok(true)),
            ("a*b*c*d*e*/f", "axbxcxdxexxx/f", Ok(true)),
            ("a*b*c*d*e*/f", "axbxcxdxe/xxx/f", Ok(false)),
            ("a*b*c*d*e*/f", "axbxcxdxexxx/fff", Ok(false)),
            ("a*b?c*x", "abxbbxdbxebxczzx", Ok(true)),
            ("a*b?c*x", "abxbbxdbxebxczzy", Ok(false)),
            ("ab[c]", "abc", Ok(true)),
            ("ab[b-d]", "abc", Ok(true)),
            ("ab[e-g]", "abc", Ok(false)),
            ("ab[^c]", "abc", Ok(false)),
            ("ab[^b-d]", "abc", Ok(false)),
            ("ab[^e-g]", "abc", Ok(true)),
            ("a\\*b", "a*b", Ok(true)),
            ("a\\*b", "ab", Ok(false)),
            ("a?b", "a☺b", Ok(true)),
            ("a[^a]b", "a☺b", Ok(true)),
            ("a???b", "a☺b", Ok(false)),
            ("a[^a][^a][^a]b", "a☺b", Ok(false)),
            ("[a-ζ]*", "α", Ok(true)),
            ("*[a-ζ]", "A", Ok(false)),
            ("a?b", "a/b", Ok(false)),
            ("a*b", "a/b", Ok(false)),
            ("[\\]a]", "]", Ok(true)),
            ("[\\-]", "-", Ok(true)),
            ("[x\\-]", "x", Ok(true)),
            ("[x\\-]", "-", Ok(true)),
            ("[x\\-]", "z", Ok(false)),
            ("[\\-x]", "x", Ok(true)),
            ("[\\-x]", "-", Ok(true)),
            ("[\\-x]", "a", Ok(false)),
            ("[]a]", "]", Err(())),
            ("[-]", "-", Err(())),
            ("[x-]", "x", Err(())),
            ("[x-]", "-", Err(())),
            ("[x-]", "z", Err(())),
            ("[-x]", "x", Err(())),
            ("[-x]", "-", Err(())),
            ("[-x]", "a", Err(())),
            ("\\", "a", Err(())),
            ("[a-b-c]", "a", Err(())),
            ("[", "a", Err(())),
            ("[^", "a", Err(())),
            ("[^bc", "a", Err(())),
            ("a[", "a", Err(())),
            ("a[", "ab", Err(())),
            ("a[", "x", Err(())),
            ("a/b[", "x", Err(())),
            ("*x", "xxx", Ok(true)),
        ] {
            assert_eq!(go_match(pattern, name), want, "{pattern} {name}");
        }
    }

    #[test]
    fn the_last_matching_pattern_decides_within_its_directory() {
        let g = GitIgnore::default()
            .with_file(
                "",
                "# c\n*.log\n  !keep.log\nbuild/\n/top.ts\n**/gen/*.ts\n",
            )
            .with_file("sub", "x.ts\n");
        assert!(g.excludes("a.log", false));
        assert!(g.excludes("d/a.log", false));
        assert!(!g.excludes("keep.log", false));
        assert!(g.excludes("build", true));
        assert!(!g.excludes("build", false));
        assert!(g.excludes("top.ts", false));
        assert!(g.excludes("d/gen/a.ts", false));
        assert!(g.excludes("gen/a.ts", false));
        assert!(g.excludes("sub/x.ts", false));
        assert!(!g.excludes("x.ts", false));
        assert!(!GitIgnore::default().excludes("a.log", false));
    }
}
