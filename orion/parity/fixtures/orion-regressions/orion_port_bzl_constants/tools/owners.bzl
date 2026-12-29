"""Owners of the repository's packages, shared by the Bazel macros and the BUILD generator."""

OWNERS = {
    "app": ["web-team"],
    "lib": ["core-team", "web-team"],
}

DEFAULT_OWNERS = ["core-team"]

def owners_of(pkg):
    return OWNERS.get(pkg, DEFAULT_OWNERS)
