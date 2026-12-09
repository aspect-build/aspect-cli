//! `c_preprocess`: what gazelle_cc reads from a C or C++ file, a port of its
//! `lexer` and `parser` packages (`language/internal/cc/lexer` and
//! `language/internal/cc/parser`, Apache 2.0).
//!
//! gazelle_cc scans a file as one token stream and parses the preprocessor
//! directives out of it. Both are ported byte for byte, quirks included, so
//! the result is gazelle_cc's own:
//!
//! - **The lexer** matches a token at the start of the remaining input:
//!   newlines, whitespace, `\` line continuations, string and raw string
//!   literals, comments, `#` directive names (by prefix, so `#ifdefX` is
//!   `#ifdef` and `X`), the operators and symbols conditions use, `<...>`
//!   system paths, `defined` (also by prefix), identifiers and integers. Any
//!   other character takes as many bytes as the next integer literal anywhere
//!   after it has (gazelle_cc's unanchored integer pattern, so `-128` is the
//!   token `-12`), or else runs to the next character a token can start with.
//!   Whitespace, continuations and comments are dropped. Input the lexer
//!   cannot advance over ends the stream, where gazelle_cc's would not stop.
//! - **The parse**: `#include` and `#include_next` with a quoted or `<...>`
//!   path, `#define` and `#undef`, and `#if`/`#ifdef`/`#ifndef` blocks with
//!   `#elif`/`#elifdef`/`#elifndef`/`#else` branches, their conditions parsed
//!   by gazelle_cc's precedence parser (`defined`, `!`, `&&`, `||`,
//!   comparisons, macro calls, identifiers and integers). A directive that
//!   does not parse is an error, and the parse recovers as gazelle_cc's does:
//!   a block skips to the next `#endif`, nesting ignored.
//! - **`main`**: an identifier followed by `main`, `wmain`, `_tmain`,
//!   `WinMain`, `wWinMain` or `_tWinMain` and `(`, newlines between them
//!   ignored, anywhere outside a directive, in any branch.
//!
//! The result, schema version 1, is a record:
//!
//! | field | value |
//! | --- | --- |
//! | `includes` | every include as a record with `path` (as written), `system` (`<...>`) and `line` (1-based), in file order |
//! | `directives` | the top-level directives, each a record with `kind`: `include` (`path`, `system`, `line`), `define` (`name`, `args`, `body`: the tokens after the name, `value`: the first body token as an integer, or None), `undef` (`name`) or `if` (`branches`, each with `kind` `if`, `elif` or `else`, `condition` and `body`) |
//! | `has_main` | whether the file defines a `main` function |
//! | `errors` | gazelle_cc's message for each directive that did not parse, `line:column: ...` |
//!
//! A condition is a record with `op`: `defined` (`name`), `not` (`x`),
//! `and` and `or` (`left`, `right`), a comparison `==`, `!=`, `<`, `<=`,
//! `>` or `>=` (`left`, `right`), `apply` (`name`, `args`), `ident`
//! (`name`) or `int` (`value`). Evaluating them for a platform's macros is
//! the caller's policy.

use std::sync::{Arc, OnceLock};

use regex::bytes::Regex;

use crate::grammar::Source;
use crate::registry::{Kind, Run};
use crate::value::Value;

/// `generate.extract.c_preprocess`.
pub struct CPreprocess;

impl Kind for CPreprocess {
    fn id(&self) -> &'static str {
        "c_preprocess"
    }

    fn version(&self) -> u32 {
        1
    }

    fn arity(&self) -> usize {
        0
    }

    fn compile(&self, _args: &[String]) -> Result<Arc<dyn Run>, String> {
        Ok(Arc::new(CPreprocess))
    }
}

impl Run for CPreprocess {
    fn run(&self, source: &Source) -> Result<Value, String> {
        Ok(parse(source.content()).to_value())
    }
}

/// gazelle_cc's token types, those its parser tells apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ty {
    Eof,
    Unassigned,
    Newline,
    Whitespace,
    ContinueLine,
    Comment,
    SystemPath,
    Defined,
    Identifier,
    Integer,
    String,
    Define,
    Elif,
    Elifdef,
    Elifndef,
    Else,
    Endif,
    If,
    Ifdef,
    Ifndef,
    Include,
    IncludeNext,
    Undef,
    Equal,
    Greater,
    GreaterOrEqual,
    Less,
    LessOrEqual,
    And,
    Not,
    Or,
    NotEqual,
    BraceLeft,
    BraceRight,
    BracketLeft,
    BracketRight,
    Comma,
    ParenLeft,
    ParenRight,
    Semicolon,
}

impl Ty {
    fn is_directive(self) -> bool {
        matches!(
            self,
            Ty::Define
                | Ty::Elif
                | Ty::Elifdef
                | Ty::Elifndef
                | Ty::Else
                | Ty::Endif
                | Ty::If
                | Ty::Ifdef
                | Ty::Ifndef
                | Ty::Include
                | Ty::IncludeNext
                | Ty::Undef
        )
    }

    fn ends_branch(self) -> bool {
        matches!(
            self,
            Ty::Elif | Ty::Elifdef | Ty::Elifndef | Ty::Else | Ty::Endif
        )
    }

    /// gazelle_cc's `TokenType.String`, for messages.
    fn describe(self) -> &'static str {
        match self {
            Ty::Eof => "end of file",
            Ty::Newline => "newline",
            Ty::Whitespace => "whitespace",
            Ty::ContinueLine => r"line continuation backslash '\'",
            Ty::Comment => "comment",
            Ty::SystemPath => "<system_include_path>",
            Ty::Defined => "keyword 'defined'",
            Ty::Identifier => "identifier",
            Ty::Integer => "integer literal",
            Ty::String => "\"string literal\"",
            Ty::Define => "directive '#define'",
            Ty::Elif => "directive '#elif'",
            Ty::Elifdef => "directive '#elifdef'",
            Ty::Elifndef => "directive '#elifndef'",
            Ty::Else => "directive '#else'",
            Ty::Endif => "directive '#endif'",
            Ty::If => "directive '#if'",
            Ty::Ifdef => "directive '#ifdef'",
            Ty::Ifndef => "directive '#ifndef'",
            Ty::Include => "directive '#include'",
            Ty::IncludeNext => "directive '#include_next'",
            Ty::Undef => "directive '#undef'",
            Ty::Equal => "operator '=='",
            Ty::Greater => "operator '>'",
            Ty::GreaterOrEqual => "operator '>='",
            Ty::Less => "operator '<'",
            Ty::LessOrEqual => "operator '<='",
            Ty::And => "operator '&&'",
            Ty::Not => "operator '!'",
            Ty::Or => "operator '||'",
            Ty::NotEqual => "operator '!='",
            Ty::BraceLeft => "symbol '{'",
            Ty::BraceRight => "symbol '}'",
            Ty::BracketLeft => "symbol '['",
            Ty::BracketRight => "symbol ']'",
            Ty::Comma => "symbol ','",
            Ty::ParenLeft => "symbol '('",
            Ty::ParenRight => "symbol ')'",
            Ty::Semicolon => "symbol ';'",
            Ty::Unassigned => "unknown token",
        }
    }

    fn comparison(self) -> Option<&'static str> {
        Some(match self {
            Ty::Equal => "==",
            Ty::NotEqual => "!=",
            Ty::Less => "<",
            Ty::LessOrEqual => "<=",
            Ty::Greater => ">",
            Ty::GreaterOrEqual => ">=",
            _ => return None,
        })
    }
}

/// Directive names, longest first, as gazelle_cc matches them by prefix.
const DIRECTIVES: &[(&str, Ty)] = &[
    ("include_next", Ty::IncludeNext),
    ("elifndef", Ty::Elifndef),
    ("elifdef", Ty::Elifdef),
    ("include", Ty::Include),
    ("define", Ty::Define),
    ("ifndef", Ty::Ifndef),
    ("endif", Ty::Endif),
    ("ifdef", Ty::Ifdef),
    ("undef", Ty::Undef),
    ("elif", Ty::Elif),
    ("else", Ty::Else),
    ("if", Ty::If),
];

/// A position, 1-based, the column in characters as gazelle_cc counts them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Pos {
    line: usize,
    column: usize,
}

impl std::fmt::Display for Pos {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.line == 0 {
            write!(f, "EOF")
        } else {
            write!(f, "{}:{}", self.line, self.column)
        }
    }
}

const EOF_POS: Pos = Pos { line: 0, column: 0 };

#[derive(Debug, Clone)]
struct Token {
    ty: Ty,
    text: String,
    pos: Pos,
}

/// Compiles one of the lexer's patterns, byte-oriented as Go's `regexp`
/// matches `[]byte`.
fn pattern(re: &str) -> Regex {
    Regex::new(re).expect("a valid pattern")
}

fn continue_line() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| pattern(r"(?-u)^\\[\t\x0B\x0C\r ]*\n"))
}

fn system_path() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| pattern(r"(?-u)^<[A-Za-z0-9_\-+./]+>"))
}

/// gazelle_cc's integer pattern, whose `^` anchors only its first
/// alternative.
fn integer() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| pattern(r"(?-u)^(?i)0x[0-9a-f]+|0b[01]+|0[0-7]*|[1-9][0-9]*"))
}

fn string_literal() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| pattern(r#"(?-u)^(?:|[LuU]|u8)"(?:[^"\\\n]|\\.)*""#))
}

fn raw_string_begin() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| pattern(r#"(?-u)^(?:|[LuU]|u8)R"([^()\\\t\n\x0C\r ]{0,16})\("#))
}

fn identifier() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| pattern(r"(?-u)^(?i)[a-z_][a-z0-9_]*"))
}

/// The bytes a token can start with, gazelle_cc's `reTokenBegin`.
fn starts_token(b: u8) -> bool {
    b"\t\n\x0C\r \\\"/#=><!&|{}[],();".contains(&b) || b.is_ascii_alphanumeric() || b == b'_'
}

fn is_space(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | 0x0B | 0x0C | b'\r')
}

/// The length of the character at the start of `b`, or 1 for a byte that
/// does not start a valid one, as Go's `utf8` counts runes.
fn char_len(b: &[u8]) -> usize {
    let w = match b[0] {
        0x00..=0x7F => 1,
        0xC2..=0xDF => 2,
        0xE0..=0xEF => 3,
        0xF0..=0xF4 => 4,
        _ => return 1,
    };
    if b.len() >= w && std::str::from_utf8(&b[..w]).is_ok() {
        w
    } else {
        1
    }
}

fn rune_count(mut b: &[u8]) -> usize {
    let mut n = 0;
    while !b.is_empty() {
        b = &b[char_len(b)..];
        n += 1;
    }
    n
}

/// gazelle_cc's `Lexer`.
struct Lexer<'a> {
    data: &'a [u8],
    pos: usize,
    cursor: Pos,
    /// The leftmost integer literal at or after `searched` (its start and
    /// length), or None when there is none: what the unanchored integer
    /// pattern finds from any position up to that start.
    next_integer: Option<(usize, usize)>,
    searched: Option<usize>,
}

impl<'a> Lexer<'a> {
    fn new(data: &'a [u8]) -> Lexer<'a> {
        Lexer {
            data,
            pos: 0,
            cursor: Pos { line: 1, column: 1 },
            next_integer: None,
            searched: None,
        }
    }

    /// The length of what the integer pattern finds in the rest of the
    /// input, wherever it starts: `reLiteralInteger.Find(dataLeft)`.
    fn integer_length(&mut self) -> Option<usize> {
        let rest = &self.data[self.pos..];
        if rest[0].is_ascii_digit() {
            return integer().find(rest).map(|m| m.len());
        }
        let cached = match (self.searched, self.next_integer) {
            (Some(from), None) => from <= self.pos,
            (Some(from), Some((start, _))) => from <= self.pos && self.pos <= start,
            _ => false,
        };
        if !cached {
            self.next_integer = integer()
                .find(rest)
                .map(|m| (self.pos + m.start(), m.len()));
            self.searched = Some(self.pos);
        }
        self.next_integer.map(|(_, len)| len)
    }

    /// The type and length of the token at the start of the rest: gazelle_cc's
    /// `NextToken`, 0 when nothing matches.
    fn lexeme(&mut self) -> (Ty, usize) {
        let rest = &self.data[self.pos..];
        let found = |re: &Regex| re.find(rest).map(|m| m.len());
        let (ty, len) = match rest[0] {
            b'\n' => (Ty::Newline, 1),
            b' ' | b'\t' | 0x0B | 0x0C | b'\r' => (
                Ty::Whitespace,
                rest.iter()
                    .position(|b| !is_space(*b))
                    .unwrap_or(rest.len()),
            ),
            b'\\' => (Ty::ContinueLine, found(continue_line()).unwrap_or(0)),
            b'"' => (Ty::String, found(string_literal()).unwrap_or(0)),
            b'L' | b'u' | b'U' | b'R' => {
                if let Some(n) = found(string_literal()) {
                    (Ty::Unassigned, n)
                } else if let Some(n) = self.raw_string() {
                    (Ty::Unassigned, n)
                } else {
                    (Ty::Identifier, found(identifier()).unwrap_or(0))
                }
            }
            b'/' if rest.starts_with(b"//") => (
                Ty::Comment,
                rest.iter().position(|b| *b == b'\n').unwrap_or(rest.len()),
            ),
            b'/' if rest.starts_with(b"/*") => match rest.windows(2).position(|w| w == b"*/") {
                Some(end) => (Ty::Comment, end + 2),
                None => (Ty::Unassigned, 0),
            },
            b'#' => {
                let begin = 1 + rest[1..]
                    .iter()
                    .position(|b| !is_space(*b))
                    .unwrap_or(rest.len() - 1);
                match DIRECTIVES
                    .iter()
                    .find(|(k, _)| rest[begin..].starts_with(k.as_bytes()))
                {
                    Some((k, ty)) => (*ty, begin + k.len()),
                    None => (Ty::Unassigned, 0),
                }
            }
            b'=' if rest.starts_with(b"==") => (Ty::Equal, 2),
            b'>' if rest.starts_with(b">=") => (Ty::GreaterOrEqual, 2),
            b'>' => (Ty::Greater, 1),
            b'<' => match found(system_path()) {
                Some(n) => (Ty::SystemPath, n),
                None if rest.starts_with(b"<=") => (Ty::LessOrEqual, 2),
                None => (Ty::Less, 1),
            },
            b'!' if rest.starts_with(b"!=") => (Ty::NotEqual, 2),
            b'!' => (Ty::Not, 1),
            b'&' if rest.starts_with(b"&&") => (Ty::And, 2),
            b'|' if rest.starts_with(b"||") => (Ty::Or, 2),
            b'{' => (Ty::BraceLeft, 1),
            b'}' => (Ty::BraceRight, 1),
            b'[' => (Ty::BracketLeft, 1),
            b']' => (Ty::BracketRight, 1),
            b',' => (Ty::Comma, 1),
            b'(' => (Ty::ParenLeft, 1),
            b')' => (Ty::ParenRight, 1),
            b';' => (Ty::Semicolon, 1),
            b'=' | b'&' | b'|' | b'/' => (Ty::Unassigned, 0),
            _ if rest.starts_with(b"defined") => (Ty::Defined, 7),
            _ => {
                if let Some(n) = found(identifier()) {
                    (Ty::Identifier, n)
                } else if let Some(n) = self.integer_length() {
                    (Ty::Integer, n)
                } else {
                    (Ty::Unassigned, 0)
                }
            }
        };
        if len > 0 {
            return (ty, len);
        }
        match rest[1..].iter().position(|b| starts_token(*b)) {
            Some(i) => (Ty::Unassigned, 1 + i),
            None => (Ty::Unassigned, 0),
        }
    }

    /// `parseLiteralRawString`: the length of a raw string literal, or None.
    fn raw_string(&self) -> Option<usize> {
        let rest = &self.data[self.pos..];
        let caps = raw_string_begin().captures(rest)?;
        let begin = caps.get(0)?.end();
        let mut end = Vec::with_capacity(caps[1].len() + 2);
        end.push(b')');
        end.extend_from_slice(&caps[1]);
        end.push(b'"');
        let i = rest[begin..]
            .windows(end.len())
            .position(|w| w == end.as_slice())?;
        Some(begin + i + end.len())
    }

    /// The next token, or None at the end of the input or where the lexer
    /// cannot advance.
    fn next_token(&mut self) -> Option<Token> {
        if self.pos >= self.data.len() {
            return None;
        }
        let (ty, len) = self.lexeme();
        if len == 0 {
            return None;
        }
        let content = &self.data[self.pos..self.pos + len];
        let token = Token {
            ty,
            text: String::from_utf8_lossy(content).into_owned(),
            pos: self.cursor,
        };
        match content.iter().rposition(|b| *b == b'\n') {
            Some(last) => {
                self.cursor.line += content.iter().filter(|b| **b == b'\n').count();
                self.cursor.column = 1 + rune_count(&content[last + 1..]);
            }
            None => self.cursor.column += rune_count(content),
        }
        self.pos += len;
        Some(token)
    }
}

/// The file's tokens, without whitespace, continuations and comments.
fn tokens(code: &[u8]) -> Vec<Token> {
    let mut lexer = Lexer::new(code);
    let mut out = Vec::new();
    while let Some(t) = lexer.next_token() {
        if !matches!(t.ty, Ty::Whitespace | Ty::ContinueLine | Ty::Comment) {
            out.push(t);
        }
    }
    out
}

/// A condition of an `#if` branch.
#[derive(Debug, Clone, PartialEq)]
enum Expr {
    Defined(String),
    Not(Box<Expr>),
    And(Box<Expr>, Box<Expr>),
    Or(Box<Expr>, Box<Expr>),
    Compare(Box<Expr>, &'static str, Box<Expr>),
    Apply(String, Vec<Expr>),
    Ident(String),
    Int(i64),
}

impl Expr {
    fn to_value(&self) -> Value {
        let op = |s: &str| ("op", Value::String(s.to_owned()));
        match self {
            Expr::Defined(n) => Value::record([op("defined"), ("name", Value::String(n.clone()))]),
            Expr::Not(x) => Value::record([op("not"), ("x", x.to_value())]),
            Expr::And(l, r) => {
                Value::record([op("and"), ("left", l.to_value()), ("right", r.to_value())])
            }
            Expr::Or(l, r) => {
                Value::record([op("or"), ("left", l.to_value()), ("right", r.to_value())])
            }
            Expr::Compare(l, o, r) => {
                Value::record([op(o), ("left", l.to_value()), ("right", r.to_value())])
            }
            Expr::Apply(n, args) => Value::record([
                op("apply"),
                ("name", Value::String(n.clone())),
                (
                    "args",
                    Value::List(args.iter().map(Expr::to_value).collect()),
                ),
            ]),
            Expr::Ident(n) => Value::record([op("ident"), ("name", Value::String(n.clone()))]),
            Expr::Int(v) => Value::record([op("int"), ("value", Value::Int(*v))]),
        }
    }
}

#[derive(Debug, Clone)]
struct Include {
    path: String,
    system: bool,
    line: usize,
}

impl Include {
    fn fields(&self) -> [(&'static str, Value); 3] {
        [
            ("path", Value::String(self.path.clone())),
            ("system", Value::Bool(self.system)),
            ("line", Value::Int(self.line as i64)),
        ]
    }
}

#[derive(Debug, Clone)]
enum Directive {
    Include(Include),
    Define {
        name: String,
        args: Vec<String>,
        body: Vec<String>,
    },
    Undef(String),
    If(Vec<Branch>),
}

#[derive(Debug, Clone)]
struct Branch {
    kind: &'static str,
    condition: Option<Expr>,
    body: Vec<Directive>,
}

impl Directive {
    fn to_value(&self) -> Value {
        let kind = |s: &str| ("kind", Value::String(s.to_owned()));
        match self {
            Directive::Include(i) => {
                let [p, s, l] = i.fields();
                Value::record([kind("include"), p, s, l])
            }
            Directive::Define { name, args, body } => Value::record([
                kind("define"),
                ("name", Value::String(name.clone())),
                ("args", Value::strings(args.iter().cloned())),
                ("body", Value::strings(body.iter().cloned())),
                (
                    "value",
                    body.first()
                        .and_then(|b| parse_int(b))
                        .map_or(Value::None, Value::Int),
                ),
            ]),
            Directive::Undef(name) => {
                Value::record([kind("undef"), ("name", Value::String(name.clone()))])
            }
            Directive::If(branches) => Value::record([
                kind("if"),
                (
                    "branches",
                    Value::List(
                        branches
                            .iter()
                            .map(|b| {
                                Value::record([
                                    ("kind", Value::String(b.kind.to_owned())),
                                    (
                                        "condition",
                                        b.condition.as_ref().map_or(Value::None, Expr::to_value),
                                    ),
                                    (
                                        "body",
                                        Value::List(
                                            b.body.iter().map(Directive::to_value).collect(),
                                        ),
                                    ),
                                ])
                            })
                            .collect(),
                    ),
                ),
            ]),
        }
    }
}

/// gazelle_cc's `parseIntLiteral`: Go's `strconv.ParseInt(s, 0, 32)`.
fn parse_int(s: &str) -> Option<i64> {
    let (digits, radix) = if let Some(h) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        (h, 16)
    } else if let Some(b) = s.strip_prefix("0b").or_else(|| s.strip_prefix("0B")) {
        (b, 2)
    } else if let Some(o) = s.strip_prefix("0o").or_else(|| s.strip_prefix("0O")) {
        (o, 8)
    } else if s.len() > 1 && s.starts_with('0') {
        (&s[1..], 8)
    } else {
        (s, 10)
    };
    let (digits, negative) = match digits.strip_prefix('-') {
        Some(d) if radix == 10 => (d, true),
        _ => (
            digits
                .strip_prefix('+')
                .filter(|_| radix == 10)
                .unwrap_or(digits),
            false,
        ),
    };
    if digits.is_empty() || digits.starts_with(['+', '-']) {
        return None;
    }
    let v = i64::from_str_radix(digits, radix).ok()?;
    let v = if negative { -v } else { v };
    (i32::MIN as i64..=i32::MAX as i64)
        .contains(&v)
        .then_some(v)
}

/// What the parse found.
struct Parsed {
    directives: Vec<Directive>,
    has_main: bool,
    errors: Vec<String>,
}

impl Parsed {
    fn to_value(&self) -> Value {
        let mut includes = Vec::new();
        collect_includes(&self.directives, &mut includes);
        Value::record([
            (
                "includes",
                Value::List(includes.iter().map(|i| Value::record(i.fields())).collect()),
            ),
            (
                "directives",
                Value::List(self.directives.iter().map(Directive::to_value).collect()),
            ),
            ("has_main", Value::Bool(self.has_main)),
            ("errors", Value::strings(self.errors.iter().cloned())),
        ])
    }
}

/// gazelle_cc's `CollectIncludes`: every include, every branch walked.
fn collect_includes(directives: &[Directive], out: &mut Vec<Include>) {
    for d in directives {
        match d {
            Directive::Include(i) => out.push(i.clone()),
            Directive::If(branches) => {
                for b in branches {
                    collect_includes(&b.body, out);
                }
            }
            _ => {}
        }
    }
}

fn parse(code: &[u8]) -> Parsed {
    let mut p = Parser {
        tokens: tokens(code),
        next: 0,
        has_main: false,
        errors: Vec::new(),
    };
    let directives = p.directives_until(|t| t == Ty::Eof);
    Parsed {
        directives,
        has_main: p.has_main,
        errors: p.errors,
    }
}

/// gazelle_cc's `parser`, over the stream.
struct Parser {
    tokens: Vec<Token>,
    next: usize,
    has_main: bool,
    errors: Vec<String>,
}

type Res<T> = Result<T, String>;

/// Binding powers of gazelle_cc's precedence parser.
const LOWEST: u8 = 0;
const OR: u8 = 1;
const AND: u8 = 2;
const COMPARE: u8 = 3;
const BANG: u8 = 4;
const PARENS: u8 = 5;

impl Parser {
    fn peek(&self) -> Ty {
        self.tokens.get(self.next).map_or(Ty::Eof, |t| t.ty)
    }

    fn location(&self) -> Pos {
        self.tokens.get(self.next).map_or(EOF_POS, |t| t.pos)
    }

    fn advance(&mut self) -> Token {
        match self.tokens.get(self.next) {
            Some(t) => {
                self.next += 1;
                t.clone()
            }
            None => Token {
                ty: Ty::Eof,
                text: String::new(),
                pos: EOF_POS,
            },
        }
    }

    fn left(&self) -> usize {
        self.tokens.len() - self.next
    }

    fn expect(&mut self, ty: Ty) -> Res<Token> {
        if self.peek() != ty {
            return Err(format!(
                "{}: expected {}, got {}",
                self.location(),
                ty.describe(),
                self.peek().describe()
            ));
        }
        Ok(self.advance())
    }

    fn drop_newlines(&mut self) {
        while self.peek() == Ty::Newline {
            self.advance();
        }
    }

    /// `parseDirectivesUntil`.
    fn directives_until(&mut self, stop: impl Fn(Ty) -> bool) -> Vec<Directive> {
        let mut out = Vec::new();
        while !stop(self.peek()) {
            match self.peek() {
                Ty::Eof => return out,
                Ty::Identifier => {
                    if self.try_main() {
                        self.has_main = true;
                    }
                }
                t if t.is_directive() => match self.directive() {
                    Ok(d) => out.push(d),
                    Err(e) => self.errors.push(e),
                },
                _ => {
                    self.advance();
                }
            }
        }
        out
    }

    /// `tryParseMainFunction`.
    fn try_main(&mut self) -> bool {
        self.advance();
        self.drop_newlines();
        let is_main = |t: &Token| {
            matches!(
                t.text.as_str(),
                "main" | "wmain" | "_tmain" | "WinMain" | "wWinMain" | "_tWinMain"
            )
        };
        if self.left() < 2 || !is_main(&self.tokens[self.next]) {
            return false;
        }
        self.advance();
        self.drop_newlines();
        if self.peek() != Ty::ParenLeft {
            return false;
        }
        self.advance();
        true
    }

    /// `parseDirective`.
    fn directive(&mut self) -> Res<Directive> {
        match self.peek() {
            Ty::Include | Ty::IncludeNext => self.include(),
            Ty::If | Ty::Ifdef | Ty::Ifndef => {
                let block = self.if_block();
                if block.is_err() {
                    self.skip_if_block();
                }
                block
            }
            Ty::Define => self.define(),
            Ty::Undef => {
                self.advance();
                Ok(Directive::Undef(self.ident()?))
            }
            _ => {
                let t = self.advance();
                if t.ty.ends_branch() {
                    self.skip_if_block();
                    return Err(format!("{}: unpaired `#if`: {}", t.pos, t.ty.describe()));
                }
                Err(format!(
                    "{}: expected directive, got {}",
                    t.pos,
                    t.ty.describe()
                ))
            }
        }
    }

    /// `parseIncludeDirective`.
    fn include(&mut self) -> Res<Directive> {
        self.advance();
        match self.peek() {
            Ty::SystemPath => {
                let t = self.advance();
                let path = t.text.strip_prefix('<').unwrap_or(&t.text);
                let path = path.strip_suffix('>').unwrap_or(path);
                Ok(Directive::Include(Include {
                    path: path.to_owned(),
                    system: true,
                    line: t.pos.line,
                }))
            }
            Ty::String => {
                let t = self.advance();
                Ok(Directive::Include(Include {
                    path: t.text.trim_matches('"').to_owned(),
                    system: false,
                    line: t.pos.line,
                }))
            }
            other => Err(format!(
                "{}: expected {} or {}, got {}",
                self.location(),
                Ty::SystemPath.describe(),
                Ty::String.describe(),
                other.describe()
            )),
        }
    }

    fn ident(&mut self) -> Res<String> {
        Ok(self.expect(Ty::Identifier)?.text)
    }

    /// `parseDefineDirective`.
    fn define(&mut self) -> Res<Directive> {
        self.advance();
        let name = self.ident()?;
        let mut args = Vec::new();
        if self.peek() == Ty::ParenLeft {
            self.advance();
            loop {
                match self.peek() {
                    Ty::ParenRight => {
                        self.advance();
                        break;
                    }
                    Ty::Comma => {
                        self.advance();
                    }
                    Ty::Identifier => args.push(self.advance().text),
                    other => {
                        return Err(format!(
                            "{}: unexpected {} while parsing macro argument list of {name:?}",
                            self.location(),
                            other.describe()
                        ));
                    }
                }
            }
        }
        let body = self.until_newline();
        Ok(Directive::Define { name, args, body })
    }

    /// `readUntilNewline`: the tokens up to the end of the line, which goes
    /// too.
    fn until_newline(&mut self) -> Vec<String> {
        let end = self.tokens[self.next..]
            .iter()
            .position(|t| t.ty == Ty::Newline)
            .map(|i| self.next + i);
        let stop = end.unwrap_or(self.tokens.len());
        let out = self.tokens[self.next..stop]
            .iter()
            .map(|t| t.text.clone())
            .collect();
        self.next = end.map_or(self.tokens.len(), |e| e + 1);
        out
    }

    /// `parseIfBlock`.
    fn if_block(&mut self) -> Res<Directive> {
        let mut last_ty = self.peek();
        let mut last_pos = self.location();
        let mut branches = vec![self.branch("if")?];
        loop {
            match self.peek() {
                Ty::Elif | Ty::Elifdef | Ty::Elifndef => {
                    last_ty = self.peek();
                    last_pos = self.location();
                    branches.push(self.branch("elif")?);
                }
                Ty::Else => {
                    last_ty = self.peek();
                    last_pos = self.location();
                    self.advance();
                    let body = self.directives_until(|t| t == Ty::Endif);
                    branches.push(Branch {
                        kind: "else",
                        condition: None,
                        body,
                    });
                }
                Ty::Endif => {
                    self.advance();
                    return Ok(Directive::If(branches));
                }
                _ => {
                    return Err(format!(
                        "{last_pos}: missing {} for {}",
                        Ty::Endif.describe(),
                        last_ty.describe()
                    ));
                }
            }
        }
    }

    /// `parseIfBranch`.
    fn branch(&mut self, kind: &'static str) -> Res<Branch> {
        let condition = match self.advance().ty {
            Ty::Ifdef | Ty::Elifdef => Expr::Defined(self.ident()?),
            Ty::Ifndef | Ty::Elifndef => Expr::Not(Box::new(Expr::Defined(self.ident()?))),
            Ty::If | Ty::Elif => self.condition()?,
            other => {
                return Err(format!(
                    "unsupported branch directive: {}",
                    other.describe()
                ));
            }
        };
        let body = self.directives_until(Ty::ends_branch);
        Ok(Branch {
            kind,
            condition: Some(condition),
            body,
        })
    }

    /// `skipIfBlock`: on to the next `#endif`, nesting ignored.
    fn skip_if_block(&mut self) {
        loop {
            match self.advance().ty {
                Ty::Endif | Ty::Eof => return,
                _ => {}
            }
        }
    }

    /// `parseExpr`: a condition and the rest of its line.
    fn condition(&mut self) -> Res<Expr> {
        let expr = self.expr(LOWEST);
        let end = self.location();
        let tail = self.until_newline();
        let expr = expr?;
        if !tail.is_empty() {
            return Err(format!(
                "{end}: unexpected token(s) in expression: {}",
                tail.join(" ")
            ));
        }
        Ok(expr)
    }

    fn precedence(ty: Ty) -> Option<u8> {
        Some(match ty {
            Ty::Not => BANG,
            Ty::ParenLeft => PARENS,
            Ty::Defined => LOWEST,
            Ty::Or => OR,
            Ty::And => AND,
            _ if ty.comparison().is_some() => COMPARE,
            _ => return None,
        })
    }

    /// `parseExprPrecedence`, gazelle_cc's Pratt parser.
    fn expr(&mut self, min: u8) -> Res<Expr> {
        let mut result = match self.peek() {
            Ty::Not => {
                self.advance();
                Expr::Not(Box::new(self.expr(BANG + 1)?))
            }
            Ty::ParenLeft => {
                self.advance();
                let e = self.expr(LOWEST + 1)?;
                self.expect(Ty::ParenRight)?;
                e
            }
            Ty::Defined => {
                self.advance();
                if self.peek() == Ty::ParenLeft {
                    self.advance();
                    let name = self.ident()?;
                    self.expect(Ty::ParenRight)?;
                    Expr::Defined(name)
                } else {
                    Expr::Defined(self.ident()?)
                }
            }
            _ => self.value()?,
        };
        loop {
            let ty = self.peek();
            let Some(p) = Self::precedence(ty) else {
                return Ok(result);
            };
            if p < min {
                return Ok(result);
            }
            result = match ty {
                Ty::Or => {
                    self.advance();
                    Expr::Or(Box::new(result), Box::new(self.expr(OR + 1)?))
                }
                Ty::And => {
                    self.advance();
                    Expr::And(Box::new(result), Box::new(self.expr(AND + 1)?))
                }
                Ty::ParenLeft => self.apply(result)?,
                _ => match ty.comparison() {
                    Some(op) => {
                        self.advance();
                        Expr::Compare(Box::new(result), op, Box::new(self.expr(COMPARE + 1)?))
                    }
                    None => return Ok(result),
                },
            };
        }
    }

    /// `parseBinaryApplyOperator`: a macro call.
    fn apply(&mut self, callee: Expr) -> Res<Expr> {
        let open = self.advance();
        let Expr::Ident(name) = callee else {
            let ty = match callee {
                Expr::Int(_) => "parser.ConstantInt",
                Expr::Defined(_) => "parser.Defined",
                Expr::Not(_) => "parser.Not",
                Expr::And(..) => "parser.And",
                Expr::Or(..) => "parser.Or",
                Expr::Compare(..) => "parser.Compare",
                Expr::Apply(..) => "parser.Apply",
                Expr::Ident(_) => unreachable!(),
            };
            return Err(format!(
                "{}: expected identifier for apply operator, got {ty}",
                open.pos
            ));
        };
        let mut args = Vec::new();
        loop {
            match self.peek() {
                Ty::Eof | Ty::Newline => {
                    return Err(format!(
                        "{}: unexpected {} while parsing apply operator {name:?}",
                        self.location(),
                        self.peek().describe()
                    ));
                }
                Ty::Comma => {
                    self.advance();
                }
                Ty::ParenRight => {
                    self.advance();
                    return Ok(Expr::Apply(name, args));
                }
                _ => args.push(self.expr(LOWEST)?),
            }
        }
    }

    /// `parseValue`: an integer or an identifier.
    fn value(&mut self) -> Res<Expr> {
        let t = self.advance();
        match t.ty {
            Ty::Integer => {
                if let Some(v) = parse_int(&t.text) {
                    return Ok(Expr::Int(v));
                }
            }
            Ty::Identifier => return Ok(Expr::Ident(t.text)),
            _ => {}
        }
        Err(format!(
            "{}: expected {} or {}, got {}",
            t.pos,
            Ty::Integer.describe(),
            Ty::Identifier.describe(),
            t.ty.describe()
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(src: &str) -> Value {
        CPreprocess
            .compile(&[])
            .unwrap()
            .run(&Source::new(src.as_bytes()))
            .unwrap()
    }

    fn includes(v: &Value) -> Vec<(String, bool, i64)> {
        let Some(Value::List(items)) = v.get("includes") else {
            panic!("{v:?}")
        };
        items
            .iter()
            .map(|i| {
                (
                    i.get("path").unwrap().as_str().unwrap().to_owned(),
                    i.get("system") == Some(&Value::Bool(true)),
                    match i.get("line") {
                        Some(Value::Int(n)) => *n,
                        _ => panic!(),
                    },
                )
            })
            .collect()
    }

    fn errors(v: &Value) -> Vec<String> {
        let Some(Value::List(items)) = v.get("errors") else {
            panic!("{v:?}")
        };
        items
            .iter()
            .map(|e| e.as_str().unwrap().to_owned())
            .collect()
    }

    #[test]
    fn includes_quoted_and_angled_in_every_branch() {
        let v = run(
            "#include <stdio.h>\n#  include \"a/b.h\" // c\n#ifdef _WIN32\n#include <windows.h>\n\
             #elif defined(__linux__) && X >= 2\n#include_next <unistd.h>\n#else\n#include \"other.h\"\n#endif\n",
        );
        assert_eq!(
            includes(&v),
            vec![
                ("stdio.h".into(), true, 1),
                ("a/b.h".into(), false, 2),
                ("windows.h".into(), true, 4),
                ("unistd.h".into(), true, 6),
                ("other.h".into(), false, 8),
            ]
        );
        assert!(errors(&v).is_empty());
        let Some(Value::List(ds)) = v.get("directives") else {
            panic!()
        };
        assert_eq!(ds.len(), 3);
        let Some(Value::List(branches)) = ds[2].get("branches") else {
            panic!()
        };
        assert_eq!(branches.len(), 3);
        let cond = branches[1].get("condition").unwrap();
        assert_eq!(cond.get("op").unwrap().as_str(), Some("and"));
        assert_eq!(
            cond.get("right").unwrap().get("op").unwrap().as_str(),
            Some(">=")
        );
        assert_eq!(branches[2].get("condition"), Some(&Value::None));
    }

    #[test]
    fn main_functions_are_found_anywhere_outside_directives() {
        let has_main = |s: &str| run(s).get("has_main") == Some(&Value::Bool(true));
        assert!(has_main("int main(int argc, char** argv) { return 0; }\n"));
        assert!(has_main("#ifdef X\nint\nWinMain\n(void) {}\n#endif\n"));
        assert!(!has_main("#define M int main(\n"));
        assert!(!has_main("int mainx() {}\n"));
        assert!(!has_main("// int main() {}\n"));
        assert!(!has_main("const char* s = \"int main()\";\n"));
    }

    #[test]
    fn defines_carry_their_first_body_token_as_a_value() {
        let v = run("#define A 0x10\n#define B(x, y) x\n#define C\n#define D (1)\n#undef A\n");
        let Some(Value::List(ds)) = v.get("directives") else {
            panic!()
        };
        assert_eq!(ds[0].get("value"), Some(&Value::Int(16)));
        assert_eq!(ds[1].get("args"), Some(&Value::strings(["x", "y"])));
        assert_eq!(ds[2].get("body"), Some(&Value::List(vec![])));
        assert_eq!(ds[3].get("kind").unwrap().as_str(), Some("undef"));
        assert_eq!(
            errors(&v),
            vec!["4:12: unexpected integer literal while parsing macro argument list of \"D\""]
        );
    }

    #[test]
    fn unparsable_blocks_skip_to_the_next_endif() {
        let v = run(
            "#if __has_include(\"a.h\")\n#include <a.h>\n#endif\n#include <b.h>\n#endif\n#include <c.h>\n",
        );
        assert_eq!(includes(&v), vec![("b.h".into(), true, 4)]);
        assert_eq!(
            errors(&v),
            vec![
                "1:19: expected integer literal or identifier, got \"string literal\"".to_owned(),
                "5:1: unpaired `#if`: directive '#endif'".to_owned(),
            ]
        );
        let v = run("#if X > 1L\n#include <a.h>\n#endif\n");
        assert_eq!(
            errors(&v),
            vec!["1:10: unexpected token(s) in expression: L"]
        );
    }

    #[test]
    fn other_characters_take_the_length_of_the_next_integer() {
        let v = run("#define A -128\n#define B *x 7\n");
        let Some(Value::List(ds)) = v.get("directives") else {
            panic!()
        };
        assert_eq!(ds[0].get("body"), Some(&Value::strings(["-12", "8"])));
        assert_eq!(ds[0].get("value"), Some(&Value::Int(-12)));
        assert_eq!(ds[1].get("body"), Some(&Value::strings(["*", "x", "7"])));
    }

    #[test]
    fn integers_parse_as_go_parses_them() {
        assert_eq!(parse_int("0x1F"), Some(31));
        assert_eq!(parse_int("010"), Some(8));
        assert_eq!(parse_int("0b11"), Some(3));
        assert_eq!(parse_int("0"), Some(0));
        assert_eq!(parse_int("4294967296"), None);
        assert_eq!(parse_int("1L"), None);
    }
}
