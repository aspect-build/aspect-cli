# Inherited properties of each type, and inherited data

`aspect_gazelle/settings.axl` adds an `app_unit` of each directory's `.src` files
whose attributes are properties of each type, set at the root or along the way and
inherited: `app_mode` a string, `app_strict` a bool, `app_jobs` a number, and
`app_extra` a list of one value per directive line, which a directory's own lines
replace (`apps/a/sub/deep`) and whose empty default leaves the attribute out
(`apps/b`). `prepare` records the nearest directory with an `app.json` in `ctx.data`,
which names `config` below it and leaves it out where there is none (`apps/b`).

`settings.axl` is the port: string and bool directives, a string directive converted
with `int()` for the number, `configure` keeping a directory's own `app_extra` lines
in `ctx.data` for the list, and `configure` recording the `app.json` directory found
with `ctx.has_file`.
