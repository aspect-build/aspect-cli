# An include of a header in a non-ASCII package

`café/` holds `a.h`, which `app/main.cc` includes. gazelle_cc reads the
label of the rule the index finds as Gazelle's label value, which it never
parses, so `app` depends on `//café` although a label parser refuses the
package.
