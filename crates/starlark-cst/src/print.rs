//! The printer, a port of buildtools' `build/print.go`.
//!
//! Output depends on the tree and on [`PrintOptions`]: the layout [`Style`], the
//! [`Features`] to print with, and optional [`PrintRules`] of a dialect (which
//! adjacent statements stay together, and which calls print compactly). The
//! printer adds parentheses where the tree's structure needs them, keeps line
//! breaks the source made where buildtools keeps them, and places every comment.
//!
//! The printing features are [`Feature::ClampNegativePadding`],
//! [`Feature::DefHeaderComments`] (a `def`'s `)` stays on the line of the last
//! parameter only when no comments come before it, and its `:` prints its
//! end-of-line comments), [`Feature::FinalParamComments`] and
//! [`Feature::FlushCommentsBeforeDedent`]. Print a tree with the features it was
//! parsed with: the nodes only some grammars parse (type aliases, type
//! applications, `...`, generic `def`s) print the same with any features.

use crate::features::{Feature, Features};
use crate::quote::{is_correct_escaping, quote, unquote};
use crate::syntax::*;
use crate::trace;

const NESTED_INDENTATION: i32 = 4;
const LIST_INDENTATION: i32 = 4;
const DEF_INDENTATION: i32 = 8;

/// The two layouts buildtools' printer has.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Style {
    /// BUILD-file layout: top-level statements are separated by blank lines, and a
    /// sequence with more than one element prints one element per line unless the
    /// source wrote it compactly.
    Declarative,
    /// `.bzl` layout: sequences and statement spacing follow the source's line breaks.
    Default,
}

/// A dialect's rules for the printer.
pub trait PrintRules {
    /// Decides that two adjacent statements print without a blank line between
    /// them. Consulted for adjacent statements that neither have comments between
    /// them nor are `load` statements, before the style's own spacing rules.
    fn keep_together(&self, s1: &Expr, s2: &Expr) -> bool;

    /// Overrides whether a call prints compactly: `Some(compact)` replaces the
    /// call's own `force_compact`.
    fn call_compact(&self, call: &CallExpr) -> Option<bool>;
}

/// How to print a file.
#[derive(Clone, Copy)]
pub struct PrintOptions<'a> {
    pub style: Style,
    /// The features to print with (a [`Buildtools`] commit converts to its own).
    pub features: Features,
    pub rules: Option<&'a dyn PrintRules>,
}

impl PrintOptions<'_> {
    /// Printing in `style` as buildtools 2eb4fccefb52, with no dialect rules.
    pub fn new(style: Style) -> PrintOptions<'static> {
        PrintOptions {
            style,
            features: Features::NONE,
            rules: None,
        }
    }
}

/// Prints a file.
pub fn print_file(f: &File, opts: &PrintOptions) -> String {
    let mut p = Printer::new(opts);
    p.file(f);
    p.finish()
}

/// Prints one expression or statement.
pub fn print_expr(x: &Expr, opts: &PrintOptions) -> String {
    let mut p = Printer::new(opts);
    p.expr(x, PREC_LOW);
    p.finish()
}

const PREC_LOW: i32 = 0;
const PREC_ASSIGN: i32 = 1;
const PREC_COLON: i32 = 2;
const PREC_IF_ELSE: i32 = 3;
const PREC_OR: i32 = 4;
const PREC_AND: i32 = 5;
const PREC_CMP: i32 = 6;
const PREC_BITWISE_OR: i32 = 7;
const PREC_BITWISE_XOR: i32 = 8;
const PREC_BITWISE_AND: i32 = 9;
const PREC_BITWISE_SHIFT: i32 = 10;
const PREC_ADD: i32 = 11;
const PREC_MULTIPLY: i32 = 12;
const PREC_UNARY: i32 = 13;
const PREC_SUFFIX: i32 = 14;

/// The precedence of a binary operator; operators outside the table (`is`,
/// `is not`) get the lowest.
fn op_prec(op: &str) -> i32 {
    match op {
        "or" => PREC_OR,
        "and" => PREC_AND,
        "in" | "not in" | "<" | ">" | "==" | "!=" | "<=" | ">=" => PREC_CMP,
        "+" | "-" => PREC_ADD,
        "*" | "/" | "//" | "%" => PREC_MULTIPLY,
        "|" => PREC_BITWISE_OR,
        "&" => PREC_BITWISE_AND,
        "^" => PREC_BITWISE_XOR,
        "<<" | ">>" => PREC_BITWISE_SHIFT,
        _ => PREC_LOW,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SeqMode {
    Call,
    List,
    Tuple,
    Paren,
    Dict,
    Seq,
    Def,
    Load,
    TypeApp,
    TypeParams,
}

struct Printer<'a> {
    opts: &'a PrintOptions<'a>,
    out: Vec<u8>,
    /// Pending end-of-line comments.
    comment: Vec<Comment>,
    margin: i32,
    /// Nesting inside brackets.
    depth: i32,
    /// Nesting of `def`, `if` and `for` blocks.
    level: i32,
    needs_new_line: bool,
}

fn is_load(x: &Expr) -> bool {
    matches!(x, Expr::Load(_))
}

fn is_comment_block(x: &Expr) -> bool {
    matches!(x, Expr::CommentBlock(_))
}

fn is_function_definition(x: &Expr) -> bool {
    matches!(x, Expr::Def(_))
}

/// Reports whether two positions are on different lines; a zero position (a node
/// not from the source) is on no line.
fn is_different_lines(p1: Position, p2: Position) -> bool {
    if p1.line == 0 || p2.line == 0 {
        return false;
    }
    p1.line != p2.line
}

impl<'a> Printer<'a> {
    fn new(opts: &'a PrintOptions<'a>) -> Printer<'a> {
        Printer {
            opts,
            out: Vec::new(),
            comment: Vec::new(),
            margin: 0,
            depth: 0,
            level: 0,
            needs_new_line: false,
        }
    }

    fn finish(self) -> String {
        String::from_utf8(self.out).expect("printer output is UTF-8")
    }

    fn print(&mut self, s: &str) {
        self.out.extend_from_slice(s.as_bytes());
    }

    fn spaces(&mut self, n: i32) {
        // Without the feature a negative width pads just the same, as Go's `%*s` does.
        let n = if self.opts.features.has(Feature::ClampNegativePadding) {
            n.max(0) as u32
        } else {
            n.unsigned_abs()
        };
        for _ in 0..n {
            self.out.push(b' ');
        }
    }

    /// The column of the end of the output, in bytes.
    fn indent(&self) -> i32 {
        self.out.iter().rev().take_while(|&&b| b != b'\n').count() as i32
    }

    /// Ends the line, flushing pending end-of-line comments.
    fn newline(&mut self) {
        self.needs_new_line = false;
        self.flush_comments();
        self.trim();
        self.print("\n");
        self.spaces(self.margin);
    }

    /// Prints the pending end-of-line comments: the first at the end of the line,
    /// any others on lines of their own at the margin.
    fn flush_comments(&mut self) {
        if self.comment.is_empty() {
            return;
        }
        self.print("  ");
        let comments = std::mem::take(&mut self.comment);
        for (i, com) in comments.iter().enumerate() {
            if i > 0 {
                self.trim();
                self.print("\n");
                self.spaces(self.margin);
            }
            self.print(com.token.trim());
        }
    }

    /// Postpones a newline to the next [`Printer::newline_if_needed`], so blocks that
    /// end together print one newline.
    fn soft_newline(&mut self) {
        self.needs_new_line = true;
    }

    fn newline_if_needed(&mut self) {
        if self.needs_new_line {
            self.newline();
        }
    }

    /// Breaks the line, with a `\` continuation outside brackets.
    fn breakline(&mut self) {
        if self.depth == 0 {
            self.print(" \\\n");
            self.spaces(self.margin);
            return;
        }
        self.newline();
    }

    fn trim(&mut self) {
        while self.out.last() == Some(&b' ') {
            self.out.pop();
        }
    }

    fn file(&mut self, f: &File) {
        for com in &f.comments.before {
            self.print(com.token.trim());
            self.newline();
        }
        self.statements(&f.stmts);
        for com in &f.comments.after {
            self.print(com.token.trim());
            self.newline();
        }
        self.newline_if_needed();
    }

    fn nested_statements(&mut self, stmts: &[Expr]) {
        self.margin += NESTED_INDENTATION;
        self.level += 1;
        self.newline();
        self.statements(stmts);
        self.margin -= NESTED_INDENTATION;
        self.level -= 1;
    }

    fn statements(&mut self, stmts: &[Expr]) {
        for (i, stmt) in stmts.iter().enumerate() {
            self.expr(stmt, PREC_LOW);
            if !is_comment_block(stmt) {
                self.soft_newline();
            }
            for com in &stmt.comments().after {
                self.newline_if_needed();
                self.print(com.token.trim());
                self.soft_newline();
            }
            if i < stmts.len() - 1 {
                self.newline();
            }
            if i + 1 < stmts.len() {
                let compact = self.compact_stmt(stmt, &stmts[i + 1]);
                trace::event(|| {
                    format!(
                        "statements {:?} level0={} {}>{} compact={compact}",
                        self.opts.style,
                        self.level == 0,
                        stmt.kind_name(),
                        stmts[i + 1].kind_name()
                    )
                });
                if !compact {
                    self.newline();
                }
            }
        }
    }

    /// Reports whether two adjacent statements print without a blank line between.
    fn compact_stmt(&self, s1: &Expr, s2: &Expr) -> bool {
        if !s2.comments().before.is_empty() || !s1.comments().after.is_empty() {
            false
        } else if is_load(s1) && is_load(s2) {
            true
        } else if is_load(s1) || is_load(s2) {
            false
        } else if self.opts.rules.is_some_and(|r| r.keep_together(s1, s2)) {
            true
        } else if is_comment_block(s1)
            || is_comment_block(s2)
            || (self.opts.style == Style::Declarative && self.level == 0)
            || is_function_definition(s1)
            || is_function_definition(s2)
        {
            false
        } else {
            let (_, end) = s1.span();
            let (start, _) = s2.span();
            start.line - end.line <= 1
        }
    }

    /// Prints the whole-line comments before a node, starting a line at the margin.
    fn preceding_comments(&mut self, c: &Comments) {
        self.newline_if_needed();
        if !c.before.is_empty() {
            self.trim();
            if self.indent() > 0 {
                self.print("\n");
            }
            self.spaces(self.margin);
            for com in &c.before {
                self.print(com.token.trim());
                self.newline();
            }
        }
    }

    fn expr(&mut self, v: &Expr, outer_prec: i32) {
        self.preceding_comments(v.comments());

        let mut parenthesized = false;
        let mut add_paren = |p: &mut Printer, prec: i32| {
            if prec < outer_prec {
                p.print("(");
                p.depth += 1;
                parenthesized = true;
            }
        };

        match v {
            Expr::CommentBlock(_) => {}
            Expr::Literal(x) => self.print(&x.token),
            Expr::Ident(x) => self.print(&x.name),
            Expr::TypedIdent(x) => {
                self.ident(&x.ident);
                self.print(": ");
                self.expr(&x.type_, PREC_LOW);
            }
            Expr::Branch(x) => self.print(&x.token),
            Expr::String(x) => self.string(x),
            Expr::Dot(x) => {
                add_paren(self, PREC_SUFFIX);
                self.expr(&x.x, PREC_SUFFIX);
                let (_, x_end) = x.x.span();
                let multiline = is_different_lines(x.name_pos, x_end);
                if multiline {
                    self.margin += LIST_INDENTATION;
                    self.breakline();
                }
                self.print(".");
                self.print(&x.name);
                if multiline {
                    self.margin -= LIST_INDENTATION;
                }
            }
            Expr::Index(x) => {
                add_paren(self, PREC_SUFFIX);
                self.expr(&x.x, PREC_SUFFIX);
                self.print("[");
                self.expr(&x.y, PREC_LOW);
                self.print("]");
            }
            Expr::KeyValue(x) => {
                self.expr(&x.key, PREC_LOW);
                self.print(": ");
                self.expr(&x.value, PREC_LOW);
            }
            Expr::Slice(x) => {
                add_paren(self, PREC_SUFFIX);
                self.expr(&x.x, PREC_SUFFIX);
                self.print("[");
                if let Some(from) = &x.from {
                    self.expr(from, PREC_LOW);
                }
                self.print(":");
                if let Some(to) = &x.to {
                    self.expr(to, PREC_LOW);
                }
                if x.second_colon.byte != 0 {
                    self.print(":");
                    if let Some(step) = &x.step {
                        self.expr(step, PREC_LOW);
                    }
                }
                self.print("]");
            }
            Expr::Unary(x) => {
                add_paren(self, PREC_UNARY);
                if x.op == "not" {
                    self.print("not ");
                } else {
                    self.print(&x.op);
                }
                if let Some(e) = &x.x {
                    self.expr(e, PREC_SUFFIX);
                }
            }
            Expr::Lambda(x) => {
                add_paren(self, PREC_COLON);
                self.print("lambda");
                for (i, param) in x.params.iter().enumerate() {
                    if i > 0 {
                        self.print(",");
                    }
                    self.print(" ");
                    self.expr(param, PREC_LOW);
                }
                self.print(": ");
                self.expr(&x.body[0], PREC_LOW);
            }
            Expr::Binary(x) => {
                let prec = op_prec(&x.op);
                add_paren(self, prec);
                let m = self.margin;
                if x.line_break {
                    self.margin = self.indent();
                }
                self.expr(&x.x, prec);
                self.print(" ");
                self.print(&x.op);
                if x.line_break {
                    self.breakline();
                } else {
                    self.print(" ");
                }
                self.expr(&x.y, prec + 1);
                self.margin = m;
            }
            Expr::Assign(x) => {
                add_paren(self, PREC_ASSIGN);
                let m = self.margin;
                if x.line_break {
                    self.margin = self.indent() + LIST_INDENTATION;
                }
                self.expr(&x.lhs, PREC_ASSIGN);
                self.print(" ");
                self.print(&x.op);
                if x.line_break {
                    self.breakline();
                } else {
                    self.print(" ");
                }
                self.expr(&x.rhs, PREC_ASSIGN + 1);
                self.margin = m;
            }
            Expr::Paren(x) => {
                self.seq(
                    "()",
                    x.start,
                    std::slice::from_ref(&x.x),
                    Some(&x.end),
                    SeqMode::Paren,
                    false,
                    x.force_multi_line,
                );
            }
            Expr::Call(x) => {
                let force_compact = self
                    .opts
                    .rules
                    .and_then(|r| r.call_compact(x))
                    .unwrap_or(x.force_compact);
                add_paren(self, PREC_SUFFIX);
                self.expr(&x.x, PREC_SUFFIX);
                self.seq(
                    "()",
                    x.list_start,
                    &x.list,
                    Some(&x.end),
                    SeqMode::Call,
                    force_compact,
                    x.force_multi_line,
                );
            }
            Expr::Load(x) => {
                add_paren(self, PREC_SUFFIX);
                self.print("load");
                let mut args = vec![Expr::String(Box::new(x.module.clone()))];
                for (from, to) in x.from.iter().zip(&x.to) {
                    if from.name == to.name {
                        let mut arg = from.as_string();
                        arg.comments.before = to.comments.before.clone();
                        args.push(Expr::String(Box::new(arg)));
                    } else {
                        args.push(Expr::Assign(Box::new(AssignExpr {
                            comments: Comments::default(),
                            // A renamed symbol binds an identifier, which is UTF-8.
                            lhs: Expr::Ident(Box::new(Ident {
                                comments: to.comments.clone(),
                                name_pos: to.name_pos,
                                name: String::from_utf8_lossy(&to.name).into_owned(),
                            })),
                            op_pos: Position::default(),
                            op: "=".to_string(),
                            line_break: false,
                            rhs: Expr::String(Box::new(from.as_string())),
                        })));
                    }
                }
                self.seq(
                    "()",
                    x.load,
                    &args,
                    Some(&x.rparen),
                    SeqMode::Load,
                    x.force_compact,
                    false,
                );
            }
            Expr::List(x) => self.seq(
                "[]",
                x.start,
                &x.list,
                Some(&x.end),
                SeqMode::List,
                false,
                x.force_multi_line,
            ),
            Expr::Set(x) => self.seq(
                "{}",
                x.start,
                &x.list,
                Some(&x.end),
                SeqMode::List,
                false,
                x.force_multi_line,
            ),
            Expr::Tuple(x) => {
                let mode = if x.no_brackets {
                    SeqMode::Seq
                } else {
                    SeqMode::Tuple
                };
                self.seq(
                    "()",
                    x.start,
                    &x.list,
                    Some(&x.end),
                    mode,
                    x.force_compact,
                    x.force_multi_line,
                );
            }
            Expr::Dict(x) => self.seq(
                "{}",
                x.start,
                &x.list,
                Some(&x.end),
                SeqMode::Dict,
                false,
                x.force_multi_line,
            ),
            Expr::Comprehension(x) => self.list_for(x),
            Expr::Conditional(x) => {
                add_paren(self, PREC_SUFFIX);
                self.expr(&x.then, PREC_IF_ELSE);
                self.print(" if ");
                self.expr(&x.test, PREC_IF_ELSE);
                self.print(" else ");
                self.expr(&x.else_, PREC_IF_ELSE);
            }
            Expr::Return(x) => {
                self.print("return");
                if let Some(r) = &x.result {
                    self.print(" ");
                    self.expr(r, PREC_LOW);
                }
            }
            Expr::Def(x) => {
                self.print("def ");
                self.print(&x.name);
                self.optional_type_params(x.type_params.as_ref());
                let anchor = x.type_params.as_ref().map_or(x.start_pos, |t| t.span().1);
                let header_comments = self.opts.features.has(Feature::DefHeaderComments);
                let params_end = x.params_end.as_ref().filter(|_| header_comments);
                self.seq(
                    "()",
                    anchor,
                    &x.params,
                    params_end,
                    SeqMode::Def,
                    x.force_compact,
                    x.force_multi_line,
                );
                if let Some(t) = &x.type_ {
                    self.print(" -> ");
                    self.expr(t, PREC_LOW);
                }
                self.print(":");
                if let Some(colon) = x.colon.as_ref().filter(|_| header_comments) {
                    self.comment.extend(colon.comments.suffix.iter().cloned());
                }
                self.nested_statements(&x.body);
            }
            Expr::For(x) => {
                self.print("for ");
                self.expr(&x.vars, PREC_LOW);
                self.print(" in ");
                self.expr(&x.x, PREC_LOW);
                self.print(":");
                self.nested_statements(&x.body);
            }
            Expr::If(x) => self.if_stmt(x),
            Expr::ForClause(x) => {
                self.print("for ");
                self.expr(&x.vars, PREC_LOW);
                self.print(" in ");
                self.expr(&x.x, PREC_LOW);
            }
            Expr::IfClause(x) => {
                self.print("if ");
                self.expr(&x.cond, PREC_LOW);
            }
            Expr::TypeApp(x) => {
                self.expr(&x.type_, PREC_SUFFIX);
                self.seq(
                    "[]",
                    x.args_start,
                    &x.args,
                    Some(&x.end),
                    SeqMode::TypeApp,
                    x.force_compact,
                    x.force_multi_line,
                );
            }
            Expr::Ellipsis(_) => self.print("..."),
            Expr::TypeAlias(x) => {
                self.print("type ");
                self.expr(&x.name, PREC_LOW);
                self.optional_type_params(x.type_params.as_ref());
                self.print(" =");
                if x.line_break {
                    self.margin += LIST_INDENTATION;
                    self.breakline();
                    self.expr(&x.type_, PREC_LOW);
                    self.margin -= LIST_INDENTATION;
                } else {
                    self.print(" ");
                    self.expr(&x.type_, PREC_LOW);
                }
            }
        }

        if parenthesized {
            self.depth -= 1;
            self.print(")");
        }
        self.comment.extend(v.comments().suffix.iter().cloned());
    }

    /// Prints the type parameters of a generic `def` or type alias, `[T, U]`, keeping
    /// the source's line breaks.
    fn optional_type_params(&mut self, type_params: Option<&Expr>) {
        let Some(t) = type_params else { return };
        let Expr::List(list) = t else {
            panic!(
                "printer: type parameters must be a list, got {}",
                t.kind_name()
            );
        };
        self.preceding_comments(&list.comments);
        self.seq(
            "[]",
            list.start,
            &list.list,
            Some(&list.end),
            SeqMode::TypeParams,
            false,
            list.force_multi_line,
        );
        self.comment.extend(list.comments.suffix.iter().cloned());
    }

    /// Prints a typed parameter's identifier, with any comments it carries.
    fn ident(&mut self, i: &Ident) {
        let e = Expr::Ident(Box::new(i.clone()));
        self.expr(&e, PREC_LOW);
    }

    /// Prints a string literal, keeping the source's spelling when it still quotes
    /// the value and is double-quoted (or must be single-quoted, or is raw).
    fn string(&mut self, v: &StringExpr) {
        let u = unquote(&v.token);
        if u.error.is_none() && u.value == v.value && u.triple == v.triple_quote {
            if v.token.starts_with('r') {
                let mut token = v.token.clone();
                if v.token.ends_with('\'') && !v.value.contains(&b'"') {
                    if token.ends_with("'''") {
                        token = format!("r\"\"\"{}\"\"\"", &token[4..token.len() - 3]);
                    } else {
                        token = format!("r\"{}\"", &token[2..token.len() - 1]);
                    }
                }
                trace::event(|| format!("string raw single={}", v.token.ends_with('\'')));
                self.print(&token);
                return;
            }
            if (v.token.starts_with('"') || v.value.contains(&b'"'))
                && is_correct_escaping(&v.token)
            {
                trace::event(|| "string token".to_string());
                self.print(&v.token);
                return;
            }
        }
        trace::event(|| format!("string quote triple={}", v.triple_quote));
        self.print(&quote(&v.value, v.triple_quote));
    }

    /// Prints an `if` with its `elif` chain flattened, keeping a blank line before
    /// `elif`/`else` where the source had one.
    fn if_stmt(&mut self, v: &IfStmt) {
        let mut block = v;
        let mut is_first = true;
        let mut needs_empty_line = false;
        loop {
            self.newline_if_needed();
            if !is_first {
                if needs_empty_line {
                    self.newline();
                }
                self.print("el");
            }
            self.print("if ");
            self.expr(&block.cond, PREC_LOW);
            self.print(":");
            self.nested_statements(&block.true_body);

            is_first = false;
            let end = block
                .true_body
                .last()
                .map(|s| s.span().1)
                .unwrap_or_default();
            needs_empty_line = block.else_pos.pos.line - end.line > 1;

            if block.false_body.len() != 1 {
                break;
            }
            let Expr::If(next) = &block.false_body[0] else {
                break;
            };
            if block.else_pos.comments.suffix.is_empty() && next.comments.before.is_empty() {
                block = next;
                continue;
            }
            break;
        }
        if !block.false_body.is_empty() {
            self.newline_if_needed();
            if needs_empty_line {
                self.newline();
            }
            self.print("else:");
            self.comment
                .extend(block.else_pos.comments.suffix.iter().cloned());
            self.nested_statements(&block.false_body);
        }
    }

    /// Reports whether a sequence prints on one line.
    #[allow(clippy::too_many_arguments)]
    fn use_compact_mode(
        &self,
        start: Position,
        list: &[&Expr],
        end: Option<&End>,
        mode: SeqMode,
        force_compact: bool,
        force_multi_line: bool,
    ) -> bool {
        let final_param = self.opts.features.has(Feature::FinalParamComments);
        for x in list {
            let c = x.comments();
            if !c.before.is_empty()
                || (!c.suffix.is_empty() && (mode != SeqMode::Def || final_param))
            {
                return false;
            }
        }
        if end.is_some_and(|e| !e.comments.before.is_empty()) {
            return false;
        }
        if mode == SeqMode::Seq {
            return true;
        }
        if matches!(mode, SeqMode::Call | SeqMode::TypeApp) && list.is_empty() && !force_multi_line
        {
            return true;
        }
        if (self.level != 0
            || self.opts.style == Style::Default
            || mode == SeqMode::Def
            || mode == SeqMode::TypeParams)
            && mode != SeqMode::Load
        {
            let mut previous_end = start;
            let mut is_new_seq = start.line == 0;
            for x in list {
                let (s, e) = x.span();
                is_new_seq = is_new_seq && s.line == 0;
                if is_different_lines(s, previous_end) {
                    return false;
                }
                if e.line != 0 {
                    previous_end = e;
                }
            }
            if let Some(end) = end {
                is_new_seq = is_new_seq && end.pos.line == 0;
                // A `def` keeps its `)` on the line of the last parameter.
                if mode != SeqMode::Def && is_different_lines(previous_end, end.pos) {
                    return false;
                }
            }
            if !is_new_seq {
                return true;
            }
            return !force_multi_line;
        }
        if force_multi_line {
            return false;
        }
        if force_compact {
            return true;
        }
        list.len() <= 1
    }

    /// Prints a bracketed sequence (call arguments, list, tuple, ...). `end` holds the
    /// comments to print before the closing bracket.
    #[allow(clippy::too_many_arguments)]
    fn seq(
        &mut self,
        brack: &str,
        start: Position,
        list: &[Expr],
        end: Option<&End>,
        mode: SeqMode,
        force_compact: bool,
        force_multi_line: bool,
    ) {
        let args: Vec<&Expr> = list.iter().collect();
        if mode != SeqMode::Seq {
            self.print(&brack[..1]);
        }
        self.depth += 1;

        let compact =
            self.use_compact_mode(start, &args, end, mode, force_compact, force_multi_line);
        trace::event(|| {
            format!(
                "seq {:?} {mode:?} level0={} empty={} compact={compact}",
                self.opts.style,
                self.level == 0,
                args.is_empty()
            )
        });
        if compact {
            for (i, x) in args.iter().enumerate() {
                if i > 0 {
                    self.print(", ");
                }
                self.expr(x, PREC_LOW);
            }
            if args.len() == 1 && mode == SeqMode::Tuple {
                self.print(",");
            }
        } else {
            let indentation = if mode == SeqMode::Def {
                DEF_INDENTATION
            } else {
                LIST_INDENTATION
            };
            self.margin += indentation;
            for (i, x) in args.iter().enumerate() {
                if i == 0 && !self.comment.is_empty() {
                    self.print("\n");
                    self.spaces(self.margin - 2);
                }
                self.newline();
                self.expr(x, PREC_LOW);
                if i + 1 < args.len() || needs_trailing_comma(mode, x) {
                    self.print(",");
                }
            }
            let mut printed_final_comments = false;
            if let Some(end) = end {
                for com in &end.comments.before {
                    self.newline();
                    self.print(com.token.trim());
                    printed_final_comments = true;
                }
            }
            // A `def` prints `)` after its last parameter, unless comments came
            // before it or, with the feature, are still pending.
            let close_on_new_line = mode != SeqMode::Def
                || printed_final_comments
                || (self.opts.features.has(Feature::FinalParamComments)
                    && !self.comment.is_empty());
            if close_on_new_line && self.opts.features.has(Feature::FlushCommentsBeforeDedent) {
                self.flush_comments();
            }
            self.margin -= indentation;
            if close_on_new_line {
                self.newline();
            }
        }

        self.depth -= 1;
        if mode != SeqMode::Seq {
            self.print(&brack[1..]);
        }
    }

    /// Prints a comprehension on one line, or with the body and each clause on its own
    /// line if the source broke it or comments come before the closing bracket.
    fn list_for(&mut self, v: &Comprehension) {
        let multi_line = v.force_multi_line || !v.end.comments.before.is_empty();
        let (open, close) = if v.curly { ("{", "}") } else { ("[", "]") };
        self.depth += 1;
        self.print(open);
        if multi_line {
            self.margin += LIST_INDENTATION;
            self.newline();
        }
        self.expr(&v.body, PREC_LOW);
        for c in &v.clauses {
            if multi_line {
                self.breakline();
            } else {
                self.print(" ");
            }
            self.expr(c, PREC_LOW);
        }
        if multi_line {
            for com in &v.end.comments.before {
                self.newline();
                self.print(com.token.trim());
            }
            self.margin -= LIST_INDENTATION;
            self.newline();
        }
        self.print(close);
        self.depth -= 1;
    }
}

fn needs_trailing_comma(mode: SeqMode, v: &Expr) -> bool {
    match mode {
        SeqMode::Def | SeqMode::Paren | SeqMode::TypeApp => false,
        SeqMode::Call => !matches!(v, Expr::Unary(u) if u.op == "*" || u.op == "**"),
        _ => true,
    }
}
