//! Directives: `# gazelle:key value` and `# aspect:key value` comments among a
//! BUILD file's top-level statements, and the lines of a `directive_file`.
//!
//! A directive's key is a run of word characters (`[0-9A-Za-z_]`) right after
//! the prefix, and its value the rest of the comment with surrounding
//! whitespace trimmed, as Gazelle's `^#\s*gazelle:(\w+)\s*(.*?)\s*$` reads it.

use starlark_cst::{Comment, Expr};

/// The comment prefixes a directive may use, after `#` and optional space.
pub const PREFIXES: &[&str] = &["gazelle:", "aspect:"];

/// One directive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Directive {
    pub key: String,
    pub value: String,
}

fn is_space(b: u8) -> bool {
    matches!(b, b'\t' | b'\n' | b'\x0c' | b'\r' | b' ')
}

fn is_word(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// The key and value of `rest`, the text after a directive prefix: a word,
/// then the rest trimmed.
fn key_value(rest: &str) -> Option<Directive> {
    let n = rest.bytes().take_while(|&b| is_word(b)).count();
    if n == 0 {
        return None;
    }
    let value = rest[n..].trim_matches(|c: char| c.is_ascii() && is_space(c as u8));
    Some(Directive {
        key: rest[..n].to_owned(),
        value: value.to_owned(),
    })
}

/// The directive a comment token holds, if any.
pub fn parse_comment(token: &str) -> Option<Directive> {
    let rest = token.strip_prefix('#')?;
    let rest = rest.trim_start_matches(|c: char| c.is_ascii() && is_space(c as u8));
    PREFIXES
        .iter()
        .find_map(|p| rest.strip_prefix(p))
        .and_then(key_value)
}

/// The directives among the comments before and after each of `stmts`, in
/// order.
pub fn parse_stmts<'a>(stmts: impl IntoIterator<Item = &'a Expr>) -> Vec<Directive> {
    let mut out = Vec::new();
    let mut scan = |comments: &[Comment]| {
        out.extend(comments.iter().filter_map(|c| parse_comment(&c.token)));
    };
    for s in stmts {
        let comments = s.comments();
        scan(&comments.before);
        scan(&comments.after);
    }
    out
}

/// The directives of a `directive_file`: each line is a directive with or
/// without a prefix (`# gazelle:key value` or `key value`). Other lines are
/// skipped; a line whose key would be a bare prefix name is an error.
pub fn parse_file_lines(content: &str) -> Result<Vec<Directive>, String> {
    let mut out = Vec::new();
    for line in content.lines() {
        let directive = match parse_comment(line) {
            Some(d) => Some(d),
            None => key_value(line),
        };
        let Some(d) = directive else { continue };
        if PREFIXES.iter().any(|p| p.trim_end_matches(':') == d.key) {
            return Err(format!(
                "invalid directive: {line:?}: directive must use format '# gazelle:key value' or 'key value'"
            ));
        }
        out.push(d);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(key: &str, value: &str) -> Option<Directive> {
        Some(Directive {
            key: key.into(),
            value: value.into(),
        })
    }

    #[test]
    fn reads_both_prefixes_like_gazelle() {
        assert_eq!(parse_comment("# gazelle:prefix example.com/x"), d("prefix", "example.com/x"));
        assert_eq!(parse_comment("#gazelle:ignore"), d("ignore", ""));
        assert_eq!(parse_comment("# gazelle:ignore    "), d("ignore", ""));
        assert_eq!(parse_comment("# aspect:js_files  **/*.ts  "), d("js_files", "**/*.ts"));
        assert_eq!(parse_comment("# gazelle:map-kind a b"), d("map", "-kind a b"));
        assert_eq!(parse_comment("# gazelle: x"), None);
        assert_eq!(parse_comment("# a comment"), None);
        assert_eq!(parse_comment("gazelle:x y"), None);
    }

    #[test]
    fn directive_files_take_bare_and_prefixed_lines() {
        let got = parse_file_lines("exclude a\n# gazelle:follow b\n\n# note\n").unwrap();
        assert_eq!(got, vec![d("exclude", "a").unwrap(), d("follow", "b").unwrap()]);
        assert!(parse_file_lines("gazelle x\n").is_err());
    }
}
