# A package_json library stays while a BUILD file of another name below depends on it

`m/BUILD.bazel` sets `# gazelle:build_file_name BUILD.custom`, so the walk
finds `m/d/BUILD.custom`, whose hand-written `ts_config` depends on
`//:package_json`. The run (`-r=false`) regenerates only the root, which finds
that file by the names in effect in `m/d`, not its own, and keeps the library.
