//! Bazel's Starlark dialect on top of `starlark-cst`: file types, the rewrite pass
//! and rule tables, labels, and [`format`], which is byte-identical to buildtools'
//! `build.Format` (github.com/bazelbuild/buildtools, Apache 2.0; see NOTICE for the
//! commit).
//!
//! `build.Format` is a rewrite (see [`Rewriter`]) followed by printing in the layout
//! of the file type: the declarative layout for BUILD, WORKSPACE and MODULE.bazel
//! files, the default layout for `.bzl` and other Starlark files. MODULE.bazel files
//! also keep related statements (a `bazel_dep` and its override, an extension and
//! its `use_repo`) together and print `bazel_dep`, `use_repo` and `use_extension`
//! calls on one line when the source did.

mod gosort;
pub mod labels;
mod rewrite;
pub mod tables;

pub use rewrite::{Rewriter, sort_load_args};
pub use starlark_cst;
use starlark_cst::{CallExpr, Expr, File, ParseError, PrintOptions, Style};

/// The kind of Starlark file, which selects the rewrites and the layout.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FileType {
    /// Generic Starlark, including REPO.bazel and VENDOR.bazel files.
    Default,
    /// BUILD files.
    Build,
    /// WORKSPACE files.
    Workspace,
    /// `.bzl` files.
    Bzl,
    /// MODULE.bazel and `*.MODULE.bazel` files.
    Module,
}

impl FileType {
    /// The layout this file type prints in.
    pub fn style(self) -> Style {
        match self {
            FileType::Build | FileType::Workspace | FileType::Module => Style::Declarative,
            FileType::Default | FileType::Bzl => Style::Default,
        }
    }
}

/// The file type buildtools' `build.Parse` picks for a file name: `BUILD`,
/// `BUILD.bazel`, `*.BUILD` and `BUILD.*` are BUILD files, `WORKSPACE` and its
/// variants WORKSPACE files, `MODULE.bazel` and `*.MODULE.bazel` module files and
/// `*.bzl` `.bzl` files (all ignoring case and a trailing `.oss`); everything else,
/// including the empty name, is generic Starlark.
pub fn file_type(filename: &str) -> FileType {
    if filename.is_empty() {
        return FileType::Default;
    }
    let base = filename
        .rsplit('/')
        .next()
        .unwrap_or(filename)
        .to_lowercase();
    let base = base.strip_suffix(".oss").unwrap_or(&base);
    if base == "module.bazel" || base.ends_with(".module.bazel") {
        return FileType::Module;
    }
    let ext = base.rfind('.').map(|i| &base[i..]).unwrap_or("");
    match ext {
        ".bzl" => return FileType::Bzl,
        ".sky" => return FileType::Default,
        _ => {}
    }
    let stem = &base[..base.len() - ext.len()];
    if ext == ".build" || stem == "build" || stem.starts_with("build.") {
        FileType::Build
    } else if ext == ".workspace" || stem == "workspace" || stem.starts_with("workspace.") {
        FileType::Workspace
    } else {
        FileType::Default
    }
}

/// A parsed file and its type.
#[derive(Clone, Debug)]
pub struct BazelFile {
    pub file: File,
    pub ty: FileType,
}

/// Parses `data` as the type [`file_type`] picks for `filename`, as `build.Parse`.
pub fn parse(filename: &str, data: &str) -> Result<BazelFile, ParseError> {
    parse_as(filename, data, file_type(filename))
}

/// Parses `data` as a file of type `ty`, as `build.ParseBuild` and its siblings.
pub fn parse_as(filename: &str, data: &str, ty: FileType) -> Result<BazelFile, ParseError> {
    Ok(BazelFile {
        file: starlark_cst::parse(filename, data)?,
        ty,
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
/// `proxy = use_extension(...)`.
fn used_extension_proxy(x: &Expr) -> (String, bool) {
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
            let Some(name) = a.lhs.as_ident() else {
                return (String::new(), false);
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
fn module_keep_together(s1: &Expr, s2: &Expr) -> bool {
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
    let (ext1, use_repo1) = used_extension_proxy(s1);
    if !ext1.is_empty() {
        let (ext2, use_repo2) = used_extension_proxy(s2);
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

/// The printer options of a file type.
pub fn print_options(ty: FileType) -> PrintOptions<'static> {
    let mut opts = PrintOptions::new(ty.style());
    if ty == FileType::Module {
        opts.keep_together = Some(&module_keep_together);
        opts.call_compact = Some(&module_call_compact);
    }
    opts
}

/// Prints a file without rewriting it, as `build.FormatWithoutRewriting`.
pub fn print(f: &BazelFile) -> String {
    starlark_cst::print_file(&f.file, &print_options(f.ty))
}

/// Rewrites and prints a file with the default tables, as `build.Format`.
pub fn format_file(f: &mut BazelFile) -> String {
    Rewriter::default().rewrite(&mut f.file, f.ty);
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

/// Formats a file the way buildtools' `build.Format` does after `build.Parse`,
/// choosing the file type from `path`.
pub fn format(path: &str, data: &[u8]) -> Result<Vec<u8>, FormatError> {
    let text = std::str::from_utf8(data).map_err(|_| FormatError::NotUtf8)?;
    let mut f = parse(path, text).map_err(FormatError::Parse)?;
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
