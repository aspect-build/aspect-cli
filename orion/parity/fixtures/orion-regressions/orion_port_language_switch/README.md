# An extension turned off below a directory

`# gazelle:bundles disabled` in `off` turns the `bundles` extension off there and in
`off/below`: their stale `bundle` rules stay as they are. `# gazelle:bundles enabled` in
`off/on` turns it on again, and its rule is regenerated.

`bundles.axl` is the port: the core reads `# aspect:bundles enabled|disabled` (and the
`# gazelle:` spelling) for every language that declares no directive of its own name.
