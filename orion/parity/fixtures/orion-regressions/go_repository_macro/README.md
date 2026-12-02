# Go resolves external imports through repository macros

The WORKSPACE file's `# gazelle:repository_macro deps.bzl%go_deps` directive
names the macro that declares the Go repositories. Gazelle reads the
`go_repository` rules called in its body, so `example.com/dep/sub` resolves
to `@com_example_dep//sub` and `example.com/old/sub`, whose repository is
built with the `go_default_library` naming convention, to
`@com_example_old//sub:go_default_library`.
