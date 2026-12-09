# An ambiguous Kotlin import with a provider one `map_kind` step from its kind

`kotlin_map_kind_chain_generated_ambiguous` with one step: `lib/` maps
`kt_jvm_library` to `my_kt`. Both engines read the `my_kt` as a
`kt_jvm_library`, so `//lib` and `//other` both provide `x.lib`, and both fail
the run on `app/Helper.kt`'s import of `x.lib.Other`, naming the
`gazelle:resolve` directive. The expected output is the reference's.
