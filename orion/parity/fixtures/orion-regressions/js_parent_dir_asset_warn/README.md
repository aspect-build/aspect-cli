# An asset of the package above, through ../

`app/main.ts` imports `../shared/s.svg` and `../lib/held.svg`. `shared/` has no
BUILD file, so `s.svg` is a file of the root package, which no rule holds:
Orion warns, where aspect-gazelle depends on the raw `//shared:s.svg`, a
package that does not exist (docs/orion/plan.md, Known differences). `lib`'s
own source makes `held.svg` one of its assets, so both resolve that import to
`//lib`. The expected output is Orion's.
