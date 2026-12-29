# Exact source paths, a source group of two matchers, and a query filter over package paths

`aspect_gazelle/paths.axl` gives its `configs` group two filters, `SourceFiles("config.json")`
and `SourceExtensions(".cfg")`, and runs a `RawQuery` with `filter = "*.test.js"` over its
scripts. The root's `generation_mode update_only` makes the files of `app/sub`, which has
no BUILD file, sources of `app`.

`SourceFiles` matches the exact path relative to the package, so `sub/config.json` is no
config while both `.cfg` files are. The query filter is a glob over the same path, so
`*.test.js` matches `main.test.js` and not `sub/deep.test.js`.

`paths.axl` is the port: `generate.match.paths` for the exact path, a list of matchers for
the group, and `generate.extract.raw(filter = "*.test.js")`, whose filter matches the
package path as the old one did.
