//! `go_file`: what Gazelle's Go language reads from a source file, a port of
//! its `goFileInfo` and `otherFileInfo` (`language/go/fileinfo.go`) as far
//! as they read the content, over the shared tree-sitter Go grammar. What the
//! file's name says (its extension, a `_test` suffix, GOOS and GOARCH
//! suffixes) is the extension's to read, since a result depends on the
//! content alone.
//!
//! For a `.go` file the content is read as Gazelle reads it:
//!
//! 1. The package clause and import declarations, which `go/parser` parses
//!    in imports-only mode: the file's first declaration must be its package
//!    clause, and a syntax error in it, in the import declarations after it,
//!    or between them ends the reading with no package name. What follows
//!    the imports does not matter. An import path is unquoted as Go unquotes
//!    it; one Go's scanner would refuse is such an error too.
//! 2. The `#cgo` lines of the doc comment of the `import "C"` spec (or of its
//!    declaration, when that holds one spec), as Gazelle's `saveCgo`; an
//!    invalid line ends the reading of the comment, keeping the lines
//!    before it. Doc comments follow `go/parser`'s lead comment rule: the
//!    group of comments on consecutive lines that ends on the line before,
//!    not counting comments on the line of the token before.
//! 3. The build constraint of the file header, read line by line as
//!    `go/build`'s `parseFileHeader` and Gazelle's `readTagsFromContent`
//!    read it, which is not a parse of Go; an error ends the reading with no
//!    constraint, embeds or main function.
//! 4. For a `main` package or one importing `embed`, every `//go:embed`
//!    comment's patterns and whether a function or method named `main` is
//!    declared at top level. Gazelle parses the whole file there and reads
//!    nothing when it has a syntax error; here a tree with an error node
//!    reads nothing.
//!
//! Steps 1 and 2 need only the file's header, so the file is first parsed
//! only up to its first top-level `func`, `type`, `var` or `const` at the
//! start of a line ([`header_end`]); the whole file is parsed when that
//! prefix does not parse cleanly or step 4 applies. Most of a large file is
//! never parsed, as `go/parser` in imports-only mode never reads it.
//!
//! For any other file, `header_constraint` is the constraint of its leading
//! comments, read as `otherFileInfo` reads them (`readComments`, then
//! `readTagsFromContent`); such a file is never parsed as Go.
//!
//! The result, schema version 1, is a record:
//!
//! | field | value |
//! | --- | --- |
//! | `package` | the package clause's name as written (a `_test` suffix kept), or `""` |
//! | `imports` | the import paths other than `"C"`, in file order |
//! | `cgo` | whether the file imports `"C"` |
//! | `cgo_flags` | each `#cgo` flag line, in order: a record with `verb` (`CPPFLAGS`, `CFLAGS`, `CXXFLAGS` or `LDFLAGS`), `opts` (the options, split as `go build` splits them, with `${SRCDIR}` left for the reader to expand), `constraint` and `constraint_tags` (of the line's conditions, None and `[]` without) |
//! | `constraint` | the file's build constraint in postfix form, or None (see [`constraint::Constraint::postfix`]) |
//! | `constraint_tags` | the tags the constraint names, in order |
//! | `embeds` | each `//go:embed` pattern: a record with `pattern`, `line` and `column` |
//! | `main` | whether a top-level `main` function or method is declared |
//! | `errors` | what Gazelle would log about the file, in order |
//! | `header_constraint`, `header_constraint_tags` | the constraint of the leading comments, for a file that is not Go |
//! | `header_error` | why the leading comments could not be read, or None |

pub mod constraint;

use std::sync::Arc;

use tree_sitter::Node;

use crate::grammar::{self, Grammar, Source};
use crate::registry::{Kind, Run};
use crate::value::Value;
use constraint::{Constraint, trim_space};

fn go() -> &'static Grammar {
    grammar::get("go").expect("the Go grammar is registered")
}

/// `generate.extract.go_file`.
pub struct GoFile;

impl Kind for GoFile {
    fn id(&self) -> &'static str {
        "go_file"
    }

    fn version(&self) -> u32 {
        1
    }

    fn arity(&self) -> usize {
        0
    }

    fn compile(&self, _args: &[String]) -> Result<Arc<dyn Run>, String> {
        Ok(Arc::new(GoFile))
    }

    fn key_extra(&self, _args: &[String]) -> String {
        go().version.to_owned()
    }
}

/// Whether the file's name makes it a Go source file; only those are parsed.
fn is_go(path: &str) -> bool {
    path.ends_with(".go")
}

impl Run for GoFile {
    fn run(&self, source: &Source) -> Result<Value, String> {
        file_info(source, is_go(source.path())).map(|i| i.to_value())
    }

    fn path_key(&self, path: &str) -> Option<String> {
        Some(is_go(path).to_string())
    }

    /// Gazelle's `goFileInfo` takes a directory named like a source for no
    /// source.
    fn skips_directories(&self) -> bool {
        true
    }
}

/// One `#cgo` flag line.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CgoFlags {
    pub verb: String,
    pub opts: Vec<String>,
    pub constraint: Option<Constraint>,
}

/// One `//go:embed` pattern and where it starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Embed {
    pub pattern: String,
    pub line: usize,
    pub column: usize,
}

/// What [`file_info`] reads.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FileInfo {
    pub package: String,
    pub imports: Vec<String>,
    pub cgo: bool,
    pub cgo_flags: Vec<CgoFlags>,
    pub constraint: Option<Constraint>,
    pub embeds: Vec<Embed>,
    pub main: bool,
    pub errors: Vec<String>,
    pub header_constraint: Option<Constraint>,
    pub header_error: Option<String>,
}

fn constraint_values(c: &Option<Constraint>) -> (Value, Value) {
    match c {
        Some(c) => (Value::strings(c.postfix()), Value::strings(c.tags())),
        None => (Value::None, Value::List(Vec::new())),
    }
}

impl FileInfo {
    fn to_value(&self) -> Value {
        let (constraint, tags) = constraint_values(&self.constraint);
        let (header, header_tags) = constraint_values(&self.header_constraint);
        Value::record([
            ("package", Value::String(self.package.clone())),
            ("imports", Value::strings(self.imports.iter().cloned())),
            ("cgo", Value::Bool(self.cgo)),
            (
                "cgo_flags",
                Value::List(
                    self.cgo_flags
                        .iter()
                        .map(|f| {
                            let (c, t) = constraint_values(&f.constraint);
                            Value::record([
                                ("verb", Value::String(f.verb.clone())),
                                ("opts", Value::strings(f.opts.iter().cloned())),
                                ("constraint", c),
                                ("constraint_tags", t),
                            ])
                        })
                        .collect(),
                ),
            ),
            ("constraint", constraint),
            ("constraint_tags", tags),
            (
                "embeds",
                Value::List(
                    self.embeds
                        .iter()
                        .map(|e| {
                            Value::record([
                                ("pattern", Value::String(e.pattern.clone())),
                                ("line", Value::Int(e.line as i64)),
                                ("column", Value::Int(e.column as i64)),
                            ])
                        })
                        .collect(),
                ),
            ),
            ("main", Value::Bool(self.main)),
            ("errors", Value::strings(self.errors.iter().cloned())),
            ("header_constraint", header),
            ("header_constraint_tags", header_tags),
            (
                "header_error",
                self.header_error.clone().map_or(Value::None, Value::String),
            ),
        ])
    }
}

/// Reads the file as Gazelle's `goFileInfo` (when `go_source`) and
/// `otherFileInfo` read it.
pub fn file_info(source: &Source, go_source: bool) -> Result<FileInfo, String> {
    file_info_parsing(source, go_source, true)
}

/// The byte offset of the file's first top-level `func`, `type`, `var` or
/// `const` keyword at the start of a line, outside comments and literals,
/// or None. Everything Gazelle reads in imports-only mode comes before it.
fn header_end(content: &[u8]) -> Option<usize> {
    let mut i = 0;
    let mut line_start = true;
    while i < content.len() {
        if line_start {
            for kw in [&b"func"[..], b"type", b"var", b"const"] {
                if content[i..].starts_with(kw)
                    && content
                        .get(i + kw.len())
                        .is_some_and(|&c| matches!(c, b' ' | b'\t' | b'(' | b'\n' | b'\r'))
                {
                    return Some(i);
                }
            }
        }
        line_start = false;
        match content[i] {
            b'\n' => {
                line_start = true;
                i += 1;
            }
            b'/' if content.get(i + 1) == Some(&b'/') => {
                i += content[i..]
                    .iter()
                    .position(|&c| c == b'\n')
                    .unwrap_or(content.len() - i);
            }
            b'/' if content.get(i + 1) == Some(&b'*') => {
                let end = content[i + 2..].windows(2).position(|w| w == b"*/")?;
                i += end + 4;
            }
            q @ (b'"' | b'\'') => {
                i += 1;
                while i < content.len() && content[i] != q && content[i] != b'\n' {
                    i += if content[i] == b'\\' { 2 } else { 1 };
                }
                i += 1;
            }
            b'`' => {
                let end = content[i + 1..].iter().position(|&c| c == b'`')?;
                i += end + 2;
            }
            _ => i += 1,
        }
    }
    None
}

/// [`file_info`], parsing only the file's header first when `prefix`.
fn file_info_parsing(source: &Source, go_source: bool, prefix: bool) -> Result<FileInfo, String> {
    let content = source.content();
    let mut info = FileInfo::default();
    match constraint::read_comments(content).and_then(constraint::read_tags) {
        Ok(c) => info.header_constraint = c,
        Err(e) => info.header_error = Some(e),
    }
    if !go_source {
        return Ok(info);
    }
    let header_tree = match header_end(content).filter(|_| prefix) {
        Some(end) => go()
            .parse(&content[..end])
            .ok()
            .filter(|t| !t.root_node().has_error()),
        None => None,
    };
    let full;
    let header_root = match &header_tree {
        Some(t) => t.root_node(),
        None => {
            full = source.tree(go())?;
            full.root_node()
        }
    };
    let header = match read_header(header_root, content) {
        Ok(h) => h,
        Err(e) => {
            info.errors.push(format!("error reading go file: {e}"));
            return Ok(info);
        }
    };
    info.package = header.package;
    let mut imports_embed = false;
    for spec in header.imports {
        if spec.path == "C" {
            info.cgo = true;
            if let Some(doc) = spec.doc
                && let Err(e) = save_cgo(&mut info, &group_text(&doc))
            {
                info.errors.push(format!("error reading go file: {e}"));
            }
            continue;
        }
        if spec.path == "embed" {
            imports_embed = true;
        }
        info.imports.push(spec.path);
    }
    match constraint::read_tags(content) {
        Ok(c) => info.constraint = c,
        Err(e) => {
            info.errors.push(format!("error reading go file: {e}"));
            return Ok(info);
        }
    }
    if imports_embed || info.package == "main" {
        let tree = source.tree(go())?;
        let root = tree.root_node();
        if let Some(e) = first_error(root) {
            let p = e.start_position();
            info.errors.push(format!(
                "error reading go file: {}:{}: syntax error",
                p.row + 1,
                p.column + 1
            ));
            return Ok(info);
        }
        let mut cursor = root.walk();
        for top in root.children(&mut cursor) {
            let main = match top.kind() {
                "function_declaration" | "method_declaration" => top.child_by_field_name("name"),
                _ => None,
            };
            if main.is_some_and(|n| text(n, content) == "main") {
                info.main = true;
            }
        }
        for c in comments(root, content) {
            let Some(rest) = c.text.strip_prefix("//go:embed") else {
                continue;
            };
            let skipped = rest.len() - rest.trim_start_matches([' ', '\t']).len();
            let (line, column) = (c.line, c.column + skipped);
            match parse_go_embed(trim_space(rest), line, column) {
                Ok(embeds) => info.embeds.extend(embeds),
                Err(e) => info.errors.push(format!(
                    "{line}:{column}: parsing //go:embed directive: {e}"
                )),
            }
        }
    }
    Ok(info)
}

fn text<'a>(node: Node, content: &'a [u8]) -> std::borrow::Cow<'a, str> {
    String::from_utf8_lossy(&content[node.byte_range()])
}

/// The first error or missing node under `node`, in document order.
fn first_error(node: Node) -> Option<Node> {
    if !node.has_error() {
        return None;
    }
    if node.is_error() || node.is_missing() {
        return Some(node);
    }
    let mut cursor = node.walk();
    let children: Vec<Node> = node.children(&mut cursor).collect();
    children.into_iter().find_map(first_error)
}

/// A comment, with its text as Go's scanner gives it (carriage returns
/// stripped) and where it starts and ends.
#[derive(Debug, Clone)]
struct Comment {
    text: String,
    line: usize,
    column: usize,
    end_line: usize,
}

fn comment(node: Node, content: &[u8]) -> Comment {
    let raw = &content[node.byte_range()];
    let slash_slash = raw.starts_with(b"//");
    let mut bytes = raw.to_vec();
    if slash_slash {
        bytes.retain(|&b| b != b'\r');
    } else if bytes.contains(&b'\r') {
        let mut kept = Vec::with_capacity(bytes.len());
        for (j, &b) in bytes.iter().enumerate() {
            if b != b'\r'
                || (kept.len() > 2 && kept.last() == Some(&b'*') && bytes.get(j + 1) == Some(&b'/'))
            {
                kept.push(b);
            }
        }
        bytes = kept;
    }
    let (start, end) = (node.start_position(), node.end_position());
    Comment {
        text: String::from_utf8_lossy(&bytes).into_owned(),
        line: start.row + 1,
        column: start.column + 1,
        end_line: end.row + 1,
    }
}

/// Every comment of the file, in order.
fn comments(root: Node, content: &[u8]) -> Vec<Comment> {
    let mut out = Vec::new();
    let mut stack = vec![root];
    while let Some(n) = stack.pop() {
        if n.kind() == "comment" {
            out.push(comment(n, content));
            continue;
        }
        let mut cursor = n.walk();
        let children: Vec<Node> = n.children(&mut cursor).collect();
        stack.extend(children.into_iter().rev());
    }
    out
}

/// `go/parser`'s lead comment of a token on `line`, given the comments
/// between it and the token before, which ends on `prev_line`: comments on
/// the line of the token before are its line comment, the rest group by
/// consecutive lines, and the last group is the lead comment when it ends on
/// the line before.
fn lead_comment(
    between: &[Comment],
    prev_line: Option<usize>,
    line: usize,
) -> Option<Vec<Comment>> {
    let mut i = 0;
    if let Some(prev) = prev_line
        && between.first().is_some_and(|c| c.line == prev)
    {
        let mut end = between[0].end_line;
        i = 1;
        while i < between.len() && between[i].line <= end {
            end = between[i].end_line;
            i += 1;
        }
    }
    let mut group: Vec<Comment> = Vec::new();
    let mut end = 0;
    for c in &between[i..] {
        if !group.is_empty() && c.line > end + 1 {
            group.clear();
        }
        end = c.end_line;
        group.push(c.clone());
    }
    (!group.is_empty() && end + 1 == line).then_some(group)
}

/// An import spec: its path and the doc comment Gazelle reads cgo flags
/// from.
struct ImportSpec {
    path: String,
    doc: Option<Vec<Comment>>,
}

struct Header {
    package: String,
    imports: Vec<ImportSpec>,
}

/// The tokens of the header in order, as `go/parser` sees them for lead
/// comments: the comments since the last token, and the line of that token,
/// where an automatic semicolon sits on the line it ends.
struct Walker<'a> {
    content: &'a [u8],
    prev_line: Option<usize>,
    comments: Vec<Comment>,
}

impl Walker<'_> {
    /// Takes `node`: a comment joins the pending comments; anything else
    /// returns the lead comment it gets and becomes the token before.
    fn token(&mut self, node: Node) -> Option<Option<Vec<Comment>>> {
        if node.kind() == "comment" {
            self.comments.push(comment(node, self.content));
            return None;
        }
        let lead = lead_comment(
            &self.comments,
            self.prev_line,
            node.start_position().row + 1,
        );
        self.comments.clear();
        let terminator = matches!(node.kind(), "\n" | ";");
        let row = if terminator {
            node.start_position().row
        } else {
            node.end_position().row
        };
        self.prev_line = Some(row + 1);
        Some(lead)
    }
}

/// The package clause and imports, as `go/parser` reads them in
/// imports-only mode, or why it would fail. The grammar keeps the newlines
/// and semicolons that end declarations out of the tree, so a missing one
/// shows as a gap without either between two declarations.
fn read_header(root: Node, content: &[u8]) -> Result<Header, String> {
    let at = |n: Node, msg: &str| {
        let p = n.start_position();
        format!("{}:{}: {msg}", p.row + 1, p.column + 1)
    };
    let mut w = Walker {
        content,
        prev_line: None,
        comments: Vec::new(),
    };
    let children: Vec<Node> = root.children(&mut root.walk()).collect();
    let mut package = None;
    let mut imports = Vec::new();
    let mut need_terminator = false;
    let mut prev_end = 0;
    for n in children {
        let gap = &content[prev_end.min(n.start_byte())..n.start_byte()];
        prev_end = n.end_byte();
        if gap.contains(&b'\n') || gap.contains(&b';') {
            need_terminator = false;
        }
        if n.kind() == "comment" {
            if content[n.byte_range()].contains(&b'\n') {
                need_terminator = false;
            }
            w.token(n);
            continue;
        }
        if need_terminator {
            return Err(at(n, "expected ';'"));
        }
        need_terminator = true;
        if package.is_none() {
            if n.kind() != "package_clause" || n.has_error() {
                return Err(at(n, "expected 'package'"));
            }
            let mut c = n.walk();
            let name = n
                .named_children(&mut c)
                .next()
                .map(|i| text(i, content).into_owned());
            package = Some(name.ok_or_else(|| at(n, "expected package name"))?);
            w.token(n);
            continue;
        }
        if n.kind() != "import_declaration" {
            if n.is_error() && stops_imports_badly(n) {
                return Err(at(n, "syntax error"));
            }
            break;
        }
        if n.has_error() {
            return Err(at(first_error(n).unwrap_or(n), "syntax error"));
        }
        let mut c = n.walk();
        let parts: Vec<Node> = n.children(&mut c).collect();
        let mut decl_doc = None;
        let mut specs = Vec::new();
        for p in parts {
            match p.kind() {
                "import" => decl_doc = w.token(p).flatten(),
                "import_spec" => {
                    w.token(p);
                    specs.push(import_spec(p, None, content)?);
                }
                "import_spec_list" => {
                    let mut c = p.walk();
                    let items: Vec<Node> = p.children(&mut c).collect();
                    for item in items {
                        match item.kind() {
                            "import_spec" => {
                                let doc = w.token(item).flatten();
                                specs.push(import_spec(item, doc, content)?);
                            }
                            _ => {
                                w.token(item);
                            }
                        }
                    }
                }
                _ => {
                    w.token(p);
                }
            }
        }
        if specs.len() == 1 && specs[0].doc.is_none() {
            specs[0].doc = decl_doc;
        }
        imports.extend(specs);
    }
    let Some(package) = package else {
        return Err("1:1: expected 'package', found 'EOF'".to_owned());
    };
    Ok(Header { package, imports })
}

/// Whether an error node after the imports fails `go/parser`'s
/// imports-only parse, which reads one token past the imports: it does when
/// that token is another `import` or one Go's scanner refuses, which the
/// grammar leaves as an error leaf.
fn stops_imports_badly(error: Node) -> bool {
    let mut first = error;
    while let Some(c) = first.child(0) {
        first = c;
    }
    first.kind() == "import" || first.is_error() || first.is_missing()
}

fn import_spec(
    spec: Node,
    doc: Option<Vec<Comment>>,
    content: &[u8],
) -> Result<ImportSpec, String> {
    let lit = spec
        .child_by_field_name("path")
        .ok_or_else(|| "missing import path".to_owned())?;
    let lit = text(lit, content);
    let path = unquote(&lit).ok_or_else(|| {
        let p = spec.start_position();
        format!("{}:{}: invalid import path {lit}", p.row + 1, p.column + 1)
    })?;
    Ok(ImportSpec { path, doc })
}

/// Go's `strconv.Unquote` of an import path literal.
fn unquote(lit: &str) -> Option<String> {
    if let Some(raw) = lit.strip_prefix('`') {
        let raw = raw.strip_suffix('`')?;
        return (!raw.contains('`')).then(|| raw.replace('\r', ""));
    }
    crate::proto::go_unquote(lit.as_bytes()).map(|b| String::from_utf8_lossy(&b).into_owned())
}

/// `go/ast`'s `isDirective`, on a `//` comment's text after the slashes.
fn is_directive(c: &str) -> bool {
    if c.starts_with("line ") || c.starts_with("extern ") || c.starts_with("export ") {
        return true;
    }
    let b = c.as_bytes();
    let Some(colon) = c.find(':') else {
        return false;
    };
    if colon == 0 || colon + 1 >= b.len() {
        return false;
    }
    (0..=colon + 1)
        .filter(|&i| i != colon)
        .all(|i| b[i].is_ascii_lowercase() || b[i].is_ascii_digit())
}

/// `go/ast`'s `CommentGroup.Text`, as far as `saveCgo` reads it: each
/// comment's lines without the comment markers and trailing white space,
/// directives left out.
fn group_text(group: &[Comment]) -> String {
    let mut lines = Vec::new();
    for c in group {
        let mut text = c.text.as_str();
        if text.as_bytes().get(1) == Some(&b'/') {
            text = &text[2..];
            if let Some(rest) = text.strip_prefix(' ') {
                text = rest;
            } else if !text.is_empty() && is_directive(text) {
                continue;
            }
        } else {
            text = &text[2..text.len().saturating_sub(2).max(2)];
        }
        for l in text.split('\n') {
            lines.push(l.trim_end_matches([' ', '\t', '\n', '\r']));
        }
    }
    lines.join("\n")
}

/// The characters `go build` allows in a cgo option, besides non-ASCII ones.
const SAFE_STRING: &[u8] =
    b"+-.,/0123456789=ABCDEFGHIJKLMNOPQRSTUVWXYZ_abcdefghijklmnopqrstuvwxyz:$@%~";

/// Go's `safeCgoName`, without spaces.
fn safe_cgo_name(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|c| c >= 0x80 || SAFE_STRING.contains(&c))
}

/// Gazelle's `saveCgo`: the `#cgo` lines of `text` added to `info`, up to
/// the first invalid one, which is the error.
fn save_cgo(info: &mut FileInfo, text: &str) -> Result<(), String> {
    for orig in text.split('\n') {
        let line = trim_space(orig);
        let b = line.as_bytes();
        if b.len() < 5 || &b[..4] != b"#cgo" || (b[4] != b' ' && b[4] != b'\t') {
            continue;
        }
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() == 3 && (fields[1] == "nocallback" || fields[1] == "noescape") {
            continue;
        }
        let invalid = || format!("invalid #cgo line: {orig}");
        let Some((head, argstr)) = trim_space(&line[4..]).split_once(':') else {
            return Err(invalid());
        };
        let f: Vec<&str> = head.split_whitespace().collect();
        let Some((verb, cond)) = f.split_last() else {
            return Err(invalid());
        };
        let constraint = constraint::match_auto(cond)?;
        let opts = split_quoted(argstr).map_err(|_| invalid())?;
        for opt in &opts {
            let chunks: Vec<&str> = opt.split("${SRCDIR}").collect();
            let ok = if chunks.len() < 2 {
                safe_cgo_name(opt)
            } else {
                chunks.iter().all(|c| c.is_empty() || safe_cgo_name(c))
            };
            if !ok {
                return Err(format!("malformed #cgo argument: {orig}"));
            }
        }
        match *verb {
            "CPPFLAGS" | "CFLAGS" | "CXXFLAGS" | "LDFLAGS" => info.cgo_flags.push(CgoFlags {
                verb: (*verb).to_owned(),
                opts,
                constraint,
            }),
            "FFLAGS" => return Err(format!("unsupported #cgo verb: {verb}")),
            "pkg-config" => return Err(format!("pkg-config not supported: {orig}")),
            _ => return Err(format!("invalid #cgo verb: {orig}")),
        }
    }
    Ok(())
}

/// Go's `splitQuoted`: `s` split at runs of white space, with single and
/// double quotes grouping and backslashes escaping.
pub fn split_quoted(s: &str) -> Result<Vec<String>, String> {
    let mut args = Vec::new();
    let mut arg = String::new();
    let mut escaped = false;
    let mut quoted = false;
    let mut quote: Option<char> = None;
    for c in s.chars() {
        if escaped {
            escaped = false;
        } else if c == '\\' {
            escaped = true;
            continue;
        } else if let Some(q) = quote {
            if c == q {
                quote = None;
                continue;
            }
        } else if c == '"' || c == '\'' {
            quoted = true;
            quote = Some(c);
            continue;
        } else if c.is_whitespace() {
            if quoted || !arg.is_empty() {
                quoted = false;
                args.push(std::mem::take(&mut arg));
            }
            continue;
        }
        arg.push(c);
    }
    if quoted || !arg.is_empty() {
        args.push(arg);
    }
    if quote.is_some() {
        return Err("unclosed quote".to_owned());
    }
    if escaped {
        return Err("unfinished escaping".to_owned());
    }
    Ok(args)
}

/// Gazelle's `parseGoEmbed`: the patterns of a `//go:embed` comment's
/// arguments starting at `line` and `column`, each with its position.
fn parse_go_embed(mut args: &str, line: usize, mut column: usize) -> Result<Vec<Embed>, String> {
    let mut list = Vec::new();
    let trim_bytes = |args: &mut &str, column: &mut usize, n: usize| {
        *column += args[..n].chars().count();
        *args = &args[n..];
    };
    loop {
        let trimmed = args.trim_start_matches(char::is_whitespace);
        let n = args.len() - trimmed.len();
        trim_bytes(&mut args, &mut column, n);
        if args.is_empty() {
            break;
        }
        let path_column = column;
        let invalid = |args: &str| format!("invalid quoted string in //go:embed: {args}");
        let path;
        match args.as_bytes()[0] {
            b'`' => {
                let Some(i) = args[1..].find('`') else {
                    return Err(invalid(args));
                };
                path = args[1..1 + i].to_owned();
                trim_bytes(&mut args, &mut column, i + 2);
            }
            b'"' => {
                let b = args.as_bytes();
                let mut i = 1;
                let mut found = None;
                while i < b.len() {
                    if b[i] == b'\\' {
                        i += 2;
                        continue;
                    }
                    if b[i] == b'"' {
                        let q = crate::proto::go_unquote(&b[..i + 1])
                            .ok_or_else(|| invalid(&args[..i + 1]))?;
                        found = Some((String::from_utf8_lossy(&q).into_owned(), i + 1));
                        break;
                    }
                    i += 1;
                }
                let Some((p, n)) = found else {
                    return Err(invalid(args));
                };
                path = p;
                trim_bytes(&mut args, &mut column, n);
            }
            _ => {
                let i = args
                    .char_indices()
                    .find(|(_, c)| c.is_whitespace())
                    .map_or(args.len(), |(i, _)| i);
                path = args[..i].to_owned();
                trim_bytes(&mut args, &mut column, i);
            }
        }
        if let Some(c) = args.chars().next()
            && !c.is_whitespace()
        {
            return Err(invalid(args));
        }
        list.push(Embed {
            pattern: path,
            line,
            column: path_column,
        });
    }
    Ok(list)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(src: &str) -> FileInfo {
        let full = file_info_parsing(&Source::at("a.go", src.as_bytes()), true, false).unwrap();
        let fast = file_info(&Source::at("a.go", src.as_bytes()), true).unwrap();
        assert_eq!(
            fast, full,
            "the header parse reads what the full parse reads:\n{src}"
        );
        full
    }

    #[test]
    fn the_header_ends_at_the_first_top_level_declaration() {
        assert_eq!(
            header_end(b"package a\nimport \"x\"\nfunc f() {}\n"),
            Some(21)
        );
        assert_eq!(header_end(b"package a\n\ntype T int\n"), Some(11));
        assert_eq!(
            header_end(b"package a\n/*\nfunc f\n*/\nvar(x = 1)\n"),
            Some(23)
        );
        assert_eq!(header_end(b"package a\n// x\nfunction := 1\n"), None);
        assert_eq!(
            header_end(b"package a\nimport `x\nfunc `\nconst c = 1\n"),
            Some(27)
        );
        assert_eq!(header_end(b"package a\n  func f() {}\n"), None);
        assert_eq!(header_end(b"package a\n/* unclosed\nfunc f() {}\n"), None);
    }

    #[test]
    fn the_header_parse_reads_what_the_full_parse_reads() {
        for src in [
            "package a\nimport \"x\"\nfunc f() {}\n",
            "package a\nimport (\n\t\"x\"\nfunc f() {}\n",
            "package a\nimport \"x\" \"y\"\nfunc f() {}\n",
            "package a\nvar v = 1\nimport \"x\"\n",
            "package a\n// #cgo LDFLAGS: -lm\nimport \"C\"\nimport \"y\"\ntype T C.int\n",
            "package main\nimport \"embed\"\n//go:embed x\nvar f embed.FS\nfunc main() {}\n",
            "package main\nimport \"x\"\nfunc main() { syntax error\n",
            "package a\nimport \"x\"\nfunc f() { syntax error\n",
            "package a\nimport \"x\"\n\nconst (\n\tc = `\nfunc`\n)\n",
            "// +build linux\n\npackage a\n\nimport _ \"x\"\n\nvar _ = 1\n",
            "package a; import \"x\"; func f() {}\n",
        ] {
            info(src);
        }
    }

    fn other(src: &str) -> FileInfo {
        file_info(&Source::at("a.c", src.as_bytes()), false).unwrap()
    }

    fn strs(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    fn flags(i: &FileInfo, verb: &str) -> Vec<Vec<String>> {
        i.cgo_flags
            .iter()
            .filter(|f| f.verb == verb)
            .map(|f| f.opts.clone())
            .collect()
    }

    /// Gazelle's `TestGoFileInfo` cases.
    #[test]
    fn gazelle_go_file_info_cases() {
        assert_eq!(info("package foo\n").package, "foo");
        assert_eq!(info("package foo_test\n").package, "foo_test");
        assert_eq!(
            info("package foo\n\nimport \"github.com/foo/bar\"\n").imports,
            strs(&["github.com/foo/bar"])
        );
        assert_eq!(
            info("package foo\n\nimport (\n\t\"github.com/foo/bar\"\n\tx \"github.com/local/project/y\"\n)\n").imports,
            strs(&["github.com/foo/bar", "github.com/local/project/y"])
        );
        assert_eq!(
            info("package foo\n\nimport \"fmt\"\n").imports,
            strs(&["fmt"])
        );
        let i = info("package foo\n\nimport \"C\"\n");
        assert!(i.cgo);
        assert!(i.imports.is_empty());
        let i = info("// +build linux darwin\n\n// +build !ignore\n\npackage foo\n");
        assert_eq!(
            i.constraint.unwrap().tags(),
            strs(&["linux", "darwin", "ignore"])
        );
        let i = info("package foo\n\nimport _ \"embed\"\n\n//go:embed embed.go\nvar src string\n");
        assert_eq!(i.imports, strs(&["embed"]));
        assert_eq!(
            i.embeds,
            vec![Embed {
                pattern: "embed.go".into(),
                line: 5,
                column: 2
            }]
        );
    }

    /// Gazelle's `TestGoFileInfoFailure`.
    #[test]
    fn unparseable_files_have_no_package() {
        let i = info("pakcage foo");
        assert_eq!(i.package, "");
        assert!(i.imports.is_empty());
        assert_eq!(i.constraint, None);
        assert_eq!(i.errors.len(), 1, "{:?}", i.errors);
    }

    /// Gazelle's `TestCgo` cases.
    #[test]
    fn gazelle_cgo_cases() {
        assert!(!info("package foo\n").cgo);
        let i = info(
            "package foo\n\n/*\n#cgo CFLAGS: -O0\n\t#cgo CPPFLAGS: -O1\n#cgo   CXXFLAGS:   -O2\n#cgo LDFLAGS: -O3 -O4\n*/\nimport \"C\"\n",
        );
        assert_eq!(flags(&i, "CFLAGS"), vec![strs(&["-O0"])]);
        assert_eq!(flags(&i, "CPPFLAGS"), vec![strs(&["-O1"])]);
        assert_eq!(flags(&i, "CXXFLAGS"), vec![strs(&["-O2"])]);
        assert_eq!(flags(&i, "LDFLAGS"), vec![strs(&["-O3", "-O4"])]);
        let i = info("package foo\n\n/*\n#cgo foo bar,!baz CFLAGS: -O0\n*/\nimport \"C\"\n");
        let c = i.cgo_flags[0].constraint.as_ref().unwrap();
        assert_eq!(c.tags(), strs(&["foo", "bar", "baz"]));
        assert_eq!(c.postfix(), strs(&["foo", "bar", "!baz", "&&", "||"]));
        let i = info("package foo\n\n// #cgo CFLAGS: -O0\n// #cgo CFLAGS: -O1\nimport \"C\"\n");
        assert_eq!(flags(&i, "CFLAGS"), vec![strs(&["-O0"]), strs(&["-O1"])]);
        let i = info("package foo\n\n/*\n#cgo CFLAGS: -O0\n*/\nimport (\"C\")\n");
        assert_eq!(flags(&i, "CFLAGS"), vec![strs(&["-O0"])]);
        let i = info(
            "package foo\n\n/*\n#cgo noescape my_func\n#cgo nocallback my_func\nvoid my_func(void *param);\n\n// This directive won't be parsed if we failed\n// to parse the previous directives.\n#cgo CFLAGS: -O0\n*/\nimport \"C\"\n",
        );
        assert_eq!(flags(&i, "CFLAGS"), vec![strs(&["-O0"])]);
    }

    #[test]
    fn cgo_doc_comments_follow_go_parser() {
        let i = info("package foo\n\n// #cgo CFLAGS: -O0\n\nimport \"C\"\n");
        assert!(i.cgo && i.cgo_flags.is_empty());
        let i = info("package foo\n\nimport (\n\t\"fmt\"\n\t// #cgo CFLAGS: -A\n\t\"C\"\n)\n");
        assert_eq!(flags(&i, "CFLAGS"), vec![strs(&["-A"])]);
        let i = info("package foo\n\n// #cgo CFLAGS: -D\nimport (\n\t\"fmt\"\n\t\"C\"\n)\n");
        assert!(i.cgo_flags.is_empty());
        let i = info(
            "package foo\n\n// #cgo CFLAGS: -I${SRCDIR}/x -L lib\n// #cgo CFLAGS: 'a b'\n// #cgo LDFLAGS: -x\nimport \"C\"\n",
        );
        assert_eq!(
            flags(&i, "CFLAGS"),
            vec![strs(&["-I${SRCDIR}/x", "-L", "lib"])]
        );
        assert!(flags(&i, "LDFLAGS").is_empty());
        assert_eq!(i.errors.len(), 1, "{:?}", i.errors);
        let i = info("package foo\n\n// #cgo pkg-config: x\nimport \"C\"\n");
        assert_eq!(i.errors.len(), 1);
    }

    /// Gazelle reads imports with `go/parser` in imports-only mode, which
    /// stops one token past the imports.
    #[test]
    fn only_the_header_has_to_parse() {
        let i = info("package a\n\nimport \"x\"\n\nfunc {{{ broken\n");
        assert_eq!((i.package.as_str(), i.imports.clone()), ("a", strs(&["x"])));
        assert!(i.errors.is_empty(), "{:?}", i.errors);
        let i = info("package a\n\nvar _ = [ ... ]byte(\"x\")\n");
        assert_eq!(i.package, "a");
        for bad in [
            "package a\nimport \"x\"\nimport (\n",
            "package a\nimport \"x\" \"y\"\n",
            "import \"x\"\npackage a\n",
            "package a\nimport \"\\q\"\n",
        ] {
            let i = info(bad);
            assert_eq!(i.package, "", "{bad:?}");
            assert_eq!(i.errors.len(), 1, "{bad:?}");
        }
        let i = info(
            "package main\n\nimport _ \"embed\"\n\n//go:embed a\nvar x string\n\nfunc main() {\n",
        );
        assert_eq!(i.package, "main");
        assert!(i.embeds.is_empty() && !i.main);
        assert_eq!(i.errors.len(), 1);
    }

    #[test]
    fn split_quoted_follows_go() {
        assert_eq!(
            split_quoted("a b:\"c d\" 'e''f'  \"g\\\"\"").unwrap(),
            strs(&["a", "b:c d", "ef", "g\""])
        );
        assert_eq!(split_quoted("  ").unwrap(), Vec::<String>::new());
        assert_eq!(split_quoted("''").unwrap(), strs(&[""]));
        assert!(split_quoted("'a").is_err());
        assert!(split_quoted("a\\").is_err());
    }

    #[test]
    fn main_functions_and_embeds_need_main_or_embed() {
        assert!(info("package main\n\nfunc main() {}\n").main);
        assert!(info("package main\n\nfunc (s *T) main() {}\n").main);
        assert!(
            !info(
                "package main\n\nvar x = func() { main() }\nfunc f() { var main int; _ = main }\n"
            )
            .main
        );
        assert!(!info("package lib\n\nfunc main() {}\n").main);
        assert!(!info("package main\n\nfunc main() {\n").main);
        let i = info(
            "package main\n\n//go:embed a b\n//go:embed \"c d\" `e`\nvar x string\nfunc main() {}\n",
        );
        assert_eq!(
            i.embeds
                .iter()
                .map(|e| e.pattern.as_str())
                .collect::<Vec<_>>(),
            vec!["a", "b", "c d", "e"]
        );
        assert_eq!((i.embeds[1].line, i.embeds[1].column), (3, 4));
        assert_eq!((i.embeds[3].line, i.embeds[3].column), (4, 8));
        let i = info("package main\n\n//go:embed \"a\nfunc main() {}\n");
        assert!(i.embeds.is_empty());
        assert_eq!(i.errors.len(), 1);
    }

    #[test]
    fn header_constraints_of_other_files() {
        let i = other("// +build linux\n\n#include <x.h>\n");
        assert_eq!(i.header_constraint.unwrap().postfix(), strs(&["linux"]));
        assert_eq!(i.package, "");
        assert!(i.errors.is_empty());
        let i = other("/* unterminated");
        assert!(i.header_error.is_some());
    }

    #[test]
    fn the_result_is_a_versioned_record() {
        let v = GoFile
            .run(&Source::at(
                "p.go",
                b"//go:build linux\n\npackage p\n\nimport \"x/y\"\n",
            ))
            .unwrap();
        assert_eq!(v.get("package").unwrap().as_str(), Some("p"));
        assert_eq!(v.get("imports"), Some(&Value::strings(["x/y"])));
        assert_eq!(v.get("constraint"), Some(&Value::strings(["linux"])));
        assert_eq!(GoFile.version(), 1);
    }
}
