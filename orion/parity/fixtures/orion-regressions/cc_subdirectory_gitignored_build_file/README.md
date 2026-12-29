# A subdirectory whose BUILD file .gitignore matches is still a package

The tree of `cc_subdirectory_package_full_run`, a git work tree whose
`lib/.gitignore` matches the untracked `lib/tests/BUILD.bazel`. The walk leaves
the file out of `lib/tests`'s files but still reads it as the directory's BUILD
file, so `lib/tests` is a package: gazelle_cc's `subdirectory` grouping leaves
its files to it, `lib`'s `cc_test` loses its only source and is removed, and
`lib/tests` gets a `cc_test` of its own. Settled by the reference.
