"""Owners of the repository's packages, shared by the Bazel macros and the BUILD generator."""

load("//tools:teams.bzl", "CORE", "WEB")

OWNERS = {
    "app": [WEB],
    "lib": [CORE, WEB],
}

DEFAULT_OWNERS = [CORE]

def owners_of(pkg):
    return OWNERS.get(pkg, DEFAULT_OWNERS)
