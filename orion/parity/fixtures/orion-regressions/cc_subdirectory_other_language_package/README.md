# A subdirectory another language generates in is a package of its own

`lib` groups by `subdirectory`, with `tests` as a test subdirectory, and
`lib/tests` has no BUILD file. rules_python, which runs before gazelle_cc,
generates a `py_library` for `lib/tests/helper.py`, so gazelle_cc does not skip
`lib/tests` (`shouldSkipSubdirectory`) and gives it a `cc_test` of `check.cc`,
and counts it as a package (`buildFileDirRels`): `lib` leaves `tests/check.cc`
to it and generates no `cc_test` of its own. Settled by the reference.
