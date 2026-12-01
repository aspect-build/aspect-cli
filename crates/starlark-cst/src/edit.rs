//! Constructors and edits for the common changes a tool makes to a file:
//! statements, call arguments, list entries and comments.
//!
//! Nodes built here have zero positions, which the printer treats as "not from the
//! source": a new call or list prints in the layout of its style rather than in a
//! layout copied from neighbouring source lines.

use crate::syntax::*;

impl Expr {
    /// An identifier.
    pub fn ident(name: impl Into<String>) -> Expr {
        Expr::Ident(Box::new(Ident {
            name: name.into(),
            ..Ident::default()
        }))
    }

    /// A string literal; the printer chooses its quoting.
    pub fn string(value: impl Into<String>) -> Expr {
        Expr::String(Box::new(StringExpr {
            value: value.into().into_bytes(),
            ..StringExpr::default()
        }))
    }

    /// A list literal.
    pub fn list(items: Vec<Expr>) -> Expr {
        Expr::List(Box::new(ListExpr {
            list: items,
            ..ListExpr::default()
        }))
    }

    /// A list of string literals.
    pub fn string_list<S: Into<String>>(items: impl IntoIterator<Item = S>) -> Expr {
        Expr::list(items.into_iter().map(Expr::string).collect())
    }

    /// A keyword argument `name = value`.
    pub fn kwarg(name: impl Into<String>, value: Expr) -> Expr {
        Expr::Assign(Box::new(AssignExpr {
            comments: Comments::default(),
            lhs: Expr::ident(name),
            op_pos: Position::default(),
            op: "=".to_string(),
            line_break: false,
            rhs: value,
        }))
    }

    /// A call of the function named `name` with `args`.
    pub fn call(name: impl Into<String>, args: Vec<Expr>) -> Expr {
        Expr::Call(Box::new(CallExpr {
            comments: Comments::default(),
            x: Expr::ident(name),
            list_start: Position::default(),
            list: args,
            end: End::default(),
            force_compact: false,
            force_multi_line: false,
        }))
    }

    /// The call, if the node is one.
    pub fn as_call(&self) -> Option<&CallExpr> {
        match self {
            Expr::Call(c) => Some(c),
            _ => None,
        }
    }

    /// The call, if the node is one, for editing.
    pub fn as_call_mut(&mut self) -> Option<&mut CallExpr> {
        match self {
            Expr::Call(c) => Some(c),
            _ => None,
        }
    }

    /// The list, if the node is a list literal, for editing.
    pub fn as_list_mut(&mut self) -> Option<&mut ListExpr> {
        match self {
            Expr::List(l) => Some(l),
            _ => None,
        }
    }

    /// The keyword name of a `name = value` argument.
    pub fn kwarg_name(&self) -> Option<&str> {
        match self {
            Expr::Assign(a) if a.op == "=" => a.lhs.as_ident(),
            _ => None,
        }
    }
}

impl CallExpr {
    /// The dotted name of the called function (`cc_library`, `native.genrule`), or
    /// `None` if it is not a name.
    pub fn function_name(&self) -> Option<String> {
        let mut names = Vec::new();
        let mut x = &self.x;
        while let Expr::Dot(d) = x {
            names.push(d.name.as_str());
            x = &d.x;
        }
        let Expr::Ident(i) = x else {
            return None;
        };
        names.push(&i.name);
        names.reverse();
        Some(names.join("."))
    }

    fn kwarg_index(&self, name: &str) -> Option<usize> {
        self.list.iter().position(|a| a.kwarg_name() == Some(name))
    }

    /// The value of keyword argument `name`.
    pub fn kwarg(&self, name: &str) -> Option<&Expr> {
        let i = self.kwarg_index(name)?;
        match &self.list[i] {
            Expr::Assign(a) => Some(&a.rhs),
            _ => None,
        }
    }

    /// The value of keyword argument `name`, for editing.
    pub fn kwarg_mut(&mut self, name: &str) -> Option<&mut Expr> {
        let i = self.kwarg_index(name)?;
        match &mut self.list[i] {
            Expr::Assign(a) => Some(&mut a.rhs),
            _ => None,
        }
    }

    /// Sets keyword argument `name`, replacing its value in place (keeping its
    /// comments) or appending it.
    pub fn set_kwarg(&mut self, name: &str, value: Expr) {
        match self.kwarg_mut(name) {
            Some(v) => *v = value,
            None => self.list.push(Expr::kwarg(name, value)),
        }
    }

    /// Removes keyword argument `name` and returns its value.
    pub fn remove_kwarg(&mut self, name: &str) -> Option<Expr> {
        let i = self.kwarg_index(name)?;
        match self.list.remove(i) {
            Expr::Assign(a) => Some(a.rhs),
            _ => None,
        }
    }

    /// The positional arguments.
    pub fn positional(&self) -> impl Iterator<Item = &Expr> {
        self.list.iter().filter(|a| a.kwarg_name().is_none())
    }
}

impl ListExpr {
    /// The string values of the list's string entries.
    pub fn strings(&self) -> impl Iterator<Item = &str> {
        self.list.iter().filter_map(|e| e.as_str())
    }

    /// Appends a string entry unless one with the same value exists. Reports
    /// whether it was added.
    pub fn add_string(&mut self, value: &str) -> bool {
        if self.strings().any(|s| s == value) {
            return false;
        }
        self.list.push(Expr::string(value));
        true
    }

    /// Removes every string entry with `value`. Reports whether any was removed.
    pub fn remove_string(&mut self, value: &str) -> bool {
        let n = self.list.len();
        self.list.retain(|e| e.as_str() != Some(value));
        self.list.len() != n
    }
}

impl Comments {
    /// Adds a whole-line comment before the node. `text` is the comment including
    /// its `#`.
    pub fn add_before(&mut self, text: impl Into<String>) {
        self.before.push(Comment::new(text));
    }

    /// Adds an end-of-line comment after the node.
    pub fn add_suffix(&mut self, text: impl Into<String>) {
        self.suffix.push(Comment::new(text));
    }

    /// Adds a whole-line comment after a statement.
    pub fn add_after(&mut self, text: impl Into<String>) {
        self.after.push(Comment::new(text));
    }

    /// Reports whether any comment contains `text`, ignoring case.
    pub fn contains(&self, text: &str) -> bool {
        let text = text.to_lowercase();
        self.before
            .iter()
            .chain(&self.after)
            .chain(&self.suffix)
            .any(|c| c.token.to_lowercase().contains(&text))
    }
}

impl File {
    /// The calls among the top-level statements.
    pub fn calls(&self) -> impl Iterator<Item = &CallExpr> {
        self.stmts.iter().filter_map(Expr::as_call)
    }

    /// The top-level calls, for editing.
    pub fn calls_mut(&mut self) -> impl Iterator<Item = &mut CallExpr> {
        self.stmts.iter_mut().filter_map(Expr::as_call_mut)
    }

    /// Inserts a statement at `index` among the top-level statements.
    pub fn insert_stmt(&mut self, index: usize, stmt: Expr) {
        self.stmts.insert(index, stmt);
    }

    /// Removes the top-level statements for which `keep` returns false.
    pub fn retain_stmts(&mut self, keep: impl FnMut(&Expr) -> bool) {
        self.stmts.retain(keep);
    }
}
