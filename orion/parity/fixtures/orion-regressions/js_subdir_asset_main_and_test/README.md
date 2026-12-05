# A subdirectory's file that the library and the tests both import

`main.ts` and `main.spec.ts` both import `./img/logo.svg`, from a subdirectory
with no BUILD file, and `./logo.svg`, a file of the package directory. Each
file goes to the first group's rule that imports it, `//:root`, and the test
rule depends on that rule, for the subdirectory's file as for the package
directory's. A known difference (docs/orion/plan.md, Known differences):
aspect-gazelle collects only `logo.svg` and gives both rules the raw
`//img:logo.svg`. The expected output is Orion's.
