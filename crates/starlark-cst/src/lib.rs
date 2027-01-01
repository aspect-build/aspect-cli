//! A lossless Starlark parser, concrete syntax tree and printer, ported from
//! buildtools' `build` package (github.com/bazelbuild/buildtools, Apache 2.0; see
//! NOTICE for the release) at the release `tools/buildtools.json` syncs.
//!
//! The crate knows Starlark, not Bazel: it has no file types, rule tables, labels or
//! rewrites. Those live in `bazel-starlark`, which reproduces buildtools'
//! `build.Format` on top of this crate.
//!
//! - [`parse`] reads a file into a [`File`]: statements with every comment
//!   attached (before, end-of-line, after) and the source positions and layout
//!   flags the printer needs. The grammar is buildtools', including type
//!   annotations, `type` aliases, generic `def`s and `cast`/`isinstance`, so AXL
//!   parses too.
//! - [`print_file`] prints a file in one of two [`Style`]s, the declarative layout of
//!   BUILD files or the default layout of `.bzl` files, with optional
//!   [`PrintRules`] for a dialect's statement spacing and call layout.
//! - [`walk`] and [`walk_mut`] traverse the tree; constructors such as
//!   [`Expr::call`] and edit methods such as [`CallExpr::set_kwarg`] change it.

mod edit;
mod lex;
mod parse;
mod print;
pub mod quote;
mod syntax;
mod tables;
pub mod trace;
mod walk;

pub use parse::{ParseError, parse};
pub use print::{PrintOptions, PrintRules, Style, print_expr, print_file};
pub use syntax::*;
pub use walk::{for_each_child, for_each_child_mut, walk, walk_mut, walk_stmts_mut};
