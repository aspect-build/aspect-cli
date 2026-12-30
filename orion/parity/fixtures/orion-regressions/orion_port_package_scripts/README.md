# Rules gated on package.json fields and scripts

`aspect_gazelle/scripts.axl` reads each package's package.json with `JsonQuery`. A
`lint` script that does not start with `echo` gives a `lint_test` named after the
directory with `path.base(ctx.rel)`, its `config` parsed from the script's
`--config=<file>` (`pkgs/alpha`), `--config <file>` (`pkgs/epsilon`) or `-c <file>`
(`pkgs/gamma`) and `fix` a bool from `--fix`; a `main` gives an `entry_point`; the
package named `@demo/report` gets a `report_bundle` with dict attributes, `{}`
included, which is never removed. The other two are removed where their condition
fails (`pkgs/beta`) or there is no package.json (`pkgs/delta`, whose `genrule` stays).
`pkgs/epsilon`'s `entry_point` keeps its unmerged `visibility`.

`scripts.axl` is the port: the queries are walks over `generate.extract.jsonc`, the
directory's name is `ctx.dir_name`, and a removal applies only where the BUILD file
has the rule.
