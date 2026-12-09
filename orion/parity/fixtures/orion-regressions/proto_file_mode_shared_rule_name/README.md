# Two proto files that would generate one rule name

Under `# gazelle:proto file`, `x/` holds `a.v1.proto` and `b.v1.proto`, whose
names both end in the identifier `v1`, so both would generate `proto_library`
`v1_proto`. A known difference (docs/orion/plan.md, Known differences): Gazelle
generates a rule for each under the one name, in an order that varies between
runs, which Bazel rejects. Orion fails the run with `proto/duplicate-rule` and
writes nothing, naming both files and the rule, and asking to rename one. The
expected output is Orion's. `proto_file_mode_distinct_rule_names` is the same
tree with `b.v2.proto`, where both generate `v1_proto` and `v2_proto`.
