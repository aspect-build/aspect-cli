# Empty dicts and lists as attribute values

`aspect_gazelle/checks.axl` adds an `x_test` whose `env` and `tags` are empty dicts
and whose `args` is an empty list. aspect-gazelle leaves the empty list out and
writes an empty dict over two lines, `{` and `}`. `checks.axl` is the port: it passes
the dicts as they are and the list as `args or None`, which leaves it out.

- `fresh`: the new rule has `env` and `tags`, each written as an empty dict.
- `existing`: `args` and `env` are mergeable, so the generated rule drops the
  hand-written `args` and empties `env`; `tags` is not, so its hand-written value
  stays.
