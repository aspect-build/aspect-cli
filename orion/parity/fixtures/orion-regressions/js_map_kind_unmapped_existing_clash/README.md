# An existing rule of a source kind a `map_kind` maps away clashes

`a/` maps `ts_project` to `my_ts`, and `//a` is a `ts_project`. A source kind
a directive maps is not one the collision check takes, so both engines fail
the run with a name clash.
