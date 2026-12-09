# A subdirectory's file that a kept library rule leaves to the tests

`js_subdir_asset_main_and_test` with `//:root` marked `# keep`, listing only
`main.ts`. The merge leaves the kept rule without `img/logo.svg`, so the file
is not the library's to hold, and `//:root_tests` collects it into its own
`assets`. A known difference (docs/orion/plan.md, Known differences):
aspect-gazelle gives the test rule the raw `//img:logo.svg`, a package that
does not exist. The expected output is Orion's.
