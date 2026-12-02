//! Preorder traversal of the tree, as buildtools' `Walk` and `Edit` do it.
//!
//! The children of a node are visited in the order of buildtools' `WalkOnce` at a
//! [`Buildtools`] commit (2eb4fccefb52 for the functions without `_with`). The
//! commits differ in type annotations: 2eb4fcc visits neither a [`TypedIdent`]'s
//! name and type nor a `def`'s type parameters and return type, eaa4d125 visits
//! them all. The read-only [`walk`] hands each callback the chain of ancestors.
//! The mutable [`walk_mut`] cannot lend out ancestors while a descendant is
//! borrowed, so it hands the callback a summary of each ancestor instead, computed
//! when that ancestor was entered (after its own callback ran).

use crate::syntax::*;

/// Visits `x` and every node under it in preorder, as buildtools 2eb4fccefb52 does.
/// `f` gets the node and its ancestors, outermost first, starting with `stack`; it
/// returns whether to visit the node's children.
pub fn walk<'a>(
    x: &'a Expr,
    stack: &mut Vec<&'a Expr>,
    f: &mut dyn FnMut(&'a Expr, &[&'a Expr]) -> bool,
) {
    walk_with(x, Buildtools::default(), stack, f);
}

/// Like [`walk`], visiting the nodes the `buildtools` commit visits.
pub fn walk_with<'a>(
    x: &'a Expr,
    buildtools: Buildtools,
    stack: &mut Vec<&'a Expr>,
    f: &mut dyn FnMut(&'a Expr, &[&'a Expr]) -> bool,
) {
    if !f(x, stack) {
        return;
    }
    stack.push(x);
    for_each_child_with(x, buildtools, &mut |c| walk_with(c, buildtools, stack, f));
    stack.pop();
}

/// Calls `f` on each direct child of `x`, in the order of buildtools 2eb4fccefb52.
/// The parts of a `load` that are not expressions (its module and names) are not
/// visited.
pub fn for_each_child<'a>(x: &'a Expr, f: &mut dyn FnMut(&'a Expr)) {
    for_each_child_with(x, Buildtools::default(), f);
}

/// Like [`for_each_child`], in the order of the `buildtools` commit. Parts that are
/// not expressions (a `load`'s module and names, a typed identifier's name) are
/// not visited.
pub fn for_each_child_with<'a>(x: &'a Expr, buildtools: Buildtools, f: &mut dyn FnMut(&'a Expr)) {
    let eaa4 = buildtools == Buildtools::AtEaa4d125;
    match x {
        Expr::CommentBlock(_)
        | Expr::Ident(_)
        | Expr::Branch(_)
        | Expr::Literal(_)
        | Expr::String(_)
        | Expr::Ellipsis(_)
        | Expr::Load(_) => {}
        Expr::TypedIdent(t) => {
            if eaa4 {
                f(&t.type_);
            }
        }
        Expr::TypeApp(t) => {
            f(&t.type_);
            t.args.iter().for_each(f);
        }
        Expr::TypeAlias(t) => {
            f(&t.name);
            if let Some(p) = &t.type_params {
                f(p);
            }
            f(&t.type_);
        }
        Expr::Dot(d) => f(&d.x),
        Expr::Index(i) => {
            f(&i.x);
            f(&i.y);
        }
        Expr::KeyValue(kv) => {
            f(&kv.key);
            f(&kv.value);
        }
        Expr::Slice(s) => {
            f(&s.x);
            for e in [&s.from, &s.to, &s.step].into_iter().flatten() {
                f(e);
            }
        }
        Expr::Paren(p) => f(&p.x),
        Expr::Unary(u) => {
            if let Some(e) = &u.x {
                f(e);
            }
        }
        Expr::Binary(b) => {
            f(&b.x);
            f(&b.y);
        }
        Expr::Assign(a) => {
            f(&a.lhs);
            f(&a.rhs);
        }
        Expr::Lambda(l) => l.params.iter().chain(&l.body).for_each(f),
        Expr::Call(c) => {
            f(&c.x);
            c.list.iter().for_each(f);
        }
        Expr::List(l) => l.list.iter().for_each(f),
        Expr::Set(s) => s.list.iter().for_each(f),
        Expr::Tuple(t) => t.list.iter().for_each(f),
        Expr::Dict(d) => d.list.iter().for_each(f),
        Expr::Comprehension(c) => {
            f(&c.body);
            c.clauses.iter().for_each(f);
        }
        Expr::IfClause(i) => f(&i.cond),
        Expr::ForClause(c) => {
            f(&c.vars);
            f(&c.x);
        }
        Expr::Conditional(c) => {
            f(&c.then);
            f(&c.test);
            f(&c.else_);
        }
        Expr::Def(d) => {
            if eaa4 && let Some(p) = &d.type_params {
                f(p);
            }
            d.params.iter().for_each(&mut *f);
            if eaa4 && let Some(t) = &d.type_ {
                f(t);
            }
            d.body.iter().for_each(f);
        }
        Expr::If(i) => {
            f(&i.cond);
            i.true_body.iter().chain(&i.false_body).for_each(f);
        }
        Expr::For(s) => {
            f(&s.vars);
            f(&s.x);
            s.body.iter().for_each(f);
        }
        Expr::Return(r) => {
            if let Some(e) = &r.result {
                f(e);
            }
        }
    }
}

/// Visits the statements in `stmts` and every node under them in preorder,
/// allowing edits. `stack` holds the summaries of the enclosing nodes (for a
/// file's statements, typically one for the file); `summarize` computes a node's
/// summary when the walk enters it. `f` gets the node and the summaries of its
/// ancestors, and returns whether to visit the node's children. A callback that
/// replaces the node has the replacement's children visited.
pub fn walk_stmts_mut<S>(
    stmts: &mut [Expr],
    stack: &mut Vec<S>,
    summarize: &mut dyn FnMut(&Expr) -> S,
    f: &mut dyn FnMut(&mut Expr, &[S]) -> bool,
) {
    walk_stmts_mut_with(stmts, Buildtools::default(), stack, summarize, f);
}

/// Like [`walk_stmts_mut`], visiting the nodes the `buildtools` commit visits.
pub fn walk_stmts_mut_with<S>(
    stmts: &mut [Expr],
    buildtools: Buildtools,
    stack: &mut Vec<S>,
    summarize: &mut dyn FnMut(&Expr) -> S,
    f: &mut dyn FnMut(&mut Expr, &[S]) -> bool,
) {
    for s in stmts {
        walk_mut_with(s, buildtools, stack, summarize, f);
    }
}

/// Like [`walk_stmts_mut`], for one node.
pub fn walk_mut<S>(
    x: &mut Expr,
    stack: &mut Vec<S>,
    summarize: &mut dyn FnMut(&Expr) -> S,
    f: &mut dyn FnMut(&mut Expr, &[S]) -> bool,
) {
    walk_mut_with(x, Buildtools::default(), stack, summarize, f);
}

/// Like [`walk_mut`], visiting the nodes the `buildtools` commit visits.
pub fn walk_mut_with<S>(
    x: &mut Expr,
    buildtools: Buildtools,
    stack: &mut Vec<S>,
    summarize: &mut dyn FnMut(&Expr) -> S,
    f: &mut dyn FnMut(&mut Expr, &[S]) -> bool,
) {
    if !f(x, stack) {
        return;
    }
    stack.push(summarize(x));
    for_each_child_mut_with(x, buildtools, &mut |c| {
        walk_mut_with(c, buildtools, stack, summarize, f)
    });
    stack.pop();
}

/// Calls `f` on each direct child of `x`, in the order of buildtools 2eb4fccefb52,
/// including a `load`'s module and names (each presented as an expression; a
/// replacement of a different kind is ignored).
pub fn for_each_child_mut(x: &mut Expr, f: &mut dyn FnMut(&mut Expr)) {
    for_each_child_mut_with(x, Buildtools::default(), f);
}

/// Presents `i` to `f` as an identifier and keeps what `f` makes of it, if it is
/// still one.
fn ident_mut(i: &mut Ident, f: &mut dyn FnMut(&mut Expr)) {
    let mut e = Expr::Ident(Box::new(std::mem::take(i)));
    f(&mut e);
    if let Expr::Ident(n) = e {
        *i = *n;
    }
}

/// Presents a `load` name to `f` as an identifier and keeps what `f` makes of it,
/// if it is still one. Its bytes stay as they are unless `f` renames it.
fn symbol_mut(s: &mut LoadSymbol, f: &mut dyn FnMut(&mut Expr)) {
    let name = String::from_utf8_lossy(&s.name).into_owned();
    let mut e = Expr::Ident(Box::new(Ident {
        comments: std::mem::take(&mut s.comments),
        name_pos: s.name_pos,
        name,
    }));
    f(&mut e);
    if let Expr::Ident(n) = e {
        if n.name != String::from_utf8_lossy(&s.name) {
            s.name = n.name.into_bytes();
        }
        s.comments = n.comments;
        s.name_pos = n.name_pos;
    }
}

/// Like [`for_each_child_mut`], in the order of the `buildtools` commit; a typed
/// identifier's name is presented as an identifier too.
pub fn for_each_child_mut_with(x: &mut Expr, buildtools: Buildtools, f: &mut dyn FnMut(&mut Expr)) {
    let eaa4 = buildtools == Buildtools::AtEaa4d125;
    match x {
        Expr::CommentBlock(_)
        | Expr::Ident(_)
        | Expr::Branch(_)
        | Expr::Literal(_)
        | Expr::String(_)
        | Expr::Ellipsis(_) => {}
        Expr::TypedIdent(t) => {
            if eaa4 {
                ident_mut(&mut t.ident, f);
                f(&mut t.type_);
            }
        }
        Expr::TypeApp(t) => {
            f(&mut t.type_);
            t.args.iter_mut().for_each(f);
        }
        Expr::TypeAlias(t) => {
            f(&mut t.name);
            if let Some(p) = &mut t.type_params {
                f(p);
            }
            f(&mut t.type_);
        }
        Expr::Load(l) => {
            let mut module = Expr::String(Box::new(std::mem::take(&mut l.module)));
            f(&mut module);
            if let Expr::String(s) = module {
                l.module = *s;
            }
            for i in 0..l.from.len() {
                symbol_mut(&mut l.from[i], f);
                symbol_mut(&mut l.to[i], f);
            }
        }
        Expr::Dot(d) => f(&mut d.x),
        Expr::Index(i) => {
            f(&mut i.x);
            f(&mut i.y);
        }
        Expr::KeyValue(kv) => {
            f(&mut kv.key);
            f(&mut kv.value);
        }
        Expr::Slice(s) => {
            f(&mut s.x);
            for e in [&mut s.from, &mut s.to, &mut s.step].into_iter().flatten() {
                f(e);
            }
        }
        Expr::Paren(p) => f(&mut p.x),
        Expr::Unary(u) => {
            if let Some(e) = &mut u.x {
                f(e);
            }
        }
        Expr::Binary(b) => {
            f(&mut b.x);
            f(&mut b.y);
        }
        Expr::Assign(a) => {
            f(&mut a.lhs);
            f(&mut a.rhs);
        }
        Expr::Lambda(l) => l.params.iter_mut().chain(&mut l.body).for_each(f),
        Expr::Call(c) => {
            f(&mut c.x);
            c.list.iter_mut().for_each(f);
        }
        Expr::List(l) => l.list.iter_mut().for_each(f),
        Expr::Set(s) => s.list.iter_mut().for_each(f),
        Expr::Tuple(t) => t.list.iter_mut().for_each(f),
        Expr::Dict(d) => d.list.iter_mut().for_each(f),
        Expr::Comprehension(c) => {
            f(&mut c.body);
            c.clauses.iter_mut().for_each(f);
        }
        Expr::IfClause(i) => f(&mut i.cond),
        Expr::ForClause(c) => {
            f(&mut c.vars);
            f(&mut c.x);
        }
        Expr::Conditional(c) => {
            f(&mut c.then);
            f(&mut c.test);
            f(&mut c.else_);
        }
        Expr::Def(d) => {
            if eaa4 && let Some(p) = &mut d.type_params {
                f(p);
            }
            d.params.iter_mut().for_each(&mut *f);
            if eaa4 && let Some(t) = &mut d.type_ {
                f(t);
            }
            d.body.iter_mut().for_each(f);
        }
        Expr::If(i) => {
            f(&mut i.cond);
            i.true_body.iter_mut().chain(&mut i.false_body).for_each(f);
        }
        Expr::For(s) => {
            f(&mut s.vars);
            f(&mut s.x);
            s.body.iter_mut().for_each(f);
        }
        Expr::Return(r) => {
            if let Some(e) = &mut r.result {
                f(e);
            }
        }
    }
}
