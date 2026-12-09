# An ambiguous Kotlin import with a provider two `map_kind` steps down a chain

`lib/` maps `kt_jvm_library` to `my_kt` and `my_kt` to `my_kt2`, so the run
writes `//lib`, with `Lib.kt` in package `x.lib`, as a `my_kt2`; `other/Other.kt`
is in package `x.lib` too, and `app/Helper.kt` imports `x.lib.Other`. Orion
indexes a generated rule through the language that generated it, as Gazelle
v2's meta-resolver does, so both `//lib` and `//other` provide `x.lib`, and the
run fails on the ambiguous import, as both engines do with one step
(`kotlin_map_kind_one_step_generated_ambiguous`). The error names the
`gazelle:resolve` directive that fixes it
(`kotlin_map_kind_chain_generated_ambiguous_resolved`). A known difference
(docs/orion/plan.md, Known differences): aspect-gazelle reads `//lib` as a
`my_kt`, which no language indexes, so only `//other` provides `x.lib`, and it
gives `//app` `deps = ["//other"]`. The expected output is Orion's.
