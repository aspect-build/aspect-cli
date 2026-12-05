# Generated Kotlin rules one `map_kind` step from their kind are indexed and resolved

The root maps `kt_jvm_library` to `my_kt`, so the run writes `//app` and
`//lib` as `my_kt` rules, and `app/Helper.kt` imports `x.lib.Lib`. Both
engines read a `my_kt` as a `kt_jvm_library`, so `//app` depends on `//lib`.
Under a chain of two steps aspect-gazelle neither indexes nor resolves them
(`kotlin_map_kind_chain_generated_provider`,
`kotlin_map_kind_chain_generated_importer`).
