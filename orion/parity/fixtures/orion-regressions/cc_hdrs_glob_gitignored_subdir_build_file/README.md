# A glob in hdrs reaches into a subdirectory whose BUILD file is gitignored

The tree of `cc_hdrs_glob_excluded_subdir_build_file`, a git work tree whose
`lib/.gitignore` matches the untracked `lib/sub/BUILD.bazel` in place of the
exclude. aspect-gazelle's runner leaves the file out of `lib/sub`'s files as an
exclude does, so gazelle_cc's `expandGlob` takes `lib/sub/sub.h` into `//lib`'s
`glob()` and `app`'s include of it resolves there. Settled by the reference.
