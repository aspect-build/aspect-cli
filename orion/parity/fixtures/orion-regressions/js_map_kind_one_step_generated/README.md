# Generated rules one `map_kind` step from their kind are indexed and resolved

The root maps `ts_project` to `my_ts`, so the run writes `//:root` and `//a`
as `my_ts` rules, and `main.ts` imports `./a/lib`. Both engines read a
`my_ts` as a `ts_project`, so `//:root` depends on `//a`. Under a chain of
two steps aspect-gazelle neither indexes nor resolves them
(`js_map_kind_chain_generated_provider`, `js_map_kind_chain_generated_importer`).
