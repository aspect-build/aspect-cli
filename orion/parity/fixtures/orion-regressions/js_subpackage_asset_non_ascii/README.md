# An asset with a non-ASCII name of a subpackage that no rule holds

As `js_subpackage_asset`, with the asset named `lögo.svg`: Orion reads the
label of the raw file it finds as the label of a file it named itself, so a
name a label parser refuses still names the file, and the import is reported
as for `logo.svg`. A known difference (docs/orion/plan.md, Known
differences): aspect-gazelle depends on the raw file `//img:lögo.svg`. The
expected output is Orion's.
