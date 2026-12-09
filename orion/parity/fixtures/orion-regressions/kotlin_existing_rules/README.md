# Kotlin rules merge into existing ones

`app` already has the library and the binary. The library's `srcs` and its
`deps` are regenerated, the `# keep` dependency staying; the binary declares no
mergeable or resolve attributes, so its `main_class` and `deps` stay as they
were. In `lib`, `Hello.kts` declares a top-level `main` and becomes a binary
whose `main_class` keeps the `.kts` suffix, and `Broken.kt`, whose import has an
invalid segment and whose function does not parse, stays in the library with
the import dropped. Without a `maven_install.json` nothing resolves through
Maven, and without a `rules_kotlin` dependency in `MODULE.bazel` the rules load
from `@io_bazel_rules_kotlin`.
