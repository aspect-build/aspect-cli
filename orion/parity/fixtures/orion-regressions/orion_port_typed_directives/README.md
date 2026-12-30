# Number, `[]string` and bool properties

`aspect_gazelle/bundles.axl` declares three properties and writes them on a `bundle` per
directory:

- `bundle_shards`, a `number`: the root's `3` reaches `app` and `app/sub`, `lib` sets `12`.
- `bundle_tags`, a `[]string`: each line is one value, spaces kept (`first tag`); a
  directory's own lines replace the ones it inherits (`app`), and a line with no value
  is the empty string (`lib`).
- `bundle_strict`, a `bool`: true only for the value `true`, so the root's `True` is
  false and `app`'s `true` is true.

`bundles.axl` is the port: `generate.directive.int`, `generate.directive.lines` and
`generate.directive.bool(true_values = ["true"])`. Without `true_values`, the bool
directive reads Go's `strconv.ParseBool` spellings, where `True` is true.
