# A generated Kotlin rule two `map_kind` steps down a chain is resolved

`app/` maps `kt_jvm_library` to `my_kt` and `my_kt` to `my_kt2`, so the run
writes `//app` as a `my_kt2`; `Helper.kt` imports `x.lib.Lib`, which `//lib`
provides. Orion resolves a generated rule through the language that
generated it, as Gazelle v2's meta-resolver does, so `//app` depends on
`//lib`. A known difference (docs/orion/plan.md, Known differences):
aspect-gazelle reads `//app` as a `my_kt`, which no language resolves, so
`//app` gets no `deps`. The expected output is Orion's.
