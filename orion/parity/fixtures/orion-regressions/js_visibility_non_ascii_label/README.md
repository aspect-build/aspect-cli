# js_visibility quotes a refused label as Go does

aspect-gazelle quotes the label in its error with Go's `%q`, which keeps
printable non-ASCII characters such as `é` and `😀` and escapes the ones
Go's `strconv.IsPrint` rejects: no-break space, soft hyphen and zero-width
space become `\u00a0`, `\u00ad` and `\u200b`.
