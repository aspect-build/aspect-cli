# A subdirectory an earlier language generates in is a cc package under cc_generate false

`lib` sets `# gazelle:cc_group subdirectory`, `# gazelle:cc_group_subdirectory_test
tests`, `# gazelle:cc_generate false` and `# gazelle:cc_parsing_errors warn`, and
rules_python runs before gazelle_cc (`ENABLE_LANGUAGES=python,cc`). In `lib/tests`,
which has no BUILD file, rules_python generates a `py_library`, so gazelle_cc does
not skip the directory: it reads `tests/bad.cc`, logs its parse error, returns
without generating, and still counts the directory as a package
(`buildFileDirRels`). `lib` then leaves `tests` out of its files, so the error is
logged once. Settled by the reference.
