# A package_json library is indexed only where no other rule provides its file, in a package the run does not update

The run updates only `shadowed/child` and `only/child`, so the existing BUILD
files of `shadowed` and `only`, with `js_tsconfig_package_deps` enabled, are
indexed as they are. Each `child` imports `../package.json`. In `shadowed`
the `ts_project` lists `package.json` too, so the import resolves to it, not
ambiguously to it and the `package_json` library; in `only` the library is
the one rule that provides the file, so the import resolves to it.
