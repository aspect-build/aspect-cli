# A mapped rule in a directory only indexed

The run regenerates `app` only. Its test imports `lib_mapped/lib.ts`, which
the existing `my_lib` of `lib_mapped`, mapped from the library group with
`map_kind ts_project:{dirname} my_lib`, provides; the directory is only
indexed, and the core reads `my_lib` as the `ts_project` the key qualifies,
so JS indexes it and `app_tests` depends on it. An Orion-only feature
(docs/orion/plan.md, Group map_kind); the expected output is Orion's.
