# A data file named by an import and by JSX is an asset under js_assets jsx

With `# gazelle:js_assets jsx` at the root, `main.tsx` imports `./a.png` and
renders `<img src="./a.png" />`. aspect-gazelle keeps the later statement of
the path, the JSX reference, and Orion merges both statements into one import
that comes from JSX too, so both collect `a.png` as an asset. The boundary of
`js_assets_jsx_in_other_file`, where the two statements are in two files.
