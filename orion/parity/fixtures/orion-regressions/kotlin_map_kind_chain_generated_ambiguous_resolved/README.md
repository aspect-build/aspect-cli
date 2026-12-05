# An ambiguous Kotlin import settled by a resolve directive

`kotlin_map_kind_chain_generated_ambiguous` with `# aspect:resolve kotlin
x.lib.Other //other` in the root BUILD file, the fix the ambiguity error
names, under the canonical prefix. Both engines resolve the import by the
directive, so `//app` depends on `//other`. The expected output is the
reference's.
