# A constants file whose macros use Bazel's globals

`tools/owners.bzl` holds the owners `owners.axl` reads, and a macro of the repository's
Bazel code that calls `native.filegroup`. The language loads the file by its label,
`//tools:owners.bzl`, and the file loads `//tools:teams.bzl` the same way. In a `.bzl`
file each Bazel global is a stand-in that fails only when called, so the file loads for
its constants and the generator's output is that of `orion-regressions/orion_port_bzl_constants`.
aspect-gazelle refused to load such a file (`undefined: native`) and ran without the
extension.
