# Sources as attribute values

`aspect_gazelle/texts.axl` adds an `x_files` of each package's `.txt` files and
passes the sources themselves, not their paths, as attribute values: the list as
`srcs`, one source as `main`, and one as a dict value. aspect-gazelle writes each
source as its path from the package. `texts.axl` is the port, which passes
`ctx.sources.txt` and its first entry the same way.

The root's `generation_mode update_only` makes `pkg/sub`, which has no BUILD file,
part of `pkg`, so its file's path is `sub/b.txt`.
