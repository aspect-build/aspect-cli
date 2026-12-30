"""Rust rule defaults.

Release (`-c opt`) builds compile every first-party crate at opt-level 3 with one
codegen unit and `panic=abort`, except proc macros: they run inside rustc, which
reports a proc macro's panic as a compile error only if it unwinds, and the exec
configuration that builds them is `-c opt` by default. Other modes take the
compilation mode's defaults, as the external `@crates` do, so test builds don't
optimize a large crate such as `axl-runtime` on a single LLVM thread.

Binaries and tests link with `-Wno-unused-command-line-argument`. The hermetic
LLVM toolchain's link flags (`-pthread`, `-rtlib=compiler-rt`,
`--unwindlib=none`, `-no-pie`) go unused when rustc drives the link, and rustc's
`linker_messages` lint turns each note clang prints about them into a warning.
"""

load("@aspect_bazel_lib//lib:expand_template.bzl", _expand_template = "expand_template")
load("@rules_rust//rust:defs.bzl", _rust_binary = "rust_binary", _rust_library = "rust_library", _rust_proc_macro = "rust_proc_macro", _rust_test = "rust_test")

_LINK_FLAGS = ["-Clink-arg=-Wno-unused-command-line-argument"]

def rust_binary(name, rustc_env_files = [], version_key = "", crate_features = [], release_rustc_flags = ["-Cstrip=symbols"], **kwargs):
    """
    Macro for rust_binary defaults.

    Args:
        name: Name of the rust_binary target
        rustc_env_files: Additional env files to pass to the rust compiler
        version_key: Stamp key to use for version replacement at compile time
        crate_features: Create features to enable for the binary target
        release_rustc_flags: Flags appended only in release (`-c opt`) builds.
            Defaults to stripping symbols. A debug-symbol variant of a binary
            overrides this with `-Cstrip=none` (plus whatever else it needs) so
            the two variants differ only by these flags.
        **kwargs: Additional args to pass to rust_binary
    """

    if version_key != None:
        rustc_env_file = "{}_rustc_env_file".format(name)
        _expand_template(
            name = "{}_env_file".format(name),
            out = rustc_env_file,
            stamp_substitutions = {"0.0.0-dev": "{{%s}}" % (version_key)},
            template = [
                "CARGO_PKG_VERSION=0.0.0-dev",
            ],
        )
        rustc_env_files = rustc_env_files + [rustc_env_file]

    _rust_binary(
        name = name,
        rustc_env_files = rustc_env_files,
        rustc_flags = select({
            "//bazel/release:is_opt": [
                "-Ccodegen-units=1",
                "-Copt-level=3",
                "-Cpanic=abort",
            ] + release_rustc_flags,
            "//conditions:default": [],
        }) + _LINK_FLAGS,
        crate_features = crate_features + ["bazel"],
        **kwargs,
    )

def rust_test(name, crate_features = [], **kwargs):
    _rust_test(
        name = name,
        crate_features = crate_features + ["bazel"],
        rustc_flags = ["-Copt-level=0"] + _LINK_FLAGS,
        **kwargs,
    )

def rust_library(name, rustc_env_files = [], version_key = "", crate_features = [], **kwargs):
    """
    Macro for rust_library defaults.

    Args:
        name: Name of the rust_library target
        rustc_env_files: Additional env files to pass to the rust compiler
        version_key: Stamp key to use for version replacement at compile time
        crate_features: Create features to enable for the library target
        **kwargs: Additional args to pass to rust_library
    """
    stamp = 0
    if version_key != None:
        rustc_env_file = "{}_rustc_env_file".format(name)
        _expand_template(
            name = "{}_env_file".format(name),
            out = rustc_env_file,
            stamp_substitutions = {"0.0.0-dev": "{{%s}}" % (version_key)},
            template = [
                "CARGO_PKG_VERSION=0.0.0-dev",
            ],
        )
        stamp = -1  # workaround https://github.com/bazelbuild/rules_rust/pull/3503
        rustc_env_files = rustc_env_files + [rustc_env_file]
    _rust_library(
        name = name,
        rustc_env_files = rustc_env_files,
        rustc_flags = select({
            "//bazel/release:is_opt": [
                "-Ccodegen-units=1",
                "-Copt-level=3",
                "-Cpanic=abort",
                "-Cstrip=symbols",
            ],
            "//conditions:default": [],
        }),
        crate_features = crate_features + ["bazel"],
        stamp = stamp,
        **kwargs,
    )

def rust_proc_macro(name, crate_features = [], **kwargs):
    """
    Macro for rust_proc_macro defaults.

    Args:
        name: Name of the rust_proc_macro target
        crate_features: Create features to enable for the target
        **kwargs: Additional args to pass to rust_proc_macro
    """
    _rust_proc_macro(
        name = name,
        rustc_flags = select({
            "//bazel/release:is_opt": [
                "-Ccodegen-units=1",
                "-Copt-level=3",
                "-Cstrip=symbols",
            ],
            "//conditions:default": [],
        }),
        crate_features = crate_features + ["bazel"],
        **kwargs,
    )
