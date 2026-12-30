load("@bazel_gazelle//:deps.bzl", "go_repository")

def go_deps():
    go_repository(
        name = "com_example_dep",
        importpath = "example.com/dep",
    )
    go_repository(
        name = "com_example_old",
        build_naming_convention = "go_default_library",
        importpath = "example.com/old",
    )
