# A first run under a chain of two `map_kind` steps

`a/` maps `ts_project` to `my_ts` and `my_ts` to `my_ts2`, and `b/`
`js_library` to `my_lib` and `my_lib` to `my_lib2`. Both engines write
`//a` as a `my_ts2` and `//b` as a `my_lib2`; `js_map_kind_chain_second_run`
runs again over this output.
