//! A small reader for BUILD files, enough to say which rule, attribute or load a
//! mismatch is in. It tokenizes Starlark (strings in every quoting style, comments,
//! brackets, line continuations) and splits the file into top-level statements;
//! a statement of the form `callee(args)` becomes a [`Call`] with its arguments
//! split at top-level commas. Everything else is kept as an opaque statement.
//!
//! This is triage for failure grouping, not the formatter or merge parser: it never
//! decides pass or fail.

/// One top-level statement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stmt {
    Call(Call),
    /// Any other statement, as its tokens joined by single spaces.
    Other(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Call {
    /// The callee, such as `go_library` or `native.cc_library`.
    pub callee: String,
    pub args: Vec<Arg>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Arg {
    /// The keyword, or `None` for a positional argument.
    pub key: Option<String>,
    /// The value's tokens joined by single spaces, comments and trailing commas
    /// dropped, so layout changes alone do not make two values differ.
    pub value: String,
}

impl Call {
    /// The `name` attribute's string value, if it is a string literal.
    pub fn name(&self) -> Option<String> {
        self.kwarg("name").and_then(unquote)
    }

    pub fn kwarg(&self, key: &str) -> Option<&str> {
        self.args
            .iter()
            .find(|a| a.key.as_deref() == Some(key))
            .map(|a| a.value.as_str())
    }

    /// For `load("<module>", ...)`, the module.
    pub fn load_module(&self) -> Option<String> {
        if self.callee != "load" {
            return None;
        }
        self.args
            .first()
            .filter(|a| a.key.is_none())
            .and_then(|a| unquote(&a.value))
    }
}

/// Parses `text`. `None` when the brackets or strings do not balance.
pub fn parse(text: &str) -> Option<Vec<Stmt>> {
    let tokens = tokenize(text)?;
    let mut stmts = Vec::new();
    let mut current: Vec<Tok> = Vec::new();
    for tok in tokens {
        if tok == Tok::Newline {
            if !current.is_empty() {
                stmts.push(statement(std::mem::take(&mut current)));
            }
        } else {
            current.push(tok);
        }
    }
    if !current.is_empty() {
        stmts.push(statement(current));
    }
    Some(stmts)
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Tok {
    Word(String),
    Str(String),
    Punct(String),
    /// A newline outside brackets, ending a statement.
    Newline,
}

impl Tok {
    fn text(&self) -> &str {
        match self {
            Tok::Word(s) | Tok::Str(s) | Tok::Punct(s) => s,
            Tok::Newline => "\n",
        }
    }
}

fn tokenize(text: &str) -> Option<Vec<Tok>> {
    let chars: Vec<char> = text.chars().collect();
    let mut toks = Vec::new();
    let mut depth = 0usize;
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        match c {
            '#' => {
                while i < chars.len() && chars[i] != '\n' {
                    i += 1;
                }
            }
            '\n' => {
                if depth == 0 {
                    toks.push(Tok::Newline);
                }
                i += 1;
            }
            '\\' if chars.get(i + 1) == Some(&'\n') => i += 2,
            c if c.is_whitespace() => i += 1,
            '(' | '[' | '{' => {
                depth += 1;
                toks.push(Tok::Punct(c.to_string()));
                i += 1;
            }
            ')' | ']' | '}' => {
                depth = depth.checked_sub(1)?;
                toks.push(Tok::Punct(c.to_string()));
                i += 1;
            }
            '"' | '\'' => {
                let end = string_end(&chars, i)?;
                toks.push(Tok::Str(chars[i..end].iter().collect()));
                i = end;
            }
            c if c.is_alphanumeric() || c == '_' => {
                let start = i;
                while i < chars.len() && (chars[i].is_alphanumeric() || chars[i] == '_') {
                    i += 1;
                }
                let word: String = chars[start..i].iter().collect();
                let prefix = word.to_ascii_lowercase();
                if matches!(prefix.as_str(), "r" | "b" | "rb" | "br")
                    && matches!(chars.get(i), Some('"') | Some('\''))
                {
                    let end = string_end(&chars, i)?;
                    toks.push(Tok::Str(chars[start..end].iter().collect()));
                    i = end;
                } else {
                    toks.push(Tok::Word(word));
                }
            }
            _ => {
                let two: String = chars[i..(i + 2).min(chars.len())].iter().collect();
                if matches!(
                    two.as_str(),
                    "==" | "!=" | "<=" | ">=" | "+=" | "-=" | "*=" | "//" | "**"
                ) {
                    toks.push(Tok::Punct(two));
                    i += 2;
                } else {
                    toks.push(Tok::Punct(c.to_string()));
                    i += 1;
                }
            }
        }
    }
    (depth == 0).then_some(toks)
}

/// The index just past the string literal whose opening quote is at `start`.
fn string_end(chars: &[char], start: usize) -> Option<usize> {
    let q = chars[start];
    let triple = chars.get(start + 1) == Some(&q) && chars.get(start + 2) == Some(&q);
    let mut i = start + if triple { 3 } else { 1 };
    while i < chars.len() {
        match chars[i] {
            '\\' => i += 2,
            c if c == q => {
                if !triple {
                    return Some(i + 1);
                }
                if chars.get(i + 1) == Some(&q) && chars.get(i + 2) == Some(&q) {
                    return Some(i + 3);
                }
                i += 1;
            }
            '\n' if !triple => return None,
            _ => i += 1,
        }
    }
    None
}

fn statement(toks: Vec<Tok>) -> Stmt {
    call(&toks)
        .map(Stmt::Call)
        .unwrap_or_else(|| Stmt::Other(join(&toks)))
}

/// `toks` as `callee ( args )` with dotted callee, or `None`.
fn call(toks: &[Tok]) -> Option<Call> {
    let mut i = 0;
    let mut callee = String::new();
    loop {
        let Tok::Word(w) = toks.get(i)? else {
            return None;
        };
        callee.push_str(w);
        i += 1;
        if toks.get(i).map(Tok::text) == Some(".") {
            callee.push('.');
            i += 1;
        } else {
            break;
        }
    }
    if toks.get(i).map(Tok::text) != Some("(") || toks.last().map(Tok::text) != Some(")") {
        return None;
    }
    let inner = &toks[i + 1..toks.len() - 1];
    // The parenthesis after the callee must close at the end of the statement.
    let mut depth = 0i32;
    for t in inner {
        match t.text() {
            "(" | "[" | "{" => depth += 1,
            ")" | "]" | "}" => {
                depth -= 1;
                if depth < 0 {
                    return None;
                }
            }
            _ => {}
        }
    }
    let mut args = Vec::new();
    let mut depth = 0i32;
    let mut start = 0;
    for (j, t) in inner.iter().enumerate() {
        match t.text() {
            "(" | "[" | "{" => depth += 1,
            ")" | "]" | "}" => depth -= 1,
            "," if depth == 0 => {
                if j > start {
                    args.push(arg(&inner[start..j]));
                }
                start = j + 1;
            }
            _ => {}
        }
    }
    if start < inner.len() {
        args.push(arg(&inner[start..]));
    }
    Some(Call { callee, args })
}

fn arg(toks: &[Tok]) -> Arg {
    if let [Tok::Word(key), Tok::Punct(eq), rest @ ..] = toks
        && eq == "="
    {
        return Arg {
            key: Some(key.clone()),
            value: join(rest),
        };
    }
    Arg {
        key: None,
        value: join(toks),
    }
}

/// `toks` joined by single spaces, without a trailing comma before a closing
/// bracket, which is layout rather than value.
fn join(toks: &[Tok]) -> String {
    toks.iter()
        .enumerate()
        .filter(|(i, t)| {
            !(t.text() == "," && matches!(toks.get(i + 1).map(Tok::text), Some(")" | "]" | "}")))
        })
        .map(|(_, t)| t.text())
        .collect::<Vec<_>>()
        .join(" ")
}

/// The content of a plain, single-token string literal without escapes.
fn unquote(v: &str) -> Option<String> {
    let q = v.chars().next()?;
    if !(q == '"' || q == '\'') || v.len() < 2 || !v.ends_with(q) || v.contains('\\') {
        return None;
    }
    let inner = &v[1..v.len() - 1];
    (!inner.contains(q)).then(|| inner.to_string())
}

/// Directive names (`gazelle:<name>` or `aspect:<name>`) in `text`'s comments.
pub fn directives(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in text.lines() {
        let Some(comment) = line.trim_start().strip_prefix('#') else {
            continue;
        };
        let comment = comment.trim_start();
        for prefix in ["gazelle:", "aspect:"] {
            if let Some(rest) = comment.strip_prefix(prefix) {
                let name: String = rest.chars().take_while(|c| !c.is_whitespace()).collect();
                if !name.is_empty() {
                    out.push(name);
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_rules_loads_and_other_statements() {
        let text = r#"load("@rules_go//go:def.bzl", "go_library", "go_test")

# gazelle:prefix example.com/a
package(default_visibility = ["//visibility:public"])

go_library(
    name = "a",
    srcs = [
        "a.go",  # trailing
        "b.go",
    ],
    importpath = "example.com/a",
)

X = [1, 2] + \
    [3]
cc_library(name = 'c', srcs = glob(["*.cc"], exclude = ["x.cc"]))
"#;
        let stmts = parse(text).unwrap();
        assert_eq!(stmts.len(), 5);
        let Stmt::Call(load) = &stmts[0] else {
            panic!()
        };
        assert_eq!(load.load_module().as_deref(), Some("@rules_go//go:def.bzl"));
        let Stmt::Call(lib) = &stmts[2] else { panic!() };
        assert_eq!(lib.callee, "go_library");
        assert_eq!(lib.name().as_deref(), Some("a"));
        assert_eq!(lib.kwarg("srcs"), Some(r#"[ "a.go" , "b.go" ]"#));
        assert_eq!(stmts[3], Stmt::Other("X = [ 1 , 2 ] + [ 3 ]".into()));
        let Stmt::Call(cc) = &stmts[4] else { panic!() };
        assert_eq!(cc.name().as_deref(), Some("c"));
        assert_eq!(cc.args.len(), 2);
    }

    #[test]
    fn layout_does_not_change_values() {
        let a = parse("x(name = \"a\", deps = [\":b\"])\n").unwrap();
        let b = parse("x(\n    name = \"a\",\n    deps = [\n        \":b\",  # c\n    ],\n)\n")
            .unwrap();
        let (Stmt::Call(a), Stmt::Call(b)) = (&a[0], &b[0]) else {
            panic!()
        };
        assert_eq!(a.kwarg("name"), b.kwarg("name"));
        assert_eq!(a.kwarg("deps"), b.kwarg("deps"));
    }

    #[test]
    fn strings_in_every_style() {
        let stmts =
            parse("x(a = '''q ' \"\"\" ''', b = r\"\\d\", c = \"#not a comment\")\n").unwrap();
        let Stmt::Call(c) = &stmts[0] else { panic!() };
        assert_eq!(c.args.len(), 3);
        assert_eq!(c.kwarg("c"), Some("\"#not a comment\""));
    }

    #[test]
    fn unbalanced_is_none() {
        assert!(parse("x(\n").is_none());
        assert!(parse("x)\n").is_none());
        assert!(parse("x(\"abc)\n").is_none());
    }

    #[test]
    fn finds_directives() {
        let text = "# gazelle:prefix a\n#aspect:js enabled\n# not:one\nx() # gazelle:no\n";
        assert_eq!(directives(text), vec!["prefix", "js"]);
    }
}
