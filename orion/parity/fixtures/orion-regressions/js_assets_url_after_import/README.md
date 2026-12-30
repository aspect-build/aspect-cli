# A data file named by an import and by a URL is an asset under js_assets url

With `# gazelle:js_assets url` at the root, `main.tsx` imports `./a.png` and
references it by `new URL("a.png", import.meta.url)`. aspect-gazelle keeps the
later statement of the path, the `url()` reference, and Orion merges both
statements into one import that comes from a `url()` reference too, so both
collect `a.png` as an asset.
