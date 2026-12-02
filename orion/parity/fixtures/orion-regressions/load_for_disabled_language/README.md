# Loads are fixed for every language the binary has

The case enables only Go and proto, as `-lang=go,proto,defaults`, but
Gazelle's load fixer knows the loads of every language its binary has. The
reference binary also has bzl_library, Python and C++, so each hand-written
`bzl_library`, `py_library` and `cc_library` rule gets its load added even
though no enabled language generates that kind. cockroach's
`build/bazelutil/cc` is this case.
