# A package below the root that renames its BUILD file still holds its package_json library

`p/BUILD.bazel` sets `# gazelle:build_file_name BUILD.custom`, disables JS and
holds a hand-written `js_library` of `package.json`; `p/c/BUILD.custom`
enables JS and `js_tsconfig_package_deps`. The walk found `p/BUILD.bazel` by
the root's names, and that is the file read, so `p/c`'s `ts_config` depends
on `//p:pj`, as in aspect-gazelle.
