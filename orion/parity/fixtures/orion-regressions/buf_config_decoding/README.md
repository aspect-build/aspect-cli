# buf config decoding

rules_buf decodes a `buf.yaml` as JSON when it is a JSON document, with Go's
`encoding/json`, and otherwise, or when a JSON value has the wrong type for its
field, with yaml.v3 over what JSON set:

- the root matches `Version`, `MODULES`, `Path` and `pAtH` case-insensitively; a
  later `Modules` decodes into the list `MODULES` set, keeping `a` as the first
  module's path, adding its `x` excludes, and dropping `b`;
- `v` matches `verſion` (Go folds `ſ` onto `s`) and `BUILD`, so `v/skip` is excluded;
- `w`'s `"version": 1` is the wrong type for JSON, so the YAML decoding sets
  `version` to `1` over JSON's `v2`, and `m` is no module root;
- `t`'s trailing comma is not JSON, so YAML, whose keys match exactly, reads no
  field and `t` is a v1 module root;
- `e`'s `5` and `null` modules are empty ones under JSON, so `e` is a module root
  and `e/m` keeps its prefix and logs the mismatch;
- `n` is YAML, which drops a null module, so `n` is no module root;
- `d`'s second `build` decodes into what the first set, so `d/skip` stays excluded;
- `r`'s first `version` is the wrong type for JSON, so YAML decodes the file and
  refuses its repeated `version`: the config is logged and ignored, and `r/m` is no
  module root;
- `s`'s `Modules` shortens the list `modules` set, and `MODULES` lengthens it again
  over the array Go's decoder kept, so its second module is `b` again: `s/c` and `s/b`
  are module roots, `s/a` is not;
- `g`'s `BUILD` nulls keep the elements the earlier lists left, so its excludes are
  `x` and `q`, and only `g/q1` is excluded;
- `u`'s lone surrogate escape `\ud800` is U+FFFD to Go, so the file is JSON and
  `u/skip` is excluded;
- `f`'s `1.5` and `l`'s `18446744073709551616` are the wrong type for `build`, and
  `k`'s `2.5` for a module, under JSON and YAML alike: the config is logged and
  ignored, so `f`, `k`, `k/m` and `l` are no module roots;
- `o`'s `1.5` and `q`'s `18446744073709551615` are the wrong type for `name`, so YAML
  decodes the file and refuses its repeated `build`: `o/skip` and `q/skip` are not
  excluded;
- `y`'s second `build` is an object whose one key is serde_json's number token,
  which Go reads as an object with an unknown field, so `y/skip` stays excluded.

The expected output is from a Gazelle 0.54 binary with the proto and rules_buf
v0.6.1 languages, in that order, as rules_buf's own suite builds it; no pinned
reference binary has rules_buf v0.6.1 yet.
