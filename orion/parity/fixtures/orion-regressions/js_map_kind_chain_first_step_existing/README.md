# An existing rule of the first step of a `map_kind` chain

`a/` maps `ts_project` to `my_ts` and `my_ts` to `my_ts2`, and `//a` is a
`my_ts`. Both engines take it as the rule they generate there, and the merge
renames it `my_ts2`.
