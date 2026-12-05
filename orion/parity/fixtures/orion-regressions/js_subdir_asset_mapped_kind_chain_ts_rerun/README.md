# A second run over a subdirectory's file under a chain of two map_kind steps

`js_subdir_asset_mapped_kind_chain_ts`'s output as input: `imgs` and `//:root`
are `my_ts2` rules under `map_kind ts_project my_ts` and `map_kind my_ts
my_ts2`. The collision check takes an existing rule of any kind the chain
renames `ts_project` to, so `//:root` is the rule the run generates there, and
the run changes nothing. A known difference (docs/orion/plan.md, Known
differences): aspect-gazelle takes only the first step, `my_ts`, and fails the
run on its own output with a name clash. The expected output is Orion's.
