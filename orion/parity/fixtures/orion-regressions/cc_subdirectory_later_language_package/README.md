# A subdirectory only a later language generates in is not a cc package

The tree of `cc_subdirectory_other_language_package`, with gazelle_cc running
before rules_python (`ENABLE_LANGUAGES=cc,python`). In `lib/tests`, which has no
BUILD file, gazelle_cc sees no rule of an earlier language, so it skips the
directory (`shouldSkipSubdirectory`) and does not count it as a package
(`buildFileDirRels`); rules_python then generates a `py_library` there. `lib`
takes `tests/check.cc` into a `cc_test` of its own, whose source then lies in
the package `lib/tests`, which Bazel rejects; a second run moves it
(`cc_subdirectory_later_language_package_second_run`). Settled by the
reference.
