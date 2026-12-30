# Resolved cc deps merge into an existing select on any constraints

gazelle_cc merges a resolved `deps` or `implementation_deps` value, a list
plus a `select()`, into the existing one as its own `ccPlatformStringsExprs`
does: the list and each select key merge, whatever the keys are. `app/a`'s
existing select is keyed by `//platforms/linux_x86`, which names no Go
platform, so Gazelle's platform-string merge could not merge it. The stale
generic and linux entries go, the `# keep` entry stays, and the windows key
keeps its dep.
