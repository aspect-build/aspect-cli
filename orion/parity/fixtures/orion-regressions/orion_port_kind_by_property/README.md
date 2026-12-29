# A property choosing the kind of one rule name

`aspect_gazelle/kinds.axl` adds a test named `tests`: a `spec_remote_test` where the
`spec_env` property is `remote` (`c`), a `spec_test` elsewhere. Where the BUILD file
already has a `tests` of the other kind (`a`, `b`), the merge leaves that rule as it
is and adds nothing. The extension appends to the `data` list after adding the rule,
which the rule does not see.

`kinds.axl` is the port. Without `change_kind`, the merge refuses the kind change as
Gazelle's merge did, and a list is copied when the rule is added.
