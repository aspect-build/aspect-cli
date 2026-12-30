# The language switch's other spellings

`# gazelle:bundles False` in `off` and `# gazelle:bundles DISABLED` in `upper` turn the
`bundles` extension off there and below: their stale `bundle` rules stay as they are.
`# gazelle:bundles enabled` in `off/on` turns it on again, and its rule is regenerated.

The core reads the switch's values ignoring case and takes `true` and `false` for
`enabled` and `disabled`. aspect-gazelle turned an extension off for any value but
`enabled`, so `False` and `DISABLED` turn it off in both; `true`, `TRUE` and `Enabled`,
which aspect-gazelle also read as off, turn the language on in the core and are tested
outside the parity suite.
