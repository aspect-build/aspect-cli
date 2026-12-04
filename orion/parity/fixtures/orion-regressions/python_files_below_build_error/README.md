# Python files below a BUILD file that does not parse

`pkg/BUILD.bazel` does not parse. rules_python checks for `.pyi` siblings,
`conftest.py` and `__init__.py` with `os.Stat` and walks `project` mode
packages with `filepath.WalkDir`, so unlike Gazelle's `GetDirInfo` neither
fails below it: `pkg/sub` gets `pyi_srcs` and its test the `conftest`
dependency, and `pkg/proj` lists `x/b.py`.
