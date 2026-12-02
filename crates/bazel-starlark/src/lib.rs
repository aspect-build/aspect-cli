//! Bazel's Starlark dialect on top of `starlark-cst`: file types, the rewrite pass
//! and rule tables, labels, and [`format`], which is byte-identical to buildtools'
//! `build.Format` (github.com/bazelbuild/buildtools, Apache 2.0; see NOTICE for the
//! commits).
//!
//! `build.Format` is a rewrite (see [`Rewriter`]) followed by printing in the layout
//! of the file type: the declarative layout for BUILD, WORKSPACE, MODULE.bazel,
//! REPO.bazel and VENDOR.bazel files, the default layout for `.bzl` and other
//! Starlark files. MODULE.bazel files also keep related statements (a `bazel_dep`
//! and its override, an extension and its `use_repo`) together and print
//! `bazel_dep`, `use_repo` and `use_extension` calls on one line when the source
//! did.
//!
//! Every step reproduces one of two buildtools commits, chosen by [`Buildtools`]:
//! 2eb4fccefb52 (the default; Gazelle v2 vendors it) or eaa4d125b423
//! (aspect-gazelle's). Besides the syntax and comment placement of `starlark-cst`,
//! eaa4d125 gives REPO.bazel, VENDOR.bazel and `*.build.bazel` files the BUILD
//! rewrites and layout (2eb4fcc reads them as generic Starlark) and sorts the
//! string lists of `visibility()` calls in `.bzl` files. The functions without
//! `_with` reproduce 2eb4fccefb52.

mod gosort;
pub mod labels;
mod rewrite;
pub mod tables;

pub use rewrite::{Rewriter, sort_load_args};
pub use starlark_cst;
pub use starlark_cst::Buildtools;
use starlark_cst::{CallExpr, Expr, File, ParseError, PrintOptions, Style};

/// The kind of Starlark file, which selects the rewrites and the layout.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FileType {
    /// Generic Starlark, including REPO.bazel and VENDOR.bazel files at
    /// buildtools 2eb4fccefb52.
    Default,
    /// BUILD files.
    Build,
    /// WORKSPACE files.
    Workspace,
    /// `.bzl` files.
    Bzl,
    /// MODULE.bazel and `*.MODULE.bazel` files.
    Module,
    /// REPO.bazel files, from buildtools eaa4d125b423 on: BUILD rewrites and layout.
    Repo,
    /// VENDOR.bazel files, from buildtools eaa4d125b423 on: BUILD rewrites and
    /// layout.
    Vendor,
}

impl FileType {
    /// The layout this file type prints in.
    pub fn style(self) -> Style {
        match self {
            FileType::Build
            | FileType::Workspace
            | FileType::Module
            | FileType::Repo
            | FileType::Vendor => Style::Declarative,
            FileType::Default | FileType::Bzl => Style::Default,
        }
    }
}

/// The file type buildtools 2eb4fccefb52's `build.Parse` picks for a file name (see
/// [`file_type_with`]).
pub fn file_type(filename: &str) -> FileType {
    file_type_with(filename, Buildtools::default())
}

/// The file type the `buildtools` commit's `build.Parse` picks for a file name:
/// `BUILD`, `BUILD.bazel`, `*.BUILD` and `BUILD.*` are BUILD files, `WORKSPACE` and
/// its variants WORKSPACE files, `MODULE.bazel` and `*.MODULE.bazel` module files
/// and `*.bzl` `.bzl` files (all ignoring case and a trailing `.oss`). At
/// eaa4d125b423, `REPO.bazel` and `VENDOR.bazel` have types of their own and
/// `*.build.bazel` are BUILD files. Everything else, including the empty name, is
/// generic Starlark.
pub fn file_type_with(filename: &str, buildtools: Buildtools) -> FileType {
    if filename.is_empty() {
        return FileType::Default;
    }
    let eaa4 = buildtools == Buildtools::AtEaa4d125;
    let base = filename
        .rsplit('/')
        .next()
        .unwrap_or(filename)
        .to_lowercase();
    let base = base.strip_suffix(".oss").unwrap_or(&base);
    if base == "module.bazel" || base.ends_with(".module.bazel") {
        return FileType::Module;
    }
    if eaa4 && base == "repo.bazel" {
        return FileType::Repo;
    }
    if eaa4 && base == "vendor.bazel" {
        return FileType::Vendor;
    }
    let ext = base.rfind('.').map(|i| &base[i..]).unwrap_or("");
    match ext {
        ".bzl" => return FileType::Bzl,
        ".sky" => return FileType::Default,
        _ => {}
    }
    let stem = &base[..base.len() - ext.len()];
    if ext == ".build"
        || stem == "build"
        || stem.starts_with("build.")
        || (eaa4 && base.ends_with(".build.bazel"))
    {
        FileType::Build
    } else if ext == ".workspace" || stem == "workspace" || stem.starts_with("workspace.") {
        FileType::Workspace
    } else {
        FileType::Default
    }
}

/// A parsed file, its type and the buildtools commit it was parsed as, which
/// [`print`] and [`format_file`] reproduce too.
#[derive(Clone, Debug)]
pub struct BazelFile {
    pub file: File,
    pub ty: FileType,
    pub buildtools: Buildtools,
}

/// Parses `data` as the type [`file_type`] picks for `filename`, as `build.Parse`
/// at buildtools 2eb4fccefb52.
pub fn parse(filename: &str, data: &str) -> Result<BazelFile, ParseError> {
    parse_with(filename, data, Buildtools::default())
}

/// Parses `data` as the type [`file_type_with`] picks for `filename`, as
/// `build.Parse` at the `buildtools` commit.
pub fn parse_with(
    filename: &str,
    data: &str,
    buildtools: Buildtools,
) -> Result<BazelFile, ParseError> {
    parse_as_with(
        filename,
        data,
        file_type_with(filename, buildtools),
        buildtools,
    )
}

/// Parses `data` as a file of type `ty`, as `build.ParseBuild` and its siblings at
/// buildtools 2eb4fccefb52.
pub fn parse_as(filename: &str, data: &str, ty: FileType) -> Result<BazelFile, ParseError> {
    parse_as_with(filename, data, ty, Buildtools::default())
}

/// Parses `data` as a file of type `ty`, as `build.ParseBuild` and its siblings at
/// the `buildtools` commit.
pub fn parse_as_with(
    filename: &str,
    data: &str,
    ty: FileType,
    buildtools: Buildtools,
) -> Result<BazelFile, ParseError> {
    Ok(BazelFile {
        file: starlark_cst::parse_with(filename, data, buildtools)?,
        ty,
        buildtools,
    })
}

fn is_call_to(x: &Expr, names: &[&str]) -> bool {
    matches!(x, Expr::Call(c) if c.x.as_ident().is_some_and(|n| names.contains(&n)))
}

fn keyword_arg<'a>(call: &'a CallExpr, name: &str) -> Option<&'a Expr> {
    call.list.iter().find_map(|a| match a {
        Expr::Assign(a) if a.lhs.as_ident() == Some(name) => Some(&a.rhs),
        _ => None,
    })
}

/// Whether a `bazel_dep` is a dev dependency: absent is false, `True` is true, any
/// other expression is assumed true.
fn is_dev_dependency(call: &CallExpr) -> bool {
    match keyword_arg(call, "dev_dependency") {
        None => false,
        Some(Expr::Ident(i)) => i.name == "True",
        Some(_) => true,
    }
}

/// The module extension proxy a MODULE.bazel statement uses, and whether the
/// statement is a `use_repo`: `use_repo(proxy, ...)`, `proxy.tag(...)` or
/// `proxy = use_extension(...)`, where at eaa4d125 the proxy may carry a type
/// annotation.
fn used_extension_proxy(x: &Expr, buildtools: Buildtools) -> (String, bool) {
    match x {
        Expr::Call(call) => {
            if call.x.as_ident() == Some("use_repo") {
                let proxy = call.list.first().and_then(|a| a.as_ident()).unwrap_or("");
                return (proxy.to_string(), true);
            }
            if let Expr::Dot(d) = &call.x {
                return (d.x.as_ident().unwrap_or("").to_string(), false);
            }
            (String::new(), false)
        }
        Expr::Assign(a) => {
            let name = match &a.lhs {
                Expr::Ident(i) => &i.name,
                Expr::TypedIdent(t) if buildtools == Buildtools::AtEaa4d125 => &t.ident.name,
                _ => return (String::new(), false),
            };
            if is_call_to(&a.rhs, &["use_extension"]) {
                (name.to_string(), false)
            } else {
                (String::new(), false)
            }
        }
        _ => (String::new(), false),
    }
}

/// The MODULE.bazel statement grouping: runs of `bazel_dep`s of the same kind
/// (dev or not), a `bazel_dep` and the override of the same module, statements of
/// one module extension, and runs of `include`s print without blank lines.
fn module_keep_together(s1: &Expr, s2: &Expr, buildtools: Buildtools) -> bool {
    if let (Expr::Call(a), Expr::Call(b)) = (s1, s2)
        && is_call_to(s1, &["bazel_dep"])
        && is_call_to(s2, &["bazel_dep"])
    {
        return is_dev_dependency(a) == is_dev_dependency(b);
    }
    if let (Expr::Call(dep), Expr::Call(ov)) = (s1, s2)
        && is_call_to(s1, &["bazel_dep"])
        && ov
            .x
            .as_ident()
            .is_some_and(|n| tables::IS_MODULE_OVERRIDE.contains(&n))
        && let (Some(Expr::String(name)), Some(Expr::String(module))) =
            (keyword_arg(dep, "name"), keyword_arg(ov, "module_name"))
        && name.value == module.value
    {
        return true;
    }
    let (ext1, use_repo1) = used_extension_proxy(s1, buildtools);
    if !ext1.is_empty() {
        let (ext2, use_repo2) = used_extension_proxy(s2, buildtools);
        if ext1 == ext2 && (!use_repo1 || use_repo2) {
            return true;
        }
    }
    is_call_to(s1, &["include"]) && is_call_to(s2, &["include"])
}

/// MODULE.bazel prints `bazel_dep`, `use_repo` and `use_extension` calls on one line
/// exactly when the source did.
fn module_call_compact(call: &CallExpr) -> Option<bool> {
    let name = call.x.as_ident()?;
    if !matches!(name, "bazel_dep" | "use_repo" | "use_extension") {
        return None;
    }
    let start = call.x.span().0;
    let end = call.end.pos.advance(")");
    Some(start.line == end.line)
}

/// The printer options of a file type at buildtools 2eb4fccefb52.
pub fn print_options(ty: FileType) -> PrintOptions<'static> {
    print_options_with(ty, Buildtools::default())
}

/// The printer options of a file type at the `buildtools` commit.
pub fn print_options_with(ty: FileType, buildtools: Buildtools) -> PrintOptions<'static> {
    let mut opts = PrintOptions::new(ty.style());
    opts.buildtools = buildtools;
    if ty == FileType::Module {
        fn at_2eb4(a: &Expr, b: &Expr) -> bool {
            module_keep_together(a, b, Buildtools::At2eb4fcc)
        }
        fn at_eaa4(a: &Expr, b: &Expr) -> bool {
            module_keep_together(a, b, Buildtools::AtEaa4d125)
        }
        opts.keep_together = Some(match buildtools {
            Buildtools::At2eb4fcc => &at_2eb4,
            Buildtools::AtEaa4d125 => &at_eaa4,
        });
        opts.call_compact = Some(&module_call_compact);
    }
    opts
}

/// Prints a file without rewriting it, as `build.FormatWithoutRewriting` at the
/// commit the file was parsed as.
pub fn print(f: &BazelFile) -> String {
    starlark_cst::print_file(&f.file, &print_options_with(f.ty, f.buildtools))
}

/// Rewrites and prints a file with the default tables, as `build.Format` at the
/// commit the file was parsed as.
pub fn format_file(f: &mut BazelFile) -> String {
    Rewriter {
        buildtools: f.buildtools,
        ..Rewriter::default()
    }
    .rewrite(&mut f.file, f.ty);
    print(f)
}

/// An error from [`format`].
#[derive(Debug)]
pub enum FormatError {
    /// The input is not UTF-8.
    NotUtf8,
    Parse(ParseError),
}

impl std::fmt::Display for FormatError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FormatError::NotUtf8 => write!(f, "file is not UTF-8"),
            FormatError::Parse(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for FormatError {}

/// Formats a file the way buildtools 2eb4fccefb52's `build.Format` does after
/// `build.Parse`, choosing the file type from `path`.
pub fn format(path: &str, data: &[u8]) -> Result<Vec<u8>, FormatError> {
    format_with(path, data, Buildtools::default())
}

/// Formats a file the way the `buildtools` commit's `build.Format` does after
/// `build.Parse`, choosing the file type from `path`.
pub fn format_with(
    path: &str,
    data: &[u8],
    buildtools: Buildtools,
) -> Result<Vec<u8>, FormatError> {
    let text = std::str::from_utf8(data).map_err(|_| FormatError::NotUtf8)?;
    let mut f = parse_with(path, text, buildtools).map_err(FormatError::Parse)?;
    Ok(format_file(&mut f).into_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_types() {
        assert_eq!(file_type("a/BUILD"), FileType::Build);
        assert_eq!(file_type("BUILD.bazel"), FileType::Build);
        assert_eq!(file_type("foo.BUILD"), FileType::Build);
        assert_eq!(file_type("BUILD.in"), FileType::Build);
        assert_eq!(file_type("WORKSPACE.bzlmod"), FileType::Workspace);
        assert_eq!(file_type("MODULE.bazel"), FileType::Module);
        assert_eq!(file_type("deps.MODULE.bazel"), FileType::Module);
        assert_eq!(file_type("defs.bzl"), FileType::Bzl);
        assert_eq!(file_type("REPO.bazel"), FileType::Default);
        assert_eq!(file_type("x.star"), FileType::Default);
        assert_eq!(file_type("foo.BUILD.bazel"), FileType::Default);
        let eaa4 = |name| file_type_with(name, Buildtools::AtEaa4d125);
        assert_eq!(eaa4("REPO.bazel"), FileType::Repo);
        assert_eq!(eaa4("a/VENDOR.bazel"), FileType::Vendor);
        assert_eq!(eaa4("foo.BUILD.bazel"), FileType::Build);
        assert_eq!(eaa4("build.bzl"), FileType::Bzl);
        assert_eq!(eaa4("MODULE"), FileType::Default);
    }

    #[test]
    fn formats_a_build_file() {
        let out = format(
            "BUILD",
            b"cc_library(name='x',srcs=['b.cc','a.cc'],deps=['//foo:foo'])",
        )
        .unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "cc_library(\n    name = \"x\",\n    srcs = [\n        \"a.cc\",\n        \"b.cc\",\n    ],\n    deps = [\"//foo\"],\n)\n"
        );
    }
}
