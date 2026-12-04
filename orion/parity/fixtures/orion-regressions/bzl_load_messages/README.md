# bzl logs the loads it cannot resolve

The skylib plugin logs, with `log.Printf` and so after Gazelle's log prefix, a
load the index has no `bzl_library` for and a load whose label does not parse.
It quotes the load with Go's `%q` under Gazelle's Go release, Unicode 15.0.0,
which keeps `é` but escapes U+20C1, a Unicode 17.0.0 character, as
`\u20c1`.
