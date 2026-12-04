# A JS attribute set to None is still set

aspect-gazelle asks whether a rule has an attribute with
`r.Attr(key) != nil`, which holds for `key = None`. With tsconfig
reflection off, a ts_project's `declaration = None` is carried over like
any other value, and `srcs = None`, not being a list, pins the sources:
the rule is left as written.
