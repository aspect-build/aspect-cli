# A BUILD file the run regenerates does not keep its ancestor's package_json library

`child` has no tsconfig.json any more, so it generates no `ts_config`, but
its BUILD file still has one that depends on `//:package_json`. The run
regenerates `child`, so the root reads its need from what `child` generates,
not from the stale rule, and generates no `package_json` library.
