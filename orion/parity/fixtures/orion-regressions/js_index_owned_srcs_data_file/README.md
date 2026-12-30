# A generated `srcs` provides every file it lists

`lib/index.ts` imports `./data.json`, which joins `lib`'s `srcs`, and `app`,
importing `../lib/data.json`, depends on `//lib`, as in aspect-gazelle. The
counterpart of `js_index_pinned_srcs_data_file`, where `srcs` is pinned.
