//! The parser: buildtools' goyacc grammar (`build/parse.y`) run from its own LALR
//! tables, with the grammar actions and the comment assignment of `build/lex.go`.
//!
//! The driver in [`parse`] is goyacc's generated driver, step for step, so every
//! shift/reduce decision (and therefore every tree) matches buildtools. Each
//! reduction runs the action of its rule number in [`reduce`]. As in goyacc, a rule
//! without an action passes its first symbol's value through unchanged.
//!
//! Comments reach the tree in two ways. Comments alone on a top-level line are
//! tokens, and the statement actions attach them: to the next statement as
//! `before`, to the previous one as `after`, or as a [`CommentBlock`] statement of
//! their own. All other comments are collected by the lexer and attached after
//! parsing by [`assign_comments`]: a line comment to the first node (in preorder)
//! that starts after it, an end-of-line comment to the last node (in postorder)
//! that ends before it.

use crate::lex::{Lexer, Token};
use crate::syntax::*;
use crate::tables::*;

/// A syntax error, with the position where the parser gave up.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParseError {
    pub message: String,
    pub filename: String,
    pub pos: Position,
}

impl std::fmt::Display for ParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let filename = if self.filename.is_empty() {
            "<stdin>"
        } else {
            &self.filename
        };
        write!(
            f,
            "{}:{}:{}: {}",
            filename, self.pos.line, self.pos.line_rune, self.message
        )
    }
}

impl std::error::Error for ParseError {}

/// Parses a Starlark file. `filename` is recorded as [`File::path`] and used in
/// error messages.
pub fn parse(filename: &str, data: &str) -> Result<File, ParseError> {
    let mut lexer = Lexer::new(filename, data);
    let stmts = run(&mut lexer)?;
    let mut file = File {
        path: filename.to_string(),
        comments: Comments::default(),
        stmts,
    };
    let line = std::mem::take(&mut lexer.line_comments);
    let suffix = std::mem::take(&mut lexer.suffix_comments);
    assign_comments(&mut file, line, suffix);
    Ok(file)
}

/// The semantic value of a grammar symbol: goyacc's `yySymType`.
#[derive(Default)]
struct Val {
    tok: String,
    str_val: Vec<u8>,
    pos: Position,
    triple: bool,
    expr: Option<Expr>,
    exprs: Vec<Expr>,
    kv: Option<Expr>,
    kvs: Vec<Expr>,
    string: Option<StringExpr>,
    ifstmt: Option<IfStmt>,
    loadarg: Option<(Ident, Ident)>,
    loadargs: Vec<(Ident, Ident)>,
    def_header: Option<DefStmt>,
    /// Position of the trailing comma of a list, or zero.
    comma: Position,
    /// Whether the last element of `exprs` is the statement that whole-line
    /// comments attach to (goyacc's `lastStmt`, which is always that element or nil).
    last_stmt: bool,
}

impl Val {
    fn from_token(t: Token) -> Val {
        Val {
            tok: t.tok,
            str_val: t.str_val,
            pos: t.pos,
            triple: t.triple,
            ..Val::default()
        }
    }

    fn expr(&mut self) -> Expr {
        self.expr.take().expect("grammar symbol has an expression")
    }
}

struct Sym {
    state: i32,
    val: Val,
}

/// Translates a lexer token code to the grammar's internal token number.
fn translate(c: i32) -> i32 {
    let t = if c <= 0 {
        TOK1[0] as i32
    } else if (c as usize) < TOK1.len() {
        TOK1[c as usize] as i32
    } else if c >= PRIVATE && ((c - PRIVATE) as usize) < TOK2.len() {
        TOK2[(c - PRIVATE) as usize] as i32
    } else {
        0
    };
    if t == 0 { TOK2[1] as i32 } else { t }
}

/// Runs goyacc's driver over the token stream and returns the file's statements.
fn run(lexer: &mut Lexer) -> Result<Vec<Expr>, ParseError> {
    let mut stack: Vec<Sym> = Vec::with_capacity(64);
    let mut state: i32 = 0;
    let mut val = Val::default();
    let mut lookahead: Option<Token> = None;
    let mut token: i32 = -1;

    loop {
        stack.push(Sym {
            state,
            val: std::mem::take(&mut val),
        });

        let n = PACT[state as usize] as i32;
        if n > FLAG {
            if lookahead.is_none() {
                let t = lexer.lex()?;
                token = translate(t.kind);
                lookahead = Some(t);
            }
            let n = n + token;
            if (0..LAST).contains(&n) {
                let next = ACT[n as usize] as i32;
                if CHK[next as usize] as i32 == token {
                    val = Val::from_token(lookahead.take().unwrap());
                    token = -1;
                    state = next;
                    continue;
                }
            }
        }

        let mut rule = DEF[state as usize] as i32;
        if rule == -2 {
            if lookahead.is_none() {
                let t = lexer.lex()?;
                token = translate(t.kind);
                lookahead = Some(t);
            }
            let mut xi = 0;
            while !(EXCA[xi] == -1 && EXCA[xi + 1] as i32 == state) {
                xi += 2;
            }
            xi += 2;
            loop {
                let e = EXCA[xi] as i32;
                if e < 0 || e == token {
                    break;
                }
                xi += 2;
            }
            rule = EXCA[xi + 1] as i32;
            if rule < 0 {
                return Ok(Vec::new());
            }
        }
        if rule == 0 {
            let mut msg = "syntax error".to_string();
            if !lexer.last_token.is_empty() {
                msg += " near ";
                msg += &lexer.last_token;
            }
            let pos = lookahead.as_ref().map(|t| t.pos).unwrap_or_default();
            return Err(lexer.error(msg, pos));
        }

        let len = R2[rule as usize] as usize;
        let mut args: Vec<Val> = stack.drain(stack.len() - len..).map(|s| s.val).collect();
        let lhs = R1[rule as usize] as i32;
        let g = PGO[lhs as usize] as i32;
        let j = g + stack.last().unwrap().state + 1;
        state = if j >= LAST {
            ACT[g as usize] as i32
        } else {
            let s = ACT[j as usize] as i32;
            if CHK[s as usize] as i32 != -lhs {
                ACT[g as usize] as i32
            } else {
                s
            }
        };
        if rule == 1 {
            return Ok(std::mem::take(&mut args[0].exprs));
        }
        val = reduce(rule, &mut args).map_err(|msg| {
            lexer.error(msg, lookahead.as_ref().map(|t| t.pos).unwrap_or_default())
        })?;
    }
}

fn unary(pos: Position, op: &str, x: Option<Expr>) -> Expr {
    Expr::Unary(Box::new(UnaryExpr {
        comments: Comments::default(),
        op_start: pos,
        op: op.to_string(),
        x,
    }))
}

/// Builds an assignment for the assignment operators and a binary expression for
/// everything else, breaking the line after the operator if the source did.
fn binary(x: Expr, pos: Position, op: &str, y: Expr) -> Expr {
    let line_break = x.span().1.line < y.span().0.line;
    match op {
        "=" | "+=" | "-=" | "*=" | "/=" | "//=" | "%=" | "&=" | "|=" | "^=" | "<<=" | ">>=" => {
            Expr::Assign(Box::new(AssignExpr {
                comments: Comments::default(),
                lhs: x,
                op_pos: pos,
                op: op.to_string(),
                line_break,
                rhs: y,
            }))
        }
        _ => Expr::Binary(Box::new(BinaryExpr {
            comments: Comments::default(),
            x,
            op_start: pos,
            op: op.to_string(),
            line_break,
            y,
        })),
    }
}

fn into_ident(x: Expr) -> Result<Ident, String> {
    match x {
        Expr::Ident(i) => Ok(*i),
        _ => Err("internal error: expected an identifier".to_string()),
    }
}

fn typed(x: Expr, y: Expr) -> Result<Expr, String> {
    Ok(Expr::TypedIdent(Box::new(TypedIdent {
        comments: Comments::default(),
        ident: into_ident(x)?,
        type_: y,
    })))
}

/// Reports whether an expression may appear in the compact form of a sequence: a
/// literal, a literal or identifier under a unary operator, or an empty sequence.
fn is_simple_expression(x: &Expr) -> bool {
    match x {
        Expr::Literal(_) | Expr::String(_) | Expr::Ident(_) => true,
        Expr::Unary(u) => matches!(u.x, Some(Expr::Literal(_)) | Some(Expr::Ident(_))),
        Expr::List(l) => l.list.is_empty(),
        Expr::Tuple(t) => t.list.is_empty(),
        Expr::Dict(d) => d.list.is_empty(),
        Expr::Set(s) => s.list.is_empty(),
        _ => false,
    }
}

/// Whether a call or tuple is written compactly: at least two simple elements, the
/// first on the line of the opening bracket and each next one starting on the line
/// where the previous one ended, the closing bracket included. These properties
/// survive reformatting, which keeps the formatter idempotent.
pub(crate) fn force_compact(start: Position, list: &[Expr], end: Position) -> bool {
    if list.len() <= 1 {
        return false;
    }
    let mut line = start.line;
    for x in list {
        let (s, e) = x.span();
        if s.line != line {
            return false;
        }
        line = e.line;
        if !is_simple_expression(x) {
            return false;
        }
    }
    end.line == line
}

/// Whether an empty or one-element sequence is written across lines.
pub(crate) fn force_multi_line(start: Position, list: &[Expr], end: Position) -> bool {
    if list.len() > 1 {
        return false;
    }
    if list.is_empty() {
        return start.line != end.line;
    }
    let (es, ee) = list[0].span();
    start.line != es.line || end.line != ee.line
}

/// Whether a comprehension has a line break anywhere between its brackets, body
/// and clauses.
fn force_multi_line_comprehension(
    start: Position,
    body: &Expr,
    clauses: &[Expr],
    end: Position,
) -> bool {
    let (bs, be) = body.span();
    if start.line != bs.line {
        return true;
    }
    let mut prev = be;
    for c in clauses {
        let (cs, ce) = c.span();
        if prev.line != cs.line {
            return true;
        }
        prev = ce;
    }
    prev.line != end.line
}

/// The last body of a block statement: the body of a `def` or `for`, the last
/// branch of an `if`/`elif`/`else` chain.
fn last_body(stmt: &mut Expr) -> Option<&mut Vec<Expr>> {
    match stmt {
        Expr::Def(d) => Some(&mut d.body),
        Expr::For(f) => Some(&mut f.body),
        Expr::If(i) => {
            if i.false_body.is_empty() {
                Some(&mut i.true_body)
            } else if i.false_body.len() == 1 && matches!(i.false_body[0], Expr::If(_)) {
                last_body(&mut i.false_body[0])
            } else {
                Some(&mut i.false_body)
            }
        }
        _ => None,
    }
}

/// Moves the trailing comments of a block out of it, starting at the first comment
/// line indented less than the block, and returns them as [`CommentBlock`]
/// statements. They come from the `after` comments of the block's last statement
/// or from comment-block statements that follow it.
fn extract_trailing_comments(stmt: &mut Expr) -> Vec<Expr> {
    let mut comments = Vec::new();
    let Some(body) = last_body(stmt) else {
        return comments;
    };
    if body.is_empty() {
        return comments;
    }
    let indentation = body[0].span().0.line_rune;
    let Some(last_non_comment) = body
        .iter()
        .rposition(|s| !matches!(s, Expr::CommentBlock(_)))
    else {
        return comments;
    };
    let mut i = last_non_comment;
    while i < body.len() {
        if let Some(cb) = extract_dedented_comment(&mut body[i], indentation) {
            comments.push(cb);
            comments.extend(body.drain(i + 1..));
            if i > last_non_comment && body[i].comments().after.is_empty() {
                body.truncate(i);
            }
        }
        i += 1;
    }
    comments
}

/// Splits off the first `after` comment of `stmt` indented less than `indentation`,
/// with every comment after it, as a new [`CommentBlock`].
fn extract_dedented_comment(stmt: &mut Expr, indentation: i32) -> Option<Expr> {
    let after = &mut stmt.comments_mut().after;
    let i = after
        .iter()
        .position(|c| c.start.line_rune > 0 && c.start.line_rune < indentation)?;
    let rest = after.split_off(i);
    Some(Expr::CommentBlock(Box::new(CommentBlock {
        start: rest[0].start,
        comments: Comments {
            after: rest,
            ..Comments::default()
        },
    })))
}

/// Builds a bracket-less tuple from `a, b`, extending `x` if it already is one.
fn extend_tuple(x: Expr, y: Expr) -> Expr {
    match x {
        Expr::Tuple(mut t) if t.no_brackets => {
            t.list.push(y);
            Expr::Tuple(t)
        }
        x => Expr::Tuple(Box::new(TupleExpr {
            no_brackets: true,
            list: vec![x, y],
            force_compact: true,
            ..TupleExpr::default()
        })),
    }
}

/// Descends an `if`/`elif` chain to its last `if`.
fn chain_tail(inner: &mut IfStmt) -> &mut IfStmt {
    if inner.false_body.len() == 1 && matches!(inner.false_body[0], Expr::If(_)) {
        match &mut inner.false_body[0] {
            Expr::If(next) => chain_tail(next),
            _ => unreachable!(),
        }
    } else {
        inner
    }
}

fn new_comment_block(start: Position) -> Expr {
    Expr::CommentBlock(Box::new(CommentBlock {
        comments: Comments::default(),
        start,
    }))
}

/// Adds a top-level comment line to `list`: as an `after` comment of its last
/// statement if that one is still open, else in a new [`CommentBlock`].
fn push_line_comment(list: &mut Vec<Expr>, last: &mut bool, pos: Position, tok: String) {
    if !*last {
        list.push(new_comment_block(pos));
        *last = true;
    }
    list.last_mut().unwrap().comments_mut().after.push(Comment {
        start: pos,
        token: tok,
    });
}

/// Runs the action of grammar rule `rule` (numbered as in goyacc's output) on the
/// values of its right-hand side and returns the value of its left-hand side.
fn reduce(rule: i32, d: &mut [Val]) -> Result<Val, String> {
    let mut v = Val::default();
    match rule {
        // suite: '\n' comments _INDENT stmts _UNINDENT
        2 => {
            let mut statements = std::mem::take(&mut d[3].exprs);
            if !d[1].exprs.is_empty() {
                let mut cms = std::mem::take(&mut d[1].exprs);
                let last_line = match cms.last() {
                    Some(Expr::CommentBlock(cb)) => cb.comments.after.last().map(|c| c.start.line),
                    _ => None,
                }
                .ok_or("internal error: comments without a comment block")?;
                let first = statements
                    .first_mut()
                    .ok_or("internal error: empty block")?;
                if first.span().0.line - last_line == 1
                    && let Some(Expr::CommentBlock(cb)) = cms.pop()
                {
                    first.comments_mut().before = cb.comments.after;
                }
                cms.extend(statements);
                statements = cms;
            }
            v.exprs = statements;
            v.last_stmt = d[3].last_stmt;
        }
        // suite: simple_stmt linebreaks_opt
        3 => {
            v.exprs = std::mem::take(&mut d[0].exprs);
            v.last_stmt = d[0].last_stmt;
        }
        // comments: / stmts:
        6 | 9 => {}
        // comments: comments _COMMENT '\n' / stmts: stmts _COMMENT '\n'
        7 | 12 => {
            v.exprs = std::mem::take(&mut d[0].exprs);
            v.last_stmt = d[0].last_stmt;
            let tok = std::mem::take(&mut d[1].tok);
            push_line_comment(&mut v.exprs, &mut v.last_stmt, d[1].pos, tok);
        }
        // comments: comments '\n' / stmts: stmts '\n'
        8 | 11 => {
            v.exprs = std::mem::take(&mut d[0].exprs);
        }
        // stmts: stmts stmt
        10 => {
            let mut list = std::mem::take(&mut d[0].exprs);
            let mut new = std::mem::take(&mut d[1].exprs);
            let first = new.first_mut().ok_or("internal error: empty statement")?;
            if d[0].last_stmt {
                match list.last() {
                    Some(Expr::CommentBlock(_)) => {
                        if let Some(Expr::CommentBlock(cb)) = list.pop() {
                            first.comments_mut().before = cb.comments.after;
                        }
                    }
                    Some(_) => {
                        let after =
                            std::mem::take(&mut list.last_mut().unwrap().comments_mut().after);
                        first.comments_mut().before = after;
                    }
                    None => {}
                }
            }
            list.extend(new);
            v.exprs = list;
            v.last_stmt = d[1].last_stmt;
        }
        // stmt: simple_stmt
        13 => {
            v.exprs = std::mem::take(&mut d[0].exprs);
            v.last_stmt = true;
        }
        // stmt: block_stmt
        14 => {
            let mut stmt = d[0].expr();
            let cbs = extract_trailing_comments(&mut stmt);
            v.exprs = vec![stmt];
            v.last_stmt = true;
            if !cbs.is_empty() {
                v.exprs.extend(cbs);
                v.last_stmt = d[0].last_stmt;
            }
        }
        // def_header: _DEF _IDENT '(' parameters_type_opt ')'
        15 => {
            let params = std::mem::take(&mut d[3].exprs);
            v.def_header = Some(DefStmt {
                start_pos: d[0].pos,
                force_compact: force_compact(d[2].pos, &params, d[4].pos),
                force_multi_line: force_multi_line(d[2].pos, &params, d[4].pos),
                params,
                name: std::mem::take(&mut d[1].tok),
                ..DefStmt::default()
            });
        }
        // def_header_type_opt: def_header _ARROW test
        17 => {
            let mut def = d[0].def_header.take().unwrap();
            def.type_ = Some(d[2].expr());
            v.def_header = Some(def);
        }
        // block_stmt: def_header_type_opt ':' suite
        18 => {
            let mut def = d[0].def_header.take().unwrap();
            def.body = std::mem::take(&mut d[2].exprs);
            def.colon_pos = d[1].pos;
            v.expr = Some(Expr::Def(Box::new(def)));
            v.last_stmt = d[2].last_stmt;
        }
        // block_stmt: _FOR loop_vars _IN expr ':' suite
        19 => {
            v.expr = Some(Expr::For(Box::new(ForStmt {
                comments: Comments::default(),
                for_pos: d[0].pos,
                vars: d[1].expr(),
                x: d[3].expr(),
                body: std::mem::take(&mut d[5].exprs),
            })));
            v.last_stmt = d[5].last_stmt;
        }
        // block_stmt: if_else_block
        20 => {
            v.expr = Some(Expr::If(Box::new(d[0].ifstmt.take().unwrap())));
            v.last_stmt = d[0].last_stmt;
        }
        // if_chain: _IF expr ':' suite
        21 => {
            v.ifstmt = Some(IfStmt {
                comments: Comments::default(),
                if_pos: d[0].pos,
                cond: d[1].expr(),
                true_body: std::mem::take(&mut d[3].exprs),
                else_pos: End::default(),
                false_body: Vec::new(),
            });
            v.last_stmt = d[3].last_stmt;
        }
        // if_chain: if_chain elif expr ':' suite
        22 => {
            let mut chain = d[0].ifstmt.take().unwrap();
            let inner = chain_tail(&mut chain);
            inner.else_pos = End {
                comments: Comments::default(),
                pos: d[1].pos,
            };
            inner.false_body = vec![Expr::If(Box::new(IfStmt {
                comments: Comments::default(),
                if_pos: d[1].pos,
                cond: d[2].expr(),
                true_body: std::mem::take(&mut d[4].exprs),
                else_pos: End::default(),
                false_body: Vec::new(),
            }))];
            v.ifstmt = Some(chain);
            v.last_stmt = d[4].last_stmt;
        }
        // if_else_block: if_chain _ELSE ':' suite
        24 => {
            let mut chain = d[0].ifstmt.take().unwrap();
            let inner = chain_tail(&mut chain);
            inner.else_pos = End {
                comments: Comments::default(),
                pos: d[1].pos,
            };
            inner.false_body = std::mem::take(&mut d[3].exprs);
            v.ifstmt = Some(chain);
            v.last_stmt = d[3].last_stmt;
        }
        // simple_stmt: small_stmt small_stmts_continuation semi_opt '\n'
        27 => {
            let mut list = vec![d[0].expr()];
            list.append(&mut d[1].exprs);
            v.exprs = list;
            v.last_stmt = true;
        }
        // small_stmts_continuation:
        28 => {}
        // small_stmts_continuation: small_stmts_continuation ';' small_stmt
        29 => {
            v.exprs = std::mem::take(&mut d[0].exprs);
            v.exprs.push(d[2].expr());
        }
        // small_stmt: _RETURN expr / _RETURN
        31 | 32 => {
            let result = if rule == 31 { Some(d[1].expr()) } else { None };
            v.expr = Some(Expr::Return(Box::new(ReturnStmt {
                comments: Comments::default(),
                return_pos: d[0].pos,
                result,
            })));
        }
        // small_stmt: expr '=' expr / expr _AUGM expr; argument: ident '=' test;
        // parameter: ident '=' test; and the binary operators of test.
        33 | 34 | 60 | 76 | 95..=107 | 109..=115 => {
            let x = d[0].expr();
            let y = d[2].expr();
            v.expr = Some(binary(x, d[1].pos, &d[1].tok, y));
        }
        // small_stmt: _PASS / _BREAK / _CONTINUE
        35..=37 => {
            v.expr = Some(Expr::Branch(Box::new(BranchStmt {
                comments: Comments::default(),
                token: std::mem::take(&mut d[0].tok),
                token_pos: d[0].pos,
            })));
        }
        // primary_expr: string
        42 => {
            v.expr = Some(Expr::String(Box::new(d[0].string.take().unwrap())));
        }
        // primary_expr: primary_expr '.' _IDENT
        43 => {
            v.expr = Some(Expr::Dot(Box::new(DotExpr {
                comments: Comments::default(),
                x: d[0].expr(),
                dot: d[1].pos,
                name_pos: d[2].pos,
                name: std::mem::take(&mut d[2].tok),
            })));
        }
        // primary_expr: _LOAD '(' commas_opt string commas load_arguments commas_opt ')'
        44 => {
            let (from, to) = std::mem::take(&mut d[5].loadargs).into_iter().unzip();
            v.expr = Some(Expr::Load(Box::new(LoadStmt {
                comments: Comments::default(),
                load: d[0].pos,
                module: d[3].string.take().unwrap(),
                from,
                to,
                rparen: End {
                    comments: Comments::default(),
                    pos: d[7].pos,
                },
                force_compact: d[1].pos.line == d[7].pos.line,
            })));
        }
        // primary_expr: primary_expr '(' arguments_opt ')'
        45 => {
            let list = std::mem::take(&mut d[2].exprs);
            v.expr = Some(Expr::Call(Box::new(CallExpr {
                comments: Comments::default(),
                x: d[0].expr(),
                list_start: d[1].pos,
                force_compact: force_compact(d[1].pos, &list, d[3].pos),
                force_multi_line: force_multi_line(d[1].pos, &list, d[3].pos),
                list,
                end: End {
                    comments: Comments::default(),
                    pos: d[3].pos,
                },
            })));
        }
        // primary_expr: primary_expr '[' expr ']'
        46 => {
            v.expr = Some(Expr::Index(Box::new(IndexExpr {
                comments: Comments::default(),
                x: d[0].expr(),
                index_start: d[1].pos,
                y: d[2].expr(),
                end: d[3].pos,
            })));
        }
        // primary_expr: primary_expr '[' expr_opt ':' test_opt ']'
        // primary_expr: primary_expr '[' expr_opt ':' test_opt ':' test_opt ']'
        47 | 48 => {
            let (second_colon, step, end) = if rule == 48 {
                (d[5].pos, d[6].expr.take(), d[7].pos)
            } else {
                (Position::default(), None, d[5].pos)
            };
            v.expr = Some(Expr::Slice(Box::new(SliceExpr {
                comments: Comments::default(),
                x: d[0].expr(),
                slice_start: d[1].pos,
                from: d[2].expr.take(),
                first_colon: d[3].pos,
                to: d[4].expr.take(),
                second_colon,
                step,
                end,
            })));
        }
        // primary_expr: '[' tests_opt ']'
        49 => {
            let list = std::mem::take(&mut d[1].exprs);
            v.expr = Some(Expr::List(Box::new(ListExpr {
                comments: Comments::default(),
                start: d[0].pos,
                force_multi_line: force_multi_line(d[0].pos, &list, d[2].pos),
                list,
                end: End {
                    comments: Comments::default(),
                    pos: d[2].pos,
                },
            })));
        }
        // primary_expr: '[' test for_clauses_with_if_clauses_opt ']'
        // primary_expr: '{' keyvalue for_clauses_with_if_clauses_opt '}'
        50 | 51 => {
            let body = if rule == 50 {
                d[1].expr()
            } else {
                d[1].kv.take().unwrap()
            };
            let clauses = std::mem::take(&mut d[2].exprs);
            v.expr = Some(Expr::Comprehension(Box::new(Comprehension {
                comments: Comments::default(),
                curly: rule == 51,
                lbrack: d[0].pos,
                force_multi_line: force_multi_line_comprehension(
                    d[0].pos, &body, &clauses, d[3].pos,
                ),
                body,
                clauses,
                end: End {
                    comments: Comments::default(),
                    pos: d[3].pos,
                },
            })));
        }
        // primary_expr: '{' keyvalues '}'
        52 => {
            let list = std::mem::take(&mut d[1].kvs);
            v.expr = Some(Expr::Dict(Box::new(DictExpr {
                comments: Comments::default(),
                start: d[0].pos,
                force_multi_line: force_multi_line(d[0].pos, &list, d[2].pos),
                list,
                end: End {
                    comments: Comments::default(),
                    pos: d[2].pos,
                },
            })));
        }
        // primary_expr: '{' tests comma_opt '}'
        53 => {
            let list = std::mem::take(&mut d[1].exprs);
            v.expr = Some(Expr::Set(Box::new(SetExpr {
                comments: Comments::default(),
                start: d[0].pos,
                force_multi_line: force_multi_line(d[0].pos, &list, d[3].pos),
                list,
                end: End {
                    comments: Comments::default(),
                    pos: d[3].pos,
                },
            })));
        }
        // primary_expr: '(' tests_opt ')'
        54 => {
            let mut list = std::mem::take(&mut d[1].exprs);
            let (start, end_pos) = (d[0].pos, d[2].pos);
            let end = End {
                comments: Comments::default(),
                pos: end_pos,
            };
            if list.len() == 1 && d[1].comma.line == 0 {
                let fml = force_multi_line(start, &list, end_pos);
                v.expr = Some(Expr::Paren(Box::new(ParenExpr {
                    comments: Comments::default(),
                    start,
                    x: list.pop().unwrap(),
                    end,
                    force_multi_line: fml,
                })));
            } else {
                v.expr = Some(Expr::Tuple(Box::new(TupleExpr {
                    comments: Comments::default(),
                    no_brackets: false,
                    start,
                    force_compact: force_compact(start, &list, end_pos),
                    force_multi_line: force_multi_line(start, &list, end_pos),
                    list,
                    end,
                })));
            }
        }
        // arguments_opt: / parameters_opt: / parameters_type_opt:
        55 | 67 | 69 => {}
        // arguments_opt: arguments commas_opt / parameters_opt: parameters comma_opt /
        // parameters_type_opt: parameters_type comma_opt
        56 | 68 | 70 => {
            v.exprs = std::mem::take(&mut d[0].exprs);
        }
        // arguments: commas_opt argument
        57 => {
            v.exprs = vec![d[1].expr()];
        }
        // arguments: arguments commas argument; parameters: parameters ',' parameter;
        // parameters_type: parameters_type ',' parameter_type; tests: tests commas test
        58 | 72 | 74 | 119 => {
            v.exprs = std::mem::take(&mut d[0].exprs);
            v.exprs.push(d[2].expr());
        }
        // argument: '*' test / _STAR_STAR test; parameter: '*' ident / _STAR_STAR ident;
        // test: _NOT test / '-' test / '+' test / '~' test
        61 | 62 | 77 | 79 | 91..=94 => {
            let x = d[1].expr();
            v.expr = Some(unary(d[0].pos, &d[0].tok, Some(x)));
        }
        // load_arguments: load_argument
        63 => {
            v.loadargs = vec![d[0].loadarg.take().unwrap()];
        }
        // load_arguments: load_arguments ',' load_argument
        64 => {
            v.loadargs = std::mem::take(&mut d[0].loadargs);
            v.loadargs.push(d[2].loadarg.take().unwrap());
        }
        // load_argument: string / ident '=' string
        65 | 66 => {
            let s = if rule == 65 {
                d[0].string.take().unwrap()
            } else {
                d[2].string.take().unwrap()
            };
            let mut start = s.start.advance("'");
            if s.triple_quote {
                start = start.advance("''");
            }
            let from = Ident {
                comments: Comments::default(),
                name_pos: start,
                // Identifier names are text: bytes of the literal that are not
                // UTF-8 become U+FFFD, where buildtools keeps them.
                name: String::from_utf8_lossy(&s.value).into_owned(),
            };
            let to = if rule == 65 {
                from.clone()
            } else {
                into_ident(d[0].expr())?
            };
            v.loadarg = Some((from, to));
        }
        // parameters: parameter; parameters_type: parameter_type; tests: test;
        // for_clause_with_if_clauses_opt: for_clause
        71 | 73 | 118 | 145 => {
            v.exprs = vec![d[0].expr()];
        }
        // parameter: '*'
        78 => {
            v.expr = Some(unary(d[0].pos, &d[0].tok, None));
        }
        // parameter_type: ident ':' test
        81 => {
            let x = d[0].expr();
            v.expr = Some(typed(x, d[2].expr())?);
        }
        // parameter_type: ident ':' test '=' test
        82 => {
            let x = d[0].expr();
            let t = typed(x, d[2].expr())?;
            let y = d[4].expr();
            v.expr = Some(binary(t, d[3].pos, &d[3].tok, y));
        }
        // parameter_type: '*' ident ':' test / _STAR_STAR ident ':' test
        83 | 84 => {
            let x = d[1].expr();
            let t = typed(x, d[3].expr())?;
            v.expr = Some(unary(d[0].pos, &d[0].tok, Some(t)));
        }
        // expr: expr ',' test; loop_vars: loop_vars ',' primary_expr
        86 | 137 => {
            let x = d[0].expr();
            v.expr = Some(extend_tuple(x, d[2].expr()));
        }
        // expr_opt: / test_opt:
        87 | 120 => {}
        // test: _LAMBDA parameters_opt ':' expr
        90 => {
            v.expr = Some(Expr::Lambda(Box::new(LambdaExpr {
                comments: Comments::default(),
                start_pos: d[0].pos,
                params: std::mem::take(&mut d[1].exprs),
                body: vec![d[3].expr()],
            })));
        }
        // test: test _NOT _IN test
        108 => {
            let x = d[0].expr();
            v.expr = Some(binary(x, d[1].pos, "not in", d[3].expr()));
        }
        // test: test _IS test
        116 => {
            let x = d[0].expr();
            v.expr = Some(match d[2].expr() {
                Expr::Unary(u) if u.op == "not" => {
                    let y = u.x.ok_or("internal error: empty not")?;
                    binary(x, d[1].pos, "is not", y)
                }
                y => binary(x, d[1].pos, &d[1].tok, y),
            });
        }
        // test: test _IF test _ELSE test
        117 => {
            v.expr = Some(Expr::Conditional(Box::new(ConditionalExpr {
                comments: Comments::default(),
                then: d[0].expr(),
                if_start: d[1].pos,
                test: d[2].expr(),
                else_start: d[3].pos,
                else_: d[4].expr(),
            })));
        }
        // tests_opt:
        122 => {}
        // tests_opt: tests commas_opt
        123 => {
            v.exprs = std::mem::take(&mut d[0].exprs);
            v.comma = d[1].pos;
        }
        // comma_opt: / commas_opt:
        124 | 128 => {}
        // commas: commas ','
        127 => {
            v.pos = d[0].pos;
        }
        // keyvalue: test ':' test
        130 => {
            v.kv = Some(Expr::KeyValue(Box::new(KeyValueExpr {
                comments: Comments::default(),
                key: d[0].expr(),
                colon: d[1].pos,
                value: d[2].expr(),
            })));
        }
        // keyvalues_no_comma: keyvalue
        131 => {
            v.kvs = vec![d[0].kv.take().unwrap()];
        }
        // keyvalues_no_comma: keyvalues_no_comma commas keyvalue
        132 => {
            v.kvs = std::mem::take(&mut d[0].kvs);
            v.kvs.push(d[2].kv.take().unwrap());
        }
        // keyvalues:
        133 => {}
        // keyvalues: keyvalues_no_comma / keyvalues_no_comma commas
        134 | 135 => {
            v.kvs = std::mem::take(&mut d[0].kvs);
        }
        // string: _STRING
        138 => {
            v.string = Some(StringExpr {
                comments: Comments::default(),
                start: d[0].pos,
                value: std::mem::take(&mut d[0].str_val),
                triple_quote: d[0].triple,
                end: d[0].pos.advance(&d[0].tok),
                token: std::mem::take(&mut d[0].tok),
            });
        }
        // ident: _IDENT
        139 => {
            v.expr = Some(Expr::Ident(Box::new(Ident {
                comments: Comments::default(),
                name_pos: d[0].pos,
                name: std::mem::take(&mut d[0].tok),
            })));
        }
        // number: _INT '.' _INT / _INT '.' / '.' _INT / _INT
        140..=143 => {
            let token = match rule {
                140 => format!("{}.{}", d[0].tok, d[2].tok),
                141 => format!("{}.", d[0].tok),
                142 => format!(".{}", d[1].tok),
                _ => std::mem::take(&mut d[0].tok),
            };
            v.expr = Some(Expr::Literal(Box::new(LiteralExpr {
                comments: Comments::default(),
                start: d[0].pos,
                token,
            })));
        }
        // for_clause: _FOR loop_vars _IN test
        144 => {
            v.expr = Some(Expr::ForClause(Box::new(ForClause {
                comments: Comments::default(),
                for_pos: d[0].pos,
                vars: d[1].expr(),
                in_pos: d[2].pos,
                x: d[3].expr(),
            })));
        }
        // for_clause_with_if_clauses_opt: for_clause_with_if_clauses_opt _IF test
        146 => {
            v.exprs = std::mem::take(&mut d[0].exprs);
            let cond = d[2].expr();
            v.exprs.push(Expr::IfClause(Box::new(IfClause {
                comments: Comments::default(),
                if_pos: d[1].pos,
                cond,
            })));
        }
        // for_clauses_with_if_clauses_opt: for_clause_with_if_clauses_opt
        147 => {
            v.exprs = std::mem::take(&mut d[0].exprs);
        }
        // for_clauses_with_if_clauses_opt: for_clauses_with_if_clauses_opt for_clause_with_if_clauses_opt
        148 => {
            v.exprs = std::mem::take(&mut d[0].exprs);
            v.exprs.append(&mut d[1].exprs);
        }
        // Rules without an action pass their first symbol's value through.
        _ => {
            if let Some(first) = d.first_mut() {
                v = std::mem::take(first);
            }
        }
    }
    Ok(v)
}

/// One node in comment-assignment order: where it starts and ends, and whether
/// end-of-line comments may attach to it.
struct OrderEntry {
    start: i32,
    end: i32,
    takes_suffix: bool,
}

/// A visitor over the nodes comments can attach to, in buildtools' `order`.
trait OrderVisitor {
    fn pre(&mut self, start: Position, comments: &mut Comments);
    fn post(&mut self, end: Position, takes_suffix: bool, comments: &mut Comments);
}

fn order_end(e: &mut End, v: &mut dyn OrderVisitor) {
    let (s, t) = e.span();
    v.pre(s, &mut e.comments);
    v.post(t, true, &mut e.comments);
}

fn order_ident(i: &mut Ident, v: &mut dyn OrderVisitor) {
    let (s, t) = i.span();
    v.pre(s, &mut i.comments);
    v.post(t, true, &mut i.comments);
}

fn order_string(x: &mut StringExpr, v: &mut dyn OrderVisitor) {
    v.pre(x.start, &mut x.comments);
    v.post(x.end, true, &mut x.comments);
}

fn order_opt(x: &mut Option<Expr>, v: &mut dyn OrderVisitor) {
    if let Some(x) = x {
        order(x, v);
    }
}

fn order_list(list: &mut [Expr], v: &mut dyn OrderVisitor) {
    for x in list {
        order(x, v);
    }
}

/// Visits `x` and the nodes under it that comments attach to, in the order of
/// buildtools' `input.order`.
fn order(x: &mut Expr, v: &mut dyn OrderVisitor) {
    let (start, end) = x.span();
    let takes_suffix = !matches!(
        x,
        Expr::Def(_) | Expr::If(_) | Expr::For(_) | Expr::CommentBlock(_)
    );
    v.pre(start, x.comments_mut());
    match x {
        Expr::CommentBlock(_)
        | Expr::Literal(_)
        | Expr::String(_)
        | Expr::Ident(_)
        | Expr::Branch(_) => {}
        Expr::Call(c) => {
            order(&mut c.x, v);
            order_list(&mut c.list, v);
            order_end(&mut c.end, v);
        }
        Expr::Load(l) => {
            order_string(&mut l.module, v);
            for i in 0..l.from.len() {
                order_ident(&mut l.to[i], v);
                order_ident(&mut l.from[i], v);
            }
            order_end(&mut l.rparen, v);
        }
        Expr::TypedIdent(t) => order(&mut t.type_, v),
        Expr::Dot(d) => order(&mut d.x, v),
        Expr::List(l) => {
            order_list(&mut l.list, v);
            order_end(&mut l.end, v);
        }
        Expr::Comprehension(c) => {
            order(&mut c.body, v);
            order_list(&mut c.clauses, v);
            order_end(&mut c.end, v);
        }
        Expr::Set(s) => {
            order_list(&mut s.list, v);
            order_end(&mut s.end, v);
        }
        Expr::ForClause(f) => {
            order(&mut f.vars, v);
            order(&mut f.x, v);
        }
        Expr::IfClause(i) => order(&mut i.cond, v),
        Expr::KeyValue(kv) => {
            order(&mut kv.key, v);
            order(&mut kv.value, v);
        }
        Expr::Dict(d) => {
            order_list(&mut d.list, v);
            order_end(&mut d.end, v);
        }
        Expr::Tuple(t) => {
            order_list(&mut t.list, v);
            if !t.no_brackets {
                order_end(&mut t.end, v);
            }
        }
        Expr::Unary(u) => order_opt(&mut u.x, v),
        Expr::Binary(b) => {
            order(&mut b.x, v);
            order(&mut b.y, v);
        }
        Expr::Assign(a) => {
            order(&mut a.lhs, v);
            order(&mut a.rhs, v);
        }
        Expr::Conditional(c) => {
            order(&mut c.then, v);
            order(&mut c.test, v);
            order(&mut c.else_, v);
        }
        Expr::Paren(p) => {
            order(&mut p.x, v);
            order_end(&mut p.end, v);
        }
        Expr::Slice(s) => {
            order(&mut s.x, v);
            order_opt(&mut s.from, v);
            order_opt(&mut s.to, v);
            order_opt(&mut s.step, v);
        }
        Expr::Index(i) => {
            order(&mut i.x, v);
            order(&mut i.y, v);
        }
        Expr::Lambda(l) => {
            order_list(&mut l.params, v);
            order_list(&mut l.body, v);
        }
        Expr::Return(r) => order_opt(&mut r.result, v),
        Expr::Def(d) => {
            order_list(&mut d.params, v);
            order_list(&mut d.body, v);
        }
        Expr::For(f) => {
            order(&mut f.vars, v);
            order(&mut f.x, v);
            order_list(&mut f.body, v);
        }
        Expr::If(i) => {
            order(&mut i.cond, v);
            order_list(&mut i.true_body, v);
            if !i.false_body.is_empty() {
                order_end(&mut i.else_pos, v);
            }
            order_list(&mut i.false_body, v);
        }
    }
    v.post(end, takes_suffix, x.comments_mut());
}

fn order_file(f: &mut File, v: &mut dyn OrderVisitor) {
    let (start, end) = f.span();
    v.pre(start, &mut f.comments);
    order_list(&mut f.stmts, v);
    v.post(end, false, &mut f.comments);
}

/// Records the order and spans of the nodes.
#[derive(Default)]
struct Collect {
    pre: Vec<OrderEntry>,
    post: Vec<OrderEntry>,
}

impl OrderVisitor for Collect {
    fn pre(&mut self, start: Position, _: &mut Comments) {
        self.pre.push(OrderEntry {
            start: start.byte,
            end: 0,
            takes_suffix: false,
        });
    }
    fn post(&mut self, end: Position, takes_suffix: bool, _: &mut Comments) {
        self.post.push(OrderEntry {
            start: 0,
            end: end.byte,
            takes_suffix,
        });
    }
}

/// Installs the comments computed for each node.
struct Install {
    before: Vec<Vec<Comment>>,
    suffix: Vec<Vec<Comment>>,
    pre_index: usize,
    post_index: usize,
    /// Stray suffix comments, which go to the file's `before`.
    leftover_suffix: Vec<Comment>,
}

impl OrderVisitor for Install {
    fn pre(&mut self, _: Position, comments: &mut Comments) {
        if self.pre_index == 0 {
            comments.before.append(&mut self.leftover_suffix);
        }
        comments.before.append(&mut self.before[self.pre_index]);
        comments.before.sort_by_key(|c| c.start.byte);
        self.pre_index += 1;
    }
    fn post(&mut self, _: Position, _: bool, comments: &mut Comments) {
        comments.suffix.append(&mut self.suffix[self.post_index]);
        comments.suffix.reverse();
        self.post_index += 1;
    }
}

/// Attaches the comments the lexer set aside: each line comment to the first node
/// in preorder starting at or after it, each end-of-line comment to the last node
/// in postorder ending at or before it (never to a block statement). Leftover line
/// comments go to the end of the file, leftover end-of-line comments to its start.
fn assign_comments(file: &mut File, line: Vec<Comment>, mut suffix: Vec<Comment>) {
    let mut collect = Collect::default();
    order_file(file, &mut collect);

    let mut suffix_for: Vec<Vec<Comment>> = vec![Vec::new(); collect.post.len()];
    for (i, x) in collect.post.iter().enumerate().rev() {
        if !x.takes_suffix {
            continue;
        }
        while let Some(c) = suffix.last() {
            if x.end <= c.start.byte {
                suffix_for[i].push(suffix.pop().unwrap());
            } else {
                break;
            }
        }
    }

    let mut before_for: Vec<Vec<Comment>> = vec![Vec::new(); collect.pre.len()];
    let mut line = line.into_iter().peekable();
    for (i, x) in collect.pre.iter().enumerate() {
        while let Some(c) = line.peek() {
            if x.start >= c.start.byte {
                before_for[i].push(line.next().unwrap());
            } else {
                break;
            }
        }
    }
    let remaining_line: Vec<Comment> = line.collect();

    let mut install = Install {
        before: before_for,
        suffix: suffix_for,
        pre_index: 0,
        post_index: 0,
        leftover_suffix: suffix,
    };
    order_file(file, &mut install);
    file.comments.after.extend(remaining_line);
}
