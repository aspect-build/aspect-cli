//! Bazel's Starlark dialect on top of `starlark-cst`: file types, the rewrite pass,
//! labels, formatting profiles, and [`format`], which is byte-identical to
//! buildtools' `build.Format` (github.com/bazelbuild/buildtools, Apache 2.0; see
//! NOTICE for the commits).
//!
//! `build.Format` is a rewrite (see [`rewrite()`]) followed by printing in the
//! layout of the file type. What it does at a given buildtools commit is a
//! [`Profile`]: the mechanism features it enables, its file-name to file-type
//! and file-type to layout mappings, its rewrites and their file-type scopes,
//! the statements each file type keeps together (in MODULE.bazel, a
//! `bazel_dep` and its override, an extension and its `use_repo`), the calls it
//! prints on one line when the source did, and its rule tables. Every function
//! here takes the profile to format with, as a [`Profile`] (or one that keeps
//! it with a parsed file, an [`IntoProfile`]), or a [`Buildtools`] commit, which
//! names its builtin profile;
//! the functions without `_with` use buildtools 2eb4fccefb52's (the Gazelle v2
//! reference's). [`profiles`] holds the builtin profiles.

mod gosort;
mod grouping;
pub mod labels;
pub mod profile;
pub mod profiles;
#[rustfmt::skip]
mod profiles_generated;
mod rewrite;

use std::sync::Arc;

pub use profile::{IntoProfile, Profile, ProfileSpec, Tables, TablesSpec};
pub use rewrite::{Rewrite, rewrite, sort_load_args};
pub use starlark_cst;
pub use starlark_cst::Buildtools;
use starlark_cst::{File, ParseError, PrintOptions, Style};

/// The kind of Starlark file, which a profile maps to rewrites and a layout.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum FileType {
    /// Generic Starlark.
    Default,
    /// BUILD files.
    Build,
    /// WORKSPACE files.
    Workspace,
    /// `.bzl` files.
    Bzl,
    /// MODULE.bazel and `*.MODULE.bazel` files.
    Module,
    /// REPO.bazel files.
    Repo,
    /// VENDOR.bazel files.
    Vendor,
}

impl FileType {
    pub const ALL: [FileType; 7] = [
        FileType::Default,
        FileType::Build,
        FileType::Workspace,
        FileType::Bzl,
        FileType::Module,
        FileType::Repo,
        FileType::Vendor,
    ];

    /// The file type's name in profiles: buildtools' `Type<Name>`, lowercased.
    pub fn name(self) -> &'static str {
        match self {
            FileType::Default => "default",
            FileType::Build => "build",
            FileType::Workspace => "workspace",
            FileType::Bzl => "bzl",
            FileType::Module => "module",
            FileType::Repo => "repo",
            FileType::Vendor => "vendor",
        }
    }

    pub fn from_name(name: &str) -> Option<FileType> {
        FileType::ALL.into_iter().find(|t| t.name() == name)
    }
}

/// The file type buildtools 2eb4fccefb52's `build.Parse` picks for a file name.
pub fn file_type(filename: &str) -> FileType {
    file_type_with(filename, Buildtools::default())
}

/// The file type `profile` maps a file name to (see [`Profile::file_type`]).
pub fn file_type_with(filename: &str, profile: impl AsRef<Profile>) -> FileType {
    profile.as_ref().file_type(filename)
}

/// A parsed file, its type and the profile it was parsed with, which [`print`]
/// and [`format_file`] use too.
#[derive(Clone, Debug)]
pub struct BazelFile {
    pub file: File,
    pub ty: FileType,
    pub profile: Arc<Profile>,
}

/// Parses `data` as the type [`file_type`] picks for `filename`, as `build.Parse`
/// at buildtools 2eb4fccefb52.
pub fn parse(filename: &str, data: &str) -> Result<BazelFile, ParseError> {
    parse_with(filename, data, Buildtools::default())
}

/// Parses `data` as the type `profile` maps `filename` to, with its features.
pub fn parse_with(
    filename: &str,
    data: &str,
    profile: impl IntoProfile,
) -> Result<BazelFile, ParseError> {
    let profile = profile.into_profile();
    let ty = profile.file_type(filename);
    parse_as_with(filename, data, ty, profile)
}

/// Parses `data` as a file of type `ty`, as `build.ParseBuild` and its siblings at
/// buildtools 2eb4fccefb52.
pub fn parse_as(filename: &str, data: &str, ty: FileType) -> Result<BazelFile, ParseError> {
    parse_as_with(filename, data, ty, Buildtools::default())
}

/// Parses `data` as a file of type `ty` with `profile`'s features.
pub fn parse_as_with(
    filename: &str,
    data: &str,
    ty: FileType,
    profile: impl IntoProfile,
) -> Result<BazelFile, ParseError> {
    let profile = profile.into_profile();
    Ok(BazelFile {
        file: starlark_cst::parse_with(filename, data, profile.features)?,
        ty,
        profile,
    })
}

/// Prints `file` as a file of type `ty` under `profile`, without rewriting it.
pub fn print_with(file: &File, ty: FileType, profile: &Profile) -> String {
    let rules = profile.print_rules(ty);
    let opts = PrintOptions {
        style: profile.style(ty),
        features: profile.features,
        rules: Some(&rules),
    };
    starlark_cst::print_file(file, &opts)
}

/// Prints a file without rewriting it, as `build.FormatWithoutRewriting` with the
/// profile the file was parsed with.
pub fn print(f: &BazelFile) -> String {
    print_with(&f.file, f.ty, &f.profile)
}

/// Rewrites and prints a file with the profile it was parsed with, as
/// `build.Format`.
pub fn format_file(f: &mut BazelFile) -> String {
    rewrite(&mut f.file, f.ty, &f.profile);
    print(f)
}

/// The layout of a file type under buildtools 2eb4fccefb52's profile.
pub fn style(ty: FileType) -> Style {
    Buildtools::default().as_ref().style(ty)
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

/// Formats a file under `profile`, choosing the file type from `path`, as
/// `build.Format` after `build.Parse` at the profile's commit.
pub fn format_with(
    path: &str,
    data: &[u8],
    profile: impl AsRef<Profile>,
) -> Result<Vec<u8>, FormatError> {
    let profile = profile.as_ref();
    let text = std::str::from_utf8(data).map_err(|_| FormatError::NotUtf8)?;
    let ty = profile.file_type(path);
    let mut file =
        starlark_cst::parse_with(path, text, profile.features).map_err(FormatError::Parse)?;
    rewrite(&mut file, ty, profile);
    Ok(print_with(&file, ty, profile).into_bytes())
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
        assert_eq!(file_type(""), FileType::Default);
        assert_eq!(file_type("BUILD.oss"), FileType::Build);
        assert_eq!(file_type("build.sky"), FileType::Default);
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
