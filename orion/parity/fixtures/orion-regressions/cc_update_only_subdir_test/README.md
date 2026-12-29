# Under update_only, a subdirectory without a BUILD file is the parent's

`# gazelle:generation_mode update_only` at the root and a `sub/` with no BUILD
file: `sub/` belongs to the root package, so the root's rules take its C/C++
files by their paths from the root, a `cc_library` of `sub/lib.cc` and
`sub/lib.h` and a `cc_test` of `sub/x_test.cc`. Settled by the reference.
