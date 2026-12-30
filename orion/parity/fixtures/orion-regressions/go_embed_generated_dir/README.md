# A generated file that names a subdirectory embeds the subdirectory

`web/BUILD.bazel` declares a generated file `dist`, and `web` also has a
`dist` subdirectory. Gazelle's embed resolver adds `dist` as a file, then
walking the subdirectory turns that node into a directory, so
`//go:embed dist` embeds `dist/index.html`.
