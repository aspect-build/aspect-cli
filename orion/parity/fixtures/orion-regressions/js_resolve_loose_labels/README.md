# js_resolve and js_visibility take every label Gazelle parses

Gazelle's `label.Parse` accepts a repository alone (`@foo` is `@foo//:foo`)
and a relative name holding a `/` (`/bar` is `:/bar`), and
aspect-gazelle prints each in its shortest form: `@foo`, `:/bar`,
`@baz` for `@baz//:baz`, `@@qux//:qux` for `@@qux` and `@@c//d` for
`@@c//d:d`.
