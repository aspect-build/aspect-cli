# A second run under a chain of two `map_kind` steps

`js_map_kind_chain_first_run`'s output, with the root's import of `./a/lib`
of `js_map_kind_chain_generated_provider`: `//a` is a `my_ts2` under `map_kind
ts_project my_ts` and `map_kind my_ts my_ts2`, and `//b` a `my_lib2` under
`map_kind js_library my_lib` and `map_kind my_lib my_lib2`. The collision
check takes an existing rule of any kind the chain renames a source kind to,
so the run changes nothing. A known difference (docs/orion/plan.md, Known
differences): aspect-gazelle takes only the first step, `my_ts` and `my_lib`,
and fails the run on its own output with a name clash. The expected output is
Orion's.
