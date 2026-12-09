# A root package that renames its own BUILD file holds no package_json library

The root `BUILD.bazel` sets `# gazelle:build_file_name BUILD.custom`,
disables JS and holds a hand-written `js_library` of `package.json`;
`c/BUILD.custom` enables JS and `js_tsconfig_package_deps`. The root's file
is looked up again by the root's own names, which find no `BUILD.custom`, so
`c`'s `ts_config` gets no dep on `//:pj` and the run logs that `//` does not
provide it, as aspect-gazelle does.
