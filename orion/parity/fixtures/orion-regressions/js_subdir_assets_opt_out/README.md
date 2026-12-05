# js_assets that leaves imports out collects no subdirectory asset

`# gazelle:js_assets jsx` makes only JSX references assets, so `main.ts`'s
import of `./img/logo.svg` is not collected and both aspect-gazelle and Orion
depend on the raw file `//img:logo.svg`, as for a file of the package
directory. Settled by the reference: a boundary of `js_subdir_assets`.
