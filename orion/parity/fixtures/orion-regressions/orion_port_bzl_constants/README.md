# A constants file of the repository's Bazel code, loaded by an extension

`aspect_gazelle/owners.axl` loads `owners_of` from `//tools:owners.bzl`, a `.bzl` file
the repository's macros could load too, and lists each package's owners with it.

`tools/owners.bzl` loads its team names from `//tools:teams.bzl`.

`owners.axl` is the port: the same `load("//tools:owners.bzl", "owners_of")`, a label
of the repository, whose root the module's root is, and the file loads as AXL, its own
label load included. A `.bzl` file's Bazel globals (`rule`, `native`, `select`, ...)
are stand-ins that fail when called (see `orion-only/bzl_macros`).
