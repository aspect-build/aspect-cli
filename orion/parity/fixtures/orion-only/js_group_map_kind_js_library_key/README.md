# A js_library group key

A group maps with the `ts_project:<group>` key, which covers the group
whether it is generated as `ts_project` or as `js_library`, so a
`js_library:<group>` key fails the run, naming the key to use. An Orion-only
feature (docs/orion/plan.md, Group map_kind); the expected output is Orion's.
