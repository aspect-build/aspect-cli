# A key that names two groups

At the root, `{dirname}_unit` is the renamed tests group, which
`ts_project:{dirname}_unit` maps. In `pkg` the name is a custom group's, and
mapping it with the same key would replace the root's mapping of the tests
group in the core, which keys mappings by the key as written, so the run
fails. An Orion-only feature (docs/orion/plan.md, Group map_kind); the
expected output is Orion's.
