# A subdirectory's file that a hand-written rule of the package holds

The root's hand-written `js_library` `imgs` lists `img/logo.svg`, and `main.ts`
imports `./img/logo.svg`. Orion collects a file of a subdirectory that is no
package into the importing target's sources unless a rule of the package
already holds it, so `//:root` depends on `:imgs`, as aspect-gazelle's does.
Settled by the reference. `js_subdir_asset_held_by_rule_cross_package` adds an
importer in another package.
