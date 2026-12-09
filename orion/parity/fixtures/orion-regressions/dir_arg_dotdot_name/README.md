# A directory argument whose name starts with `..`

The run is given the directory argument `..foo`, a directory of the repository
holding `x.bzl`. A known difference (docs/orion/plan.md, Known differences):
Gazelle takes any argument whose path from the repository root starts with
`..` to be outside it, so it fails with `..foo: not a subdirectory of repo
root`. Orion rejects only a path that leaves the root (`..` or a path starting
with `../`), so it updates `..foo`. The expected output is Orion's.
`dir_arg_parent` is the argument `..`, which both reject.
