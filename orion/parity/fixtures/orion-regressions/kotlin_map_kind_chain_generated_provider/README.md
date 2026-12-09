# A generated Kotlin rule two `map_kind` steps down a chain provides its package

`lib/` maps `kt_jvm_library` to `my_kt` and `my_kt` to `my_kt2`, so the run
writes `//lib` as a `my_kt2`, and `app/Helper.kt` imports `x.lib.Lib`. Orion
indexes a generated rule through the language that generated it, as Gazelle
v2's meta-resolver does, so `//app` depends on `//lib`. A known difference
(docs/orion/plan.md, Known differences): aspect-gazelle reads `//lib` as a
`my_kt`, which no language indexes, and fails the run on an unknown kotlin
dependency. The expected output is Orion's.
