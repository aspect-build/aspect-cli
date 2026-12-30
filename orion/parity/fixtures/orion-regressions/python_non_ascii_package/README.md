# Several providers of an import in non-ASCII packages

`café/foo.py` and `proj/café/foo.py`, below the Python root `proj`, both
provide `café.foo`, which `proj/app/main.py` imports. rules_python's plugin
keeps the provider below the importer's Python root, reading the package of
each rule the index finds from Gazelle's label value, which it never parses,
so `app` depends on `//proj/café` although a label parser refuses both
packages.
