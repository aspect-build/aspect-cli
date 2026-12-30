# Two proto packages that would generate one rule name

Under `# gazelle:proto package`, `x/` holds the package `example.x` (`a.proto`,
`b.proto`) and an empty `empty.proto`, which has no package statement and so
forms a second package. Both would generate `proto_library` `x_proto`. A known
difference (docs/orion/plan.md, Known differences): Gazelle generates a rule
for each under the one name and merges one of them, picked by Go map
iteration, into the existing `x_proto`, so from run to run the rule holds one
package's files or the other's. Orion fails the run with
`proto/duplicate-rule` and writes nothing, naming both packages, their files
and the rule, and how to tell them apart. The expected output is Orion's.
`proto_package_mode_one_package` is the same tree without `empty.proto`, where
both leave the rule as it is.
