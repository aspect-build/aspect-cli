# A package_json library stays while a JS-disabled BUILD file of another name below depends on it

As `js_package_json_library_custom_build_name`, but the run updates every
directory and `m/d/BUILD.custom` sets `# gazelle:js disabled`, so JS does not
regenerate `m/d`, and the root keeps the library its `ts_config` depends on.
