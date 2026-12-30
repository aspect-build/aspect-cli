# A data file named by JSX in one file is an asset whatever another file imports

With `# gazelle:js_assets jsx` at the root, `a.tsx` renders
`<img src="./a.png" />` and `b.ts` imports `./a.png`. A known difference
(docs/orion/plan.md, Known differences): aspect-gazelle keeps whichever
statement of the path its parallel parse of the two files adds last, so it
writes `assets = ["a.png"]` or, keeping the import, which `js_assets jsx` does
not collect, `deps = [":a.png"]`, varying from run to run; Orion merges both
statements into one import that comes from JSX too and always collects `a.png`
as an asset. The expected output is Orion's. `js_assets_jsx_after_import`, both
statements in one file, collects the asset in both.
