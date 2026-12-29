#!/usr/bin/env bash
# Fails unless every toolchains.toolchain(version) in MODULE.bazel, the channel
# in rust-toolchain.toml and the workspace rust-version in Cargo.toml name the
# same Rust, so cargo builds here with the Rust that Bazel builds with.
# Usage: rust_version_test.sh MODULE.bazel rust-toolchain.toml Cargo.toml
set -euo pipefail

module_versions=$(awk '/^toolchains\.toolchain\(/ { t = 1 } t && /^ *version = "/ { split($0, a, "\""); print a[2] } t && /^\)/ { t = 0 }' "$1" | sort -u)
toolchain_channel=$(sed -n 's/^channel = "\(.*\)"$/\1/p' "$2")
cargo_rust_version=$(sed -n 's/^rust-version = "\(.*\)"$/\1/p' "$3")

if [[ -z "$module_versions" || -z "$toolchain_channel" || -z "$cargo_rust_version" ]]; then
    echo "FAIL: could not read a Rust version: MODULE.bazel '$module_versions', rust-toolchain.toml '$toolchain_channel', Cargo.toml '$cargo_rust_version'" >&2
    exit 1
fi
if [[ "$module_versions" != "$toolchain_channel" || "$cargo_rust_version" != "$toolchain_channel" ]]; then
    echo "FAIL: Rust versions differ: MODULE.bazel $(echo "$module_versions" | paste -sd, -), rust-toolchain.toml $toolchain_channel, Cargo.toml $cargo_rust_version. Set them all to the same version." >&2
    exit 1
fi
echo "PASS: Rust $toolchain_channel everywhere"
