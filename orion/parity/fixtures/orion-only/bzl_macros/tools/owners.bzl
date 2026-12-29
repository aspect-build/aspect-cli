"""Owners of the repository's packages, shared by the Bazel macros and the BUILD generator."""

load("//tools:teams.bzl", "CORE", "WEB")

OWNERS = {
    "app": [WEB],
    "lib": [CORE, WEB],
}

DEFAULT_OWNERS = [CORE]

def owners_of(pkg):
    return OWNERS.get(pkg, DEFAULT_OWNERS)

def owned_filegroup(name, srcs):
    """A macro of the repository's Bazel code, which the generator never calls."""
    native.filegroup(name = name, srcs = srcs, tags = ["owners=" + ",".join(owners_of(native.package_name()))])
