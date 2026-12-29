# Labels as attribute values in a non-ASCII package

`aspect_gazelle/checks.axl` adds an `x_lib` in `café` and `café/naïve` whose
attributes are `aspect.Label` values of the directory's own package, of the other
package, of the root and of another repository. aspect-gazelle writes each label
relative to the directory, as Gazelle label values it never parses, so the
non-ASCII package names are no obstacle. `checks.axl` is the port: it writes each
label with `labels.relative(labels.new(repo, pkg, name), "", ctx.rel)`, which
takes any character in the package.
