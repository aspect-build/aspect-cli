# The `bzl_library` of a file named `.bzl`

The root and `p/` each hold a file named `.bzl`, whose `bzl_library` has an
empty name, loading `//p:a.bzl`. The skylib plugin reads the repository and
package of the rule it resolves from Gazelle's label value, which it never
parses, so each gets its dep on `//p:a` although a label parser refuses the
label `//p:` that names the rule.

`p/b.bzl` loads `:.bzl`, and `q/b.bzl` loads `//:.bzl` and `//p:.bzl`, so
their deps name the empty-named rules: Gazelle writes a label value relative
to the loading package without parsing it, as `:` within `p/` and as `//:`
and `//p:` from `q/`.
