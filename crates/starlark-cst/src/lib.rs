//! A lossless Starlark parser, concrete syntax tree and printer, ported from
//! buildtools' `build` package (github.com/bazelbuild/buildtools, Apache 2.0; see
//! NOTICE for the commits).
//!
//! The crate knows Starlark, not Bazel: it has no file types, rule tables, labels or
//! rewrites. Those live in `bazel-starlark`, which reproduces buildtools'
//! `build.Format` on top of this crate.
//!
//! Where buildtools commits behave differently, each behaviour is a [`Feature`],
//! and a [`Features`] set selects them; no features is buildtools 2eb4fccefb52,
//! and [`Buildtools`] names the feature sets of the two commits the references
//! vendor. Parse, print and walk a tree with the same features.
//!
//! - [`parse`] (or [`parse_with`] for features) reads a file into a [`File`]:
//!   statements with every comment attached (before, end-of-line, after) and the
//!   source positions and layout flags the printer needs. The grammar is
//!   buildtools', including typed parameters and `->` return types, so AXL parses
//!   too.
//! - [`print_file`] prints a file in one of two [`Style`]s, the declarative layout of
//!   BUILD files or the default layout of `.bzl` files, with optional
//!   [`PrintRules`] for a dialect's statement spacing and call layout.
//! - [`walk`] and [`walk_mut`] (and their `_with` forms for features) traverse the
//!   tree; constructors such as [`Expr::call`] and edit methods such as
//!   [`CallExpr::set_kwarg`] change it.

mod edit;
mod features;
mod lex;
mod parse;
mod print;
pub mod quote;
mod syntax;
mod tables_2eb4fccefb52;
mod tables_82285db8e1af;
mod tables_eaa4d125b423;
pub mod trace;
mod walk;

pub use features::{Feature, Features};
pub use parse::{ParseError, parse, parse_with};
pub use print::{PrintOptions, PrintRules, Style, print_expr, print_file};
pub use syntax::*;
pub use walk::{
    for_each_child, for_each_child_mut, for_each_child_mut_with, for_each_child_with, walk,
    walk_mut, walk_mut_with, walk_stmts_mut, walk_stmts_mut_with, walk_with,
};
