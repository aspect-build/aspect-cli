# Files imported from a subdirectory of the package are its sources

`img/` and `img/deep/` hold no BUILD file and get none from the run, so they
belong to the root package. `main.tsx` imports `./img/logo.svg`,
`./img/deep/dot.svg` and `./img/data.json`, renders `<img
src="./img/photo.png" />` and reads `new URL("./img/data.bin",
import.meta.url)`; `app/main.ts` imports `./icons/a.svg`. A known difference
(docs/orion/plan.md, Known differences): aspect-gazelle collects only the files
of the importing directory and depends on raw files labelled as if `img` were a
package (`//img:logo.svg`), which Bazel rejects. Orion lists the data file in
`srcs` and the rest in `assets`, by their paths from the package, as it does a
file of the package directory. The expected output is Orion's.
