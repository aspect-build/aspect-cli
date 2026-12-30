# A non-ASCII .bzl file name

`pkg/ünïcode.bzl` loads `:defs.bzl`. The skylib plugin names its
`bzl_library` after the file and resolves the load from the rule's own
package, which it reads from Gazelle's label of the rule, so the non-ASCII
name, which a label parser refuses, does not stop the dependency resolving.
