# A YAML query's typed scalars

`aspect_gazelle/settings.axl` reads `app/settings.yaml` with `YamlQuery(".")` and
writes each top-level key as an attribute. yq gives scalars YAML 1.2's core types:
ints (`0x1F` is 31, `017` is 17, base 10 after yq reads it again), floats written as
Go's `strconv.FormatFloat(f, 'g', -1, 64)` writes them (`1e+06`, `1e-05`, `1.1`, and
`2` for `2.0`), bools only for `true`/`True`/`TRUE` and an explicit `!!bool`, and None
for `null`, which leaves the attribute out. Quoted scalars, `!!str`, `yes`, dates and
what yq cannot read back as the type the YAML library resolved (`0b101`, `.inf`) stay
strings.

`settings.axl` is the port: `generate.extract.yaml_document(typed = True)`.
