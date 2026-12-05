# A group mapped to another kind JS generates

A group's rule has `ts_project`'s or `js_library`'s shape, so mapping it to
another kind the JS language generates (`js_library` here) fails the run;
`ts_project` alone is allowed, as the reset. An Orion-only feature
(docs/orion/plan.md, Group map_kind); the expected output is Orion's.
