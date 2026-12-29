# A glob in hdrs reaches into a subdirectory whose BUILD file is excluded

`lib`'s `cc_library` has `hdrs = glob(["**/*.h"])`, and `lib/sub/BUILD.bazel`
excludes itself (`# gazelle:exclude BUILD.bazel`). gazelle_cc's `expandGlob`
stops at a subdirectory only when a BUILD file is among its listed files, which
the exclude leaves this one out of, so it indexes `lib/sub/sub.h` for `//lib`
and `app`'s include of it resolves there. Without the exclude, `lib/sub` is a
package of its own and the include is unresolved. Settled by the reference.
