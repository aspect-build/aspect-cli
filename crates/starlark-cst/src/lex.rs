//! The lexer, a port of buildtools' `build/lex.go`.
//!
//! It turns source text into the tokens the grammar expects: punctuation as its
//! character code, named tokens (identifiers, strings, keywords, indentation) as the
//! codes below. Newlines inside brackets are skipped; at the top level each newline
//! is a token, and so is a comment alone on its line. Every other comment is kept
//! aside, as a line comment or an end-of-line (suffix) comment, and attached to the
//! syntax tree after parsing. The [`Features`] decide which words are keywords,
//! whether `...` is a token, and where a comment after `):` goes.
//!
//! Token kinds are this module's own: punctuation is its character code, and
//! named tokens are numbered from [`FIRST_NAMED`] in the order of [`NAMED`],
//! which the parser translates to each grammar's codes by name.

use crate::features::{Feature, Features};
use crate::parse::ParseError;
use crate::quote::unquote;
use crate::syntax::{Comment, Position};

/// The kind of the first named token, [`AUGM`].
pub(crate) const FIRST_NAMED: i32 = 57346;

/// The names the grammars give the named token kinds, from [`FIRST_NAMED`] on.
pub(crate) const NAMED: [&str; 36] = [
    "_AUGM",
    "_AND",
    "_COMMENT",
    "_EOF",
    "_EQ",
    "_FOR",
    "_GE",
    "_IDENT",
    "_INT",
    "_IF",
    "_ELSE",
    "_ELIF",
    "_IN",
    "_IS",
    "_LAMBDA",
    "_LOAD",
    "_LE",
    "_NE",
    "_STAR_STAR",
    "_INT_DIV",
    "_BIT_LSH",
    "_BIT_RSH",
    "_ARROW",
    "_NOT",
    "_OR",
    "_STRING",
    "_DEF",
    "_RETURN",
    "_PASS",
    "_BREAK",
    "_CONTINUE",
    "_INDENT",
    "_UNINDENT",
    "_ELLIPSIS",
    "_CAST",
    "_ISINSTANCE",
];

pub(crate) const AUGM: i32 = 57346;
pub(crate) const AND: i32 = 57347;
pub(crate) const COMMENT: i32 = 57348;
pub(crate) const EOF: i32 = 57349;
pub(crate) const EQ: i32 = 57350;
pub(crate) const FOR: i32 = 57351;
pub(crate) const GE: i32 = 57352;
pub(crate) const IDENT: i32 = 57353;
pub(crate) const INT: i32 = 57354;
pub(crate) const IF: i32 = 57355;
pub(crate) const ELSE: i32 = 57356;
pub(crate) const ELIF: i32 = 57357;
pub(crate) const IN: i32 = 57358;
pub(crate) const IS: i32 = 57359;
pub(crate) const LAMBDA: i32 = 57360;
pub(crate) const LOAD: i32 = 57361;
pub(crate) const LE: i32 = 57362;
pub(crate) const NE: i32 = 57363;
pub(crate) const STAR_STAR: i32 = 57364;
pub(crate) const INT_DIV: i32 = 57365;
pub(crate) const BIT_LSH: i32 = 57366;
pub(crate) const BIT_RSH: i32 = 57367;
pub(crate) const ARROW: i32 = 57368;
pub(crate) const NOT: i32 = 57369;
pub(crate) const OR: i32 = 57370;
pub(crate) const STRING: i32 = 57371;
pub(crate) const DEF: i32 = 57372;
pub(crate) const RETURN: i32 = 57373;
pub(crate) const PASS: i32 = 57374;
pub(crate) const BREAK: i32 = 57375;
pub(crate) const CONTINUE: i32 = 57376;
pub(crate) const INDENT: i32 = 57377;
pub(crate) const UNINDENT: i32 = 57378;
/// `...`, a token with [`Feature::TypeAnnotations`] or [`Feature::EllipsisValues`].
pub(crate) const ELLIPSIS: i32 = 57379;
/// The keywords of [`Feature::CastIsInstance`].
pub(crate) const CAST: i32 = 57380;
pub(crate) const ISINSTANCE: i32 = 57381;

/// One token and the data the grammar actions read from it.
#[derive(Clone, Debug, Default)]
pub(crate) struct Token {
    pub kind: i32,
    pub pos: Position,
    /// The token as written (for a comment, without the newline).
    pub tok: String,
    /// The decoded value of a string token.
    pub str_val: Vec<u8>,
    /// Whether a string token was triple-quoted.
    pub triple: bool,
}

pub(crate) struct Lexer<'a> {
    filename: &'a str,
    features: Features,
    /// The whole input, with a newline appended.
    complete: Vec<u8>,
    /// Byte offset of the remaining input.
    rem: usize,
    /// Byte offset where the token being scanned starts.
    token_start: usize,
    /// Most recently returned token, for error messages.
    pub last_token: String,
    pos: Position,
    pub line_comments: Vec<Comment>,
    pub suffix_comments: Vec<Comment>,
    /// Nesting of brackets.
    depth: i32,
    /// Whether the current line has only whitespace before the current position.
    clean_line: bool,
    /// Indentation of the current line, in spaces.
    indent: i32,
    indents: Vec<i32>,
}

fn is_ident(c: i32) -> bool {
    (b'0' as i32..=b'9' as i32).contains(&c)
        || (b'A' as i32..=b'Z' as i32).contains(&c)
        || (b'a' as i32..=b'z' as i32).contains(&c)
        || c == b'_' as i32
        || c >= 0x80
}

fn keyword(tok: &str, features: Features) -> i32 {
    match tok {
        "cast" if features.has(Feature::CastIsInstance) => CAST,
        "isinstance" if features.has(Feature::CastIsInstance) => ISINSTANCE,
        "and" => AND,
        "for" => FOR,
        "if" => IF,
        "else" => ELSE,
        "elif" => ELIF,
        "in" => IN,
        "is" => IS,
        "lambda" => LAMBDA,
        "load" => LOAD,
        "not" => NOT,
        "or" => OR,
        "def" => DEF,
        "return" => RETURN,
        "pass" => PASS,
        "break" => BREAK,
        "continue" => CONTINUE,
        _ => 0,
    }
}

impl<'a> Lexer<'a> {
    pub fn new(filename: &'a str, data: &str, features: Features) -> Lexer<'a> {
        let mut complete = Vec::with_capacity(data.len() + 1);
        complete.extend_from_slice(data.as_bytes());
        complete.push(b'\n');
        Lexer {
            filename,
            features,
            complete,
            rem: 0,
            token_start: 0,
            last_token: String::new(),
            pos: Position {
                line: 1,
                line_rune: 1,
                byte: 0,
            },
            line_comments: Vec::new(),
            suffix_comments: Vec::new(),
            depth: 0,
            clean_line: true,
            indent: 0,
            indents: vec![0],
        }
    }

    /// The position after the last token read, where buildtools reports syntax
    /// errors.
    pub fn pos(&self) -> Position {
        self.pos
    }

    pub fn error(&self, msg: impl Into<String>, pos: Position) -> ParseError {
        ParseError {
            message: msg.into(),
            filename: self.filename.to_string(),
            pos,
        }
    }

    fn current_indent(&self) -> i32 {
        *self.indents.last().unwrap()
    }

    fn eof(&self) -> bool {
        self.rem >= self.complete.len()
    }

    fn decode(&self, at: usize) -> (i32, usize) {
        let b = self.complete[at];
        if b < 0x80 {
            return (b as i32, 1);
        }
        let len = match b {
            0xC0..=0xDF => 2,
            0xE0..=0xEF => 3,
            _ => 4,
        };
        let end = (at + len).min(self.complete.len());
        match std::str::from_utf8(&self.complete[at..end]) {
            Ok(s) => (s.chars().next().unwrap() as i32, len),
            Err(_) => (0xFFFD, 1),
        }
    }

    fn peek_rune(&self) -> i32 {
        if self.eof() {
            return 0;
        }
        self.decode(self.rem).0
    }

    fn read_rune(&mut self) -> Result<i32, ParseError> {
        if self.eof() {
            return Err(self.error("internal lexer error: readRune at EOF", self.pos));
        }
        let (r, size) = self.decode(self.rem);
        self.rem += size;
        if r == b'\n' as i32 {
            self.pos.line += 1;
            self.pos.line_rune = 1;
        } else {
            self.pos.line_rune += 1;
        }
        self.pos.byte += size as i32;
        Ok(r)
    }

    fn token_text(&self) -> String {
        String::from_utf8_lossy(&self.complete[self.token_start..self.rem]).into_owned()
    }

    fn make(&mut self, kind: i32, pos: Position, tok: Option<String>) -> Token {
        let tok = match tok {
            Some(t) => t,
            None => {
                let t = self.token_text();
                self.last_token = t.clone();
                t
            }
        };
        Token {
            kind,
            pos,
            tok,
            str_val: Vec::new(),
            triple: false,
        }
    }

    /// Returns the next token.
    pub fn lex(&mut self) -> Result<Token, ParseError> {
        let mut count_nl = 0;
        while !self.eof() {
            let c = self.peek_rune();
            if c == b' ' as i32 || c == b'\t' as i32 || c == b'\r' as i32 || c == b'\n' as i32 {
                if c == b'\n' as i32 {
                    self.indent = 0;
                    self.clean_line = true;
                    if self.depth == 0 {
                        self.token_start = self.rem;
                        let pos = self.pos;
                        self.read_rune()?;
                        return Ok(self.make(b'\n' as i32, pos, None));
                    }
                    count_nl += 1;
                } else if c == b' ' as i32 && self.clean_line {
                    self.indent += 1;
                }
                self.read_rune()?;
                continue;
            }

            if c == b'#' as i32 {
                self.indent = 0;
                let is_line_comment = self.clean_line;
                self.clean_line = true;

                let here = self.pos.byte as usize;
                let line_start = self.complete[..here]
                    .iter()
                    .rposition(|&b| b == b'\n')
                    .map(|i| i + 1)
                    .unwrap_or(0);
                let prefix: Vec<u8> = trim_space(&self.complete[line_start..here])
                    .iter()
                    .copied()
                    .filter(|&b| b != b' ')
                    .collect();
                let is_suffix = !(prefix.is_empty()
                    || (prefix == b"):" && !self.features.has(Feature::HeaderSuffixComments))
                    || matches!(prefix.last(), Some(b'[' | b'(' | b'{')));

                self.token_start = self.rem;
                let pos = self.pos;
                while !self.eof() && self.peek_rune() != b'\n' as i32 {
                    self.read_rune()?;
                }
                let tok = self.token_text().trim_end_matches('\n').to_string();
                self.last_token = "comment".to_string();

                if self.depth == 0 && is_line_comment {
                    return Ok(self.make(COMMENT, pos, Some(tok)));
                }
                if count_nl > 1 {
                    self.line_comments.push(Comment {
                        start: pos,
                        token: String::new(),
                    });
                }
                let comment = Comment {
                    start: pos,
                    token: tok,
                };
                if is_suffix {
                    self.suffix_comments.push(comment);
                } else {
                    self.line_comments.push(comment);
                }
                count_nl = 0;
                continue;
            }

            if c == b'\\' as i32
                && self.rem + 1 < self.complete.len()
                && self.complete[self.rem + 1] == b'\n'
            {
                self.read_rune()?;
                self.read_rune()?;
                continue;
            }
            break;
        }

        let pos = self.pos;
        if self.depth == 0 && self.clean_line {
            if self.indent > self.current_indent() {
                self.indents.push(self.indent);
                self.last_token = "indent".to_string();
                self.clean_line = false;
                return Ok(self.make(INDENT, pos, Some(String::new())));
            } else if self.indent < self.current_indent() {
                self.indents.pop();
                if self.indent > self.current_indent() {
                    return Err(self.error("unexpected indentation", pos));
                }
                self.last_token = "unindent".to_string();
                return Ok(self.make(UNINDENT, pos, Some(String::new())));
            }
        }
        self.clean_line = false;

        if self.eof() && self.current_indent() > 0 {
            self.indents.pop();
            self.last_token = "unindent".to_string();
            return Ok(self.make(UNINDENT, pos, Some(String::new())));
        }

        self.token_start = self.rem;
        if self.eof() {
            self.last_token = "EOF".to_string();
            return Ok(self.make(EOF, pos, Some(String::new())));
        }

        let c = self.peek_rune();
        let punct = |c: i32, set: &[u8]| set.iter().any(|&b| b as i32 == c);
        if punct(c, b"[({") {
            self.depth += 1;
            self.read_rune()?;
            return Ok(self.make(c, pos, None));
        }
        if punct(c, b"])}") {
            self.depth -= 1;
            self.read_rune()?;
            return Ok(self.make(c, pos, None));
        }
        if c == b'.' as i32
            && (self.features.has(Feature::TypeAnnotations)
                || self.features.has(Feature::EllipsisValues))
            && self.complete[self.rem..].starts_with(b"...")
        {
            self.rem += 3;
            self.pos.line_rune += 3;
            self.pos.byte += 3;
            return Ok(self.make(ELLIPSIS, pos, None));
        }
        if punct(c, b".:;,") {
            self.read_rune()?;
            return Ok(self.make(c, pos, None));
        }
        if punct(c, b"<>=!+-*/%|&~^") {
            self.read_rune()?;
            if c == b'~' as i32 {
                return Ok(self.make(c, pos, None));
            }
            if c == b'*' as i32 && self.peek_rune() == b'*' as i32 {
                self.read_rune()?;
                return Ok(self.make(STAR_STAR, pos, None));
            }
            if c == b'-' as i32 && self.peek_rune() == b'>' as i32 {
                self.read_rune()?;
                return Ok(self.make(ARROW, pos, None));
            }
            let mut c = c;
            if c == self.peek_rune() {
                if c == b'/' as i32 {
                    self.read_rune()?;
                    c = INT_DIV;
                } else if c == b'<' as i32 {
                    self.read_rune()?;
                    c = BIT_LSH;
                } else if c == b'>' as i32 {
                    self.read_rune()?;
                    c = BIT_RSH;
                }
            }
            if self.peek_rune() == b'=' as i32 {
                self.read_rune()?;
                let kind = if c == b'<' as i32 {
                    LE
                } else if c == b'>' as i32 {
                    GE
                } else if c == b'=' as i32 {
                    EQ
                } else if c == b'!' as i32 {
                    NE
                } else {
                    AUGM
                };
                return Ok(self.make(kind, pos, None));
            }
            return Ok(self.make(c, pos, None));
        }

        let is_raw = c == b'r' as i32
            && self.rem + 1 < self.complete.len()
            && (self.complete[self.rem + 1] == b'"' || self.complete[self.rem + 1] == b'\'');
        if is_raw || c == b'"' as i32 || c == b'\'' as i32 {
            if is_raw {
                self.read_rune()?;
            }
            return self.lex_string(pos);
        }

        if !is_ident(c) {
            let shown = char::from_u32(c as u32).unwrap_or('\u{FFFD}');
            return Err(self.error(format!("unexpected input character `{shown}`"), pos));
        }
        loop {
            let c = self.peek_rune();
            if !is_ident(c) {
                if c == b'+' as i32 || c == b'-' as i32 {
                    let t = &self.complete[self.token_start..self.rem];
                    let exponent = !t.is_empty()
                        && t[0].is_ascii_digit()
                        && matches!(t[t.len() - 1], b'e' | b'E');
                    if !exponent {
                        break;
                    }
                } else {
                    break;
                }
            }
            self.read_rune()?;
        }
        let tok = self.token_text();
        self.last_token = tok.clone();
        let kind = match keyword(&tok, self.features) {
            0 if tok.as_bytes()[0].is_ascii_digit() => INT,
            0 => IDENT,
            k => k,
        };
        Ok(self.make(kind, pos, Some(tok)))
    }

    fn lex_string(&mut self, pos: Position) -> Result<Token, ParseError> {
        let quote = self.peek_rune();
        let q = quote as u8;
        let r = &self.complete[self.rem..];
        if r.len() >= 3 && r[0] == q && r[1] == q && r[2] == q {
            self.read_rune()?;
            self.read_rune()?;
            self.read_rune()?;
            let (mut c2, mut c3) = (0, 0);
            loop {
                if self.eof() {
                    return Err(self.error("unexpected EOF in string", pos));
                }
                let c1 = c2;
                c2 = c3;
                c3 = self.read_rune()?;
                if c1 == quote && c2 == quote && c3 == quote {
                    break;
                }
                if c3 == b'\\' as i32 {
                    if self.eof() {
                        return Err(self.error("unexpected EOF in string", pos));
                    }
                    self.read_rune()?;
                }
            }
        } else {
            self.read_rune()?;
            loop {
                if self.eof() {
                    return Err(self.error("unexpected EOF in string", pos));
                }
                if self.peek_rune() == b'\n' as i32 {
                    return Err(self.error("unexpected newline in string", self.pos));
                }
                let c = self.read_rune()?;
                if c == quote {
                    break;
                }
                if c == b'\\' as i32 {
                    if self.eof() {
                        return Err(self.error("unexpected EOF in string", pos));
                    }
                    self.read_rune()?;
                }
            }
        }
        let tok = self.token_text();
        self.last_token = tok.clone();
        let u = unquote(&tok);
        if let Some(e) = u.error {
            return Err(self.error(e, self.pos));
        }
        let mut t = self.make(STRING, pos, Some(tok));
        t.str_val = u.value;
        t.triple = u.triple;
        Ok(t)
    }
}

/// Trims leading and trailing white space, as Go's `bytes.TrimSpace` does.
fn trim_space(b: &[u8]) -> &[u8] {
    match std::str::from_utf8(b) {
        Ok(s) => s.trim().as_bytes(),
        Err(_) => {
            let start = b
                .iter()
                .position(|c| !c.is_ascii_whitespace())
                .unwrap_or(b.len());
            let end = b
                .iter()
                .rposition(|c| !c.is_ascii_whitespace())
                .map_or(start, |i| i + 1);
            &b[start..end]
        }
    }
}
