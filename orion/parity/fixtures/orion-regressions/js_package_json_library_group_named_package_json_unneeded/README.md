# A js_files group named package_json that no package below needs

The root declares `# gazelle:js_files package_json package.json` with
`js_tsconfig_package_deps`, and no package below needs the root's
`package_json` library, so only the group's rule has that name, as in
aspect-gazelle. The boundary of `js_package_json_library_group_named_package_json`,
where a package below needs the library and Orion fails.
