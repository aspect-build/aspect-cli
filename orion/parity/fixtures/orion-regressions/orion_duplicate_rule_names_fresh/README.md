# Two generated rules of one name appended to one package

The extension of `orion_duplicate_rule_names` in a package with no rule either
generated rule matches: both are appended, so `fresh/BUILD.bazel` holds two rules
named `run`, which Bazel rejects. A known difference (docs/orion/plan.md, Known
differences): the reference writes the file and exits 0, its index only warning about
the duplicate label; Orion writes the same file and reports
`tool_runners/duplicate-rule` at severity failing, naming the package, the name and
the kinds, so the run exits 1. The expected output is Orion's.
