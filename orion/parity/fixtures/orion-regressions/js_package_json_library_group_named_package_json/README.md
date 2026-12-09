# A js_files group named like a needed package_json library fails the run

The root declares `# gazelle:js_files package_json package.json` with
`js_tsconfig_package_deps`, and `child` needs the root's `package_json`
library. A known difference (docs/orion/plan.md, Known differences):
aspect-gazelle writes two rules named `package_json`; Orion fails, naming the
group and the directive, and writes nothing. The expected output is Orion's.
