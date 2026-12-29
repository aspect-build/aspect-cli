# A constants file of the repository's Bazel code, loaded by an extension

`aspect_gazelle/owners.axl` loads `owners_of` from `//tools:owners.bzl`, a `.bzl` file
the repository's macros could load too, and lists each package's owners with it.

`owners.axl` is the port: `load("tools/owners.bzl", "owners_of")` names the file by its
path from the module root, and the file loads as AXL. A `.bzl` file that names one of
Bazel's own globals (`rule`, `native`, `select`, ...) fails to load, naming the file
and the global.
