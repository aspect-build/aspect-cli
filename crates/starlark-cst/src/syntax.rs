//! The concrete syntax tree: positions, comments and one node type per construct.
//!
//! The node set and field meanings follow buildtools' `build/syntax.go`. Every node
//! carries its [`Comments`]: whole-line comments before it, end-of-line comments
//! after it and, for statements, whole-line comments after it. Nodes keep the source
//! positions the printer needs to reproduce line breaks, and flags such as
//! `force_multi_line` that record layout choices made in the source.
//!
//! Nodes built by hand (not parsed) leave positions at their zero value, which the
//! printer treats as "not from the source".
//!
//! The tree is the union of what every set of [`Features`](crate::Features)
//! parses: type aliases, type applications and `...` only come from parsing with
//! a grammar feature, and the `)` and `:` of a [`DefStmt`] only with
//! [`Feature::DefHeaderComments`](crate::Feature::DefHeaderComments).

/// One of the two buildtools commits the references vendor, as a shorthand for
/// its [`Features`](crate::Features) (see [`Buildtools::features`]). The commits
/// differ in syntax (eaa4d125 adds annotated assignments, `type` aliases, generic
/// `def`s, `...` and type applications such as `dict[str, int]`), in where
/// comments attach (after one-line blocks, before the `)` of a `def` header, after
/// its `:`), in which nodes a walk visits (type annotations from eaa4d125 on) and
/// in how the printer pads a negative width.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Buildtools {
    /// buildtools at 2eb4fccefb52, the commit Gazelle v2 vendors.
    #[default]
    At2eb4fcc,
    /// buildtools at eaa4d125b423, the commit aspect-gazelle vendors.
    AtEaa4d125,
}

/// A position between two bytes of input.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Position {
    /// Line in the input, starting at 1 (0 for nodes not from the source).
    pub line: i32,
    /// Rune within the line, starting at 1.
    pub line_rune: i32,
    /// Byte offset in the input, starting at 0.
    pub byte: i32,
}

impl Position {
    /// Returns the position at the end of `s`, assuming `s` starts at `self`.
    pub fn advance(self, s: &str) -> Position {
        let mut p = self;
        p.byte += s.len() as i32;
        let n = s.bytes().filter(|&b| b == b'\n').count() as i32;
        let mut rest = s;
        if n > 0 {
            p.line += n;
            rest = &s[s.rfind('\n').unwrap() + 1..];
            p.line_rune = 1;
        }
        p.line_rune += rest.chars().count() as i32;
        p
    }

    /// Returns the position at the end of the bytes `s`, assuming `s` starts at
    /// `self`, counting runes as Go does: each byte that is not part of a UTF-8
    /// encoding is one rune.
    pub fn advance_bytes(self, s: &[u8]) -> Position {
        let mut p = self;
        p.byte += s.len() as i32;
        let mut rest = s;
        if let Some(i) = s.iter().rposition(|&b| b == b'\n') {
            p.line += s.iter().filter(|&&b| b == b'\n').count() as i32;
            rest = &s[i + 1..];
            p.line_rune = 1;
        }
        for chunk in rest.utf8_chunks() {
            p.line_rune += (chunk.valid().chars().count() + chunk.invalid().len()) as i32;
        }
        p
    }
}

/// A single `#` comment.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Comment {
    pub start: Position,
    /// The comment text including `#`, without the trailing newline.
    pub token: String,
}

impl Comment {
    /// A comment not from the source.
    pub fn new(token: impl Into<String>) -> Comment {
        Comment {
            start: Position::default(),
            token: token.into(),
        }
    }
}

/// The comments attached to a node: its [`CommentLists`], read and written
/// through `Deref`. Most nodes have none, so the lists are kept out of line
/// and allocated on the first write; a node without comments costs one
/// pointer. Two values compare by their lists, whether allocated or not.
#[derive(Clone, Default)]
pub struct Comments(Option<Box<CommentLists>>);

/// The lists of comments attached to a node.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CommentLists {
    /// Whole-line comments before the node.
    pub before: Vec<Comment>,
    /// End-of-line comments after the node.
    pub suffix: Vec<Comment>,
    /// Whole-line comments after the node; used by statements only.
    pub after: Vec<Comment>,
}

static NO_COMMENTS: CommentLists = CommentLists {
    before: Vec::new(),
    suffix: Vec::new(),
    after: Vec::new(),
};

impl Comments {
    /// Comments with these lists.
    pub fn new(before: Vec<Comment>, suffix: Vec<Comment>, after: Vec<Comment>) -> Comments {
        if before.is_empty() && suffix.is_empty() && after.is_empty() {
            return Comments(None);
        }
        Comments(Some(Box::new(CommentLists {
            before,
            suffix,
            after,
        })))
    }

    /// Reports whether there are no comments at all.
    pub fn is_empty(&self) -> bool {
        self.before.is_empty() && self.suffix.is_empty() && self.after.is_empty()
    }
}

impl std::ops::Deref for Comments {
    type Target = CommentLists;

    fn deref(&self) -> &CommentLists {
        self.0.as_deref().unwrap_or(&NO_COMMENTS)
    }
}

impl std::ops::DerefMut for Comments {
    fn deref_mut(&mut self) -> &mut CommentLists {
        self.0.get_or_insert_with(Box::default)
    }
}

impl PartialEq for Comments {
    fn eq(&self, other: &Comments) -> bool {
        **self == **other
    }
}

impl Eq for Comments {}

impl std::fmt::Debug for Comments {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        (**self).fmt(f)
    }
}

/// A whole Starlark file.
#[derive(Clone, Debug, Default)]
pub struct File {
    /// The name the file was parsed under, used in error messages and by rewrites
    /// that depend on the package directory.
    pub path: String,
    /// `before` holds stray end-of-line comments the parser could not attach, `after`
    /// holds whole-line comments after the last statement.
    pub comments: Comments,
    pub stmts: Vec<Expr>,
}

impl File {
    /// The span of the file's statements.
    pub fn span(&self) -> (Position, Position) {
        if self.stmts.is_empty() {
            let p = Position {
                line: 1,
                line_rune: 1,
                byte: 0,
            };
            return (p, p);
        }
        (Position::default(), stmts_end(&self.stmts))
    }
}

/// The end of the last statement in `stmts`.
pub(crate) fn stmts_end(stmts: &[Expr]) -> Position {
    stmts.last().map(|s| s.span().1).unwrap_or_default()
}

/// The closing bracket of a bracketed construct; a place to hang the comments that
/// come after the last element.
#[derive(Clone, Debug, Default)]
pub struct End {
    pub comments: Comments,
    pub pos: Position,
}

impl End {
    pub fn span(&self) -> (Position, Position) {
        (self.pos, self.pos.advance(")"))
    }
}

/// A block of whole-line comments that belongs to no statement, held in `after`.
#[derive(Clone, Debug, Default)]
pub struct CommentBlock {
    pub comments: Comments,
    pub start: Position,
}

#[derive(Clone, Debug, Default)]
pub struct Ident {
    pub comments: Comments,
    pub name_pos: Position,
    pub name: String,
}

impl Ident {
    pub fn span(&self) -> (Position, Position) {
        (self.name_pos, self.name_pos.advance(&self.name))
    }

    /// The identifier as a string literal with the same comments and positions, as a
    /// `load` argument prints.
    pub fn as_string(&self) -> StringExpr {
        let (_, end) = self.span();
        StringExpr {
            comments: self.comments.clone(),
            start: self.name_pos,
            value: self.name.clone().into_bytes(),
            triple_quote: false,
            end,
            token: String::new(),
        }
    }
}

/// An identifier with a type annotation: `x: int`, as a parameter or, with
/// [`Feature::TypeAnnotations`](crate::Feature::TypeAnnotations), as a statement or
/// the left side of an assignment.
#[derive(Clone, Debug)]
pub struct TypedIdent {
    pub comments: Comments,
    pub ident: Ident,
    pub type_: Expr,
}

/// A type application: a type name followed by type arguments, `dict[str, int]`.
#[derive(Clone, Debug)]
pub struct TypeAppExpr {
    pub comments: Comments,
    /// An [`Expr::Ident`] or [`Expr::Dot`].
    pub type_: Expr,
    /// Position of `[`.
    pub args_start: Position,
    pub args: Vec<Expr>,
    pub end: End,
    /// Print the arguments on one line.
    pub force_compact: bool,
    /// Print one argument per line.
    pub force_multi_line: bool,
}

/// The `...` of a type argument.
#[derive(Clone, Debug, Default)]
pub struct EllipsisExpr {
    pub comments: Comments,
    pub pos: Position,
}

/// A type alias: `type Name = T` or `type Name[T, U] = dict[T, U]`, only at the top
/// level of a file.
#[derive(Clone, Debug)]
pub struct TypeAliasStmt {
    pub comments: Comments,
    /// Position of the `type` soft keyword.
    pub type_pos: Position,
    /// An [`Expr::Ident`].
    pub name: Expr,
    /// The type parameters: an [`Expr::List`] of at least one [`Expr::Ident`].
    pub type_params: Option<Expr>,
    /// Position of `=`.
    pub equal_pos: Position,
    pub type_: Expr,
    /// Break the line after `=`.
    pub line_break: bool,
}

/// `pass`, `break` or `continue`.
#[derive(Clone, Debug, Default)]
pub struct BranchStmt {
    pub comments: Comments,
    pub token: String,
    pub token_pos: Position,
}

/// A number literal, kept as written.
#[derive(Clone, Debug, Default)]
pub struct LiteralExpr {
    pub comments: Comments,
    pub start: Position,
    pub token: String,
}

/// A string literal.
#[derive(Clone, Debug, Default)]
pub struct StringExpr {
    pub comments: Comments,
    pub start: Position,
    /// The decoded value: bytes, which an escape such as `\377` can make
    /// other than UTF-8.
    pub value: Vec<u8>,
    pub triple_quote: bool,
    pub end: Position,
    /// The literal as written; the printer keeps it when it still quotes `value`.
    pub token: String,
}

/// A call: `x(list)`.
#[derive(Clone, Debug)]
pub struct CallExpr {
    pub comments: Comments,
    pub x: Expr,
    pub list_start: Position,
    pub list: Vec<Expr>,
    pub end: End,
    /// Print the arguments on one line.
    pub force_compact: bool,
    /// Print one argument per line.
    pub force_multi_line: bool,
}

/// A field selector: `x.name`.
#[derive(Clone, Debug)]
pub struct DotExpr {
    pub comments: Comments,
    pub x: Expr,
    pub dot: Position,
    pub name_pos: Position,
    pub name: String,
}

/// A list or dict comprehension: `[body for ... if ...]` or `{k: v for ...}`.
#[derive(Clone, Debug)]
pub struct Comprehension {
    pub comments: Comments,
    /// Curly braces (a dict comprehension) rather than square brackets.
    pub curly: bool,
    pub lbrack: Position,
    pub body: Expr,
    /// [`ForClause`] and [`IfClause`] nodes.
    pub clauses: Vec<Expr>,
    pub force_multi_line: bool,
    pub end: End,
}

/// `for vars in x` inside a comprehension.
#[derive(Clone, Debug)]
pub struct ForClause {
    pub comments: Comments,
    pub for_pos: Position,
    pub vars: Expr,
    pub in_pos: Position,
    pub x: Expr,
}

/// `if cond` inside a comprehension.
#[derive(Clone, Debug)]
pub struct IfClause {
    pub comments: Comments,
    pub if_pos: Position,
    pub cond: Expr,
}

/// A dict entry: `key: value`.
#[derive(Clone, Debug)]
pub struct KeyValueExpr {
    pub comments: Comments,
    pub key: Expr,
    pub colon: Position,
    pub value: Expr,
}

/// A dict literal. Every element of `list` is an [`Expr::KeyValue`].
#[derive(Clone, Debug, Default)]
pub struct DictExpr {
    pub comments: Comments,
    pub start: Position,
    pub list: Vec<Expr>,
    pub end: End,
    pub force_multi_line: bool,
}

/// A list literal.
#[derive(Clone, Debug, Default)]
pub struct ListExpr {
    pub comments: Comments,
    pub start: Position,
    pub list: Vec<Expr>,
    pub end: End,
    pub force_multi_line: bool,
}

/// A set literal: `{a, b}`.
#[derive(Clone, Debug, Default)]
pub struct SetExpr {
    pub comments: Comments,
    pub start: Position,
    pub list: Vec<Expr>,
    pub end: End,
    pub force_multi_line: bool,
}

/// A tuple, bracketed or not (`a, b = x`).
#[derive(Clone, Debug, Default)]
pub struct TupleExpr {
    pub comments: Comments,
    pub no_brackets: bool,
    pub start: Position,
    pub list: Vec<Expr>,
    pub end: End,
    pub force_compact: bool,
    pub force_multi_line: bool,
}

/// A unary expression; `x` is absent for the bare `*` parameter.
#[derive(Clone, Debug, Default)]
pub struct UnaryExpr {
    pub comments: Comments,
    pub op_start: Position,
    pub op: String,
    pub x: Option<Expr>,
}

#[derive(Clone, Debug)]
pub struct BinaryExpr {
    pub comments: Comments,
    pub x: Expr,
    pub op_start: Position,
    pub op: String,
    /// Break the line after the operator.
    pub line_break: bool,
    pub y: Expr,
}

/// An assignment or augmented assignment, also used for keyword arguments.
#[derive(Clone, Debug)]
pub struct AssignExpr {
    pub comments: Comments,
    pub lhs: Expr,
    pub op_pos: Position,
    pub op: String,
    /// Break the line after the operator.
    pub line_break: bool,
    pub rhs: Expr,
}

/// A parenthesized expression: `(x)`.
#[derive(Clone, Debug)]
pub struct ParenExpr {
    pub comments: Comments,
    pub start: Position,
    pub x: Expr,
    pub end: End,
    pub force_multi_line: bool,
}

/// `x[from:to]` or `x[from:to:step]`.
#[derive(Clone, Debug)]
pub struct SliceExpr {
    pub comments: Comments,
    pub x: Expr,
    pub slice_start: Position,
    pub from: Option<Expr>,
    pub first_colon: Position,
    pub to: Option<Expr>,
    /// Zero unless the slice has a second colon.
    pub second_colon: Position,
    pub step: Option<Expr>,
    pub end: Position,
}

/// `x[y]`.
#[derive(Clone, Debug)]
pub struct IndexExpr {
    pub comments: Comments,
    pub x: Expr,
    pub index_start: Position,
    pub y: Expr,
    pub end: Position,
}

/// `lambda params: body`; `body` has exactly one element.
#[derive(Clone, Debug, Default)]
pub struct LambdaExpr {
    pub comments: Comments,
    pub start_pos: Position,
    pub params: Vec<Expr>,
    pub body: Vec<Expr>,
}

/// `then if test else else_`.
#[derive(Clone, Debug)]
pub struct ConditionalExpr {
    pub comments: Comments,
    pub then: Expr,
    pub if_start: Position,
    pub test: Expr,
    pub else_start: Position,
    pub else_: Expr,
}

/// A name in a `load`: a symbol of the loaded module or the name it binds. As in
/// buildtools, the name is bytes: a symbol comes from a string literal, whose
/// escapes can make it other than UTF-8.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LoadSymbol {
    pub comments: Comments,
    pub name_pos: Position,
    pub name: Vec<u8>,
}

impl LoadSymbol {
    /// A symbol not from the source.
    pub fn new(name: impl Into<Vec<u8>>) -> LoadSymbol {
        LoadSymbol {
            name: name.into(),
            ..LoadSymbol::default()
        }
    }

    pub fn span(&self) -> (Position, Position) {
        (self.name_pos, self.name_pos.advance_bytes(&self.name))
    }

    /// The name, if it is UTF-8.
    pub fn as_str(&self) -> Option<&str> {
        std::str::from_utf8(&self.name).ok()
    }

    /// The symbol as a string literal with the same comments and positions, as a
    /// `load` argument prints.
    pub fn as_string(&self) -> StringExpr {
        let (_, end) = self.span();
        StringExpr {
            comments: self.comments.clone(),
            start: self.name_pos,
            value: self.name.clone(),
            triple_quote: false,
            end,
            token: String::new(),
        }
    }
}

/// `load(module, "x", y = "z")`. `from[i]` is the name in the loaded module and
/// `to[i]` the name it binds here; both exist for every argument.
#[derive(Clone, Debug, Default)]
pub struct LoadStmt {
    pub comments: Comments,
    pub load: Position,
    pub module: StringExpr,
    pub from: Vec<LoadSymbol>,
    pub to: Vec<LoadSymbol>,
    pub rparen: End,
    pub force_compact: bool,
}

/// `def name[type_params](params) -> type_: body`.
#[derive(Clone, Debug, Default)]
pub struct DefStmt {
    pub comments: Comments,
    /// Position of `def`.
    pub start_pos: Position,
    pub params: Vec<Expr>,
    pub body: Vec<Expr>,
    pub name: String,
    /// Position of the `:` ending the header.
    pub colon_pos: Position,
    pub force_compact: bool,
    pub force_multi_line: bool,
    /// The return type annotation.
    pub type_: Option<Expr>,
    /// The type parameters of a generic function: an [`Expr::List`] of at least one
    /// [`Expr::Ident`].
    pub type_params: Option<Expr>,
    /// The `)` closing the parameters, with the comments before it. Set by parsing
    /// with [`Feature::DefHeaderComments`](crate::Feature::DefHeaderComments); the
    /// printer then keeps `)` on the line of the last parameter unless comments
    /// come before it.
    pub params_end: Option<End>,
    /// The `:` ending the header, with its end-of-line comments. Set by parsing
    /// with [`Feature::DefHeaderComments`](crate::Feature::DefHeaderComments),
    /// where comments after `:` attach to it.
    pub colon: Option<End>,
}

/// `return` with an optional result.
#[derive(Clone, Debug, Default)]
pub struct ReturnStmt {
    pub comments: Comments,
    pub return_pos: Position,
    pub result: Option<Expr>,
}

/// `for vars in x: body`.
#[derive(Clone, Debug)]
pub struct ForStmt {
    pub comments: Comments,
    pub for_pos: Position,
    pub vars: Expr,
    pub x: Expr,
    pub body: Vec<Expr>,
}

/// `if cond: true_body else: false_body`. An `elif` is an [`IfStmt`] that is the only
/// statement of `false_body`.
#[derive(Clone, Debug)]
pub struct IfStmt {
    pub comments: Comments,
    pub if_pos: Position,
    pub cond: Expr,
    pub true_body: Vec<Expr>,
    /// Position of `else` or `elif`, and the comments attached to it.
    pub else_pos: End,
    pub false_body: Vec<Expr>,
}

/// A statement or expression.
#[derive(Clone, Debug)]
pub enum Expr {
    CommentBlock(Box<CommentBlock>),
    Ident(Box<Ident>),
    TypedIdent(Box<TypedIdent>),
    Branch(Box<BranchStmt>),
    Literal(Box<LiteralExpr>),
    String(Box<StringExpr>),
    Call(Box<CallExpr>),
    Dot(Box<DotExpr>),
    Comprehension(Box<Comprehension>),
    ForClause(Box<ForClause>),
    IfClause(Box<IfClause>),
    KeyValue(Box<KeyValueExpr>),
    Dict(Box<DictExpr>),
    List(Box<ListExpr>),
    Set(Box<SetExpr>),
    Tuple(Box<TupleExpr>),
    Unary(Box<UnaryExpr>),
    Binary(Box<BinaryExpr>),
    Assign(Box<AssignExpr>),
    Paren(Box<ParenExpr>),
    Slice(Box<SliceExpr>),
    Index(Box<IndexExpr>),
    Lambda(Box<LambdaExpr>),
    Conditional(Box<ConditionalExpr>),
    Load(Box<LoadStmt>),
    Def(Box<DefStmt>),
    Return(Box<ReturnStmt>),
    For(Box<ForStmt>),
    If(Box<IfStmt>),
    TypeApp(Box<TypeAppExpr>),
    Ellipsis(Box<EllipsisExpr>),
    TypeAlias(Box<TypeAliasStmt>),
}

macro_rules! each_variant {
    ($self:expr, $x:ident => $body:expr) => {
        match $self {
            Expr::CommentBlock($x) => $body,
            Expr::Ident($x) => $body,
            Expr::TypedIdent($x) => $body,
            Expr::Branch($x) => $body,
            Expr::Literal($x) => $body,
            Expr::String($x) => $body,
            Expr::Call($x) => $body,
            Expr::Dot($x) => $body,
            Expr::Comprehension($x) => $body,
            Expr::ForClause($x) => $body,
            Expr::IfClause($x) => $body,
            Expr::KeyValue($x) => $body,
            Expr::Dict($x) => $body,
            Expr::List($x) => $body,
            Expr::Set($x) => $body,
            Expr::Tuple($x) => $body,
            Expr::Unary($x) => $body,
            Expr::Binary($x) => $body,
            Expr::Assign($x) => $body,
            Expr::Paren($x) => $body,
            Expr::Slice($x) => $body,
            Expr::Index($x) => $body,
            Expr::Lambda($x) => $body,
            Expr::Conditional($x) => $body,
            Expr::Load($x) => $body,
            Expr::Def($x) => $body,
            Expr::Return($x) => $body,
            Expr::For($x) => $body,
            Expr::If($x) => $body,
            Expr::TypeApp($x) => $body,
            Expr::Ellipsis($x) => $body,
            Expr::TypeAlias($x) => $body,
        }
    };
}

impl Expr {
    /// The comments attached to the node.
    pub fn comments(&self) -> &Comments {
        each_variant!(self, x => &x.comments)
    }

    /// The comments attached to the node, for editing.
    pub fn comments_mut(&mut self) -> &mut Comments {
        each_variant!(self, x => &mut x.comments)
    }

    /// The start and end positions of the node, excluding its comments.
    pub fn span(&self) -> (Position, Position) {
        match self {
            Expr::CommentBlock(x) => (x.start, x.start),
            Expr::Ident(x) => x.span(),
            Expr::TypedIdent(x) => (x.ident.span().0, x.type_.span().1),
            Expr::Branch(x) => (x.token_pos, x.token_pos.advance(&x.token)),
            Expr::Literal(x) => (x.start, x.start.advance(&x.token)),
            Expr::String(x) => (x.start, x.end),
            Expr::Call(x) => (x.x.span().0, x.end.pos.advance(")")),
            Expr::Dot(x) => (x.x.span().0, x.name_pos.advance(&x.name)),
            Expr::Comprehension(x) => (x.lbrack, x.end.pos.advance("]")),
            Expr::ForClause(x) => (x.for_pos, x.x.span().1),
            Expr::IfClause(x) => (x.if_pos, x.cond.span().1),
            Expr::KeyValue(x) => (x.key.span().0, x.value.span().1),
            Expr::Dict(x) => (x.start, x.end.pos.advance("}")),
            Expr::List(x) => (x.start, x.end.pos.advance("]")),
            Expr::Set(x) => (x.start, x.end.pos.advance("}")),
            Expr::Tuple(x) => {
                if !x.no_brackets {
                    (x.start, x.end.pos.advance(")"))
                } else {
                    (
                        x.list.first().map(|e| e.span().0).unwrap_or_default(),
                        x.list.last().map(|e| e.span().1).unwrap_or_default(),
                    )
                }
            }
            Expr::Unary(x) => match &x.x {
                None => (x.op_start, x.op_start),
                Some(e) => (x.op_start, e.span().1),
            },
            Expr::Binary(x) => (x.x.span().0, x.y.span().1),
            Expr::Assign(x) => (x.lhs.span().0, x.rhs.span().1),
            Expr::Paren(x) => (x.start, x.end.pos.advance(")")),
            Expr::Slice(x) => (x.x.span().0, x.end.advance("]")),
            Expr::Index(x) => (x.x.span().0, x.end.advance("]")),
            Expr::Lambda(x) => (x.start_pos, stmts_end(&x.body)),
            Expr::Conditional(x) => (x.then.span().0, x.else_.span().1),
            Expr::Load(x) => (x.load, x.rparen.pos.advance(")")),
            Expr::Def(x) => (x.start_pos, stmts_end(&x.body)),
            Expr::Return(x) => match &x.result {
                None => (x.return_pos, x.return_pos.advance("return")),
                Some(r) => (x.return_pos, r.span().1),
            },
            Expr::For(x) => (x.for_pos, stmts_end(&x.body)),
            Expr::If(x) => {
                let body = if x.false_body.is_empty() {
                    &x.true_body
                } else {
                    &x.false_body
                };
                (x.if_pos, stmts_end(body))
            }
            Expr::TypeApp(x) => (x.type_.span().0, x.end.pos.advance("]")),
            Expr::Ellipsis(x) => (x.pos, x.pos.advance("...")),
            Expr::TypeAlias(x) => (x.type_pos, x.type_.span().1),
        }
    }

    /// The name of the node's variant, such as `Call` or `List`.
    pub fn kind_name(&self) -> &'static str {
        match self {
            Expr::CommentBlock(_) => "CommentBlock",
            Expr::Ident(_) => "Ident",
            Expr::TypedIdent(_) => "TypedIdent",
            Expr::Branch(_) => "Branch",
            Expr::Literal(_) => "Literal",
            Expr::String(_) => "String",
            Expr::Call(_) => "Call",
            Expr::Dot(_) => "Dot",
            Expr::Comprehension(_) => "Comprehension",
            Expr::ForClause(_) => "ForClause",
            Expr::IfClause(_) => "IfClause",
            Expr::KeyValue(_) => "KeyValue",
            Expr::Dict(_) => "Dict",
            Expr::List(_) => "List",
            Expr::Set(_) => "Set",
            Expr::Tuple(_) => "Tuple",
            Expr::Unary(_) => "Unary",
            Expr::Binary(_) => "Binary",
            Expr::Assign(_) => "Assign",
            Expr::Paren(_) => "Paren",
            Expr::Slice(_) => "Slice",
            Expr::Index(_) => "Index",
            Expr::Lambda(_) => "Lambda",
            Expr::Conditional(_) => "Conditional",
            Expr::Load(_) => "Load",
            Expr::Def(_) => "Def",
            Expr::Return(_) => "Return",
            Expr::For(_) => "For",
            Expr::If(_) => "If",
            Expr::TypeApp(_) => "TypeApp",
            Expr::Ellipsis(_) => "Ellipsis",
            Expr::TypeAlias(_) => "TypeAlias",
        }
    }

    /// The identifier's name, if the node is an identifier.
    pub fn as_ident(&self) -> Option<&str> {
        match self {
            Expr::Ident(x) => Some(&x.name),
            _ => None,
        }
    }

    /// The string's value, if the node is a string literal whose value is UTF-8.
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Expr::String(x) => std::str::from_utf8(&x.value).ok(),
            _ => None,
        }
    }
}

impl DefStmt {
    /// The span of the header `def f(...):`.
    pub fn header_span(&self) -> (Position, Position) {
        (self.start_pos, self.colon_pos)
    }
}
