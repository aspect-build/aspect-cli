# Two rules with stable names, each removed without its config

`aspect_gazelle/suites.axl` adds a `spec_suite` named `unit` for a package's
`suite.config.mjs` and one named `slow` for its `suite.slow.config.mjs`, and removes
each whose config is missing, so one appearing or disappearing never renames the
other (`pkgs/b` keeps `slow` and its hand-written `timeout`). The kind merges only
`data`, so a `# keep` entry and the unmerged `size` survive (`pkgs/a`); it declares no
`NonEmptyAttrs`, so a removed rule goes with its `config` (`pkgs/b`, `pkgs/c`).

`suites.axl` is the port, with `non_empty = []` for the same deletion. Under
`generation_mode update_only`, `pkgs/d/sub/suite.config.mjs` is a file of `pkgs/d`:
`aspect.SourceFiles` matched paths from the package, so it is no config there, while
`generate.match.files` matches base names, so the port checks the path.
