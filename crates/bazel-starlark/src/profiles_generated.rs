//! The builtin formatting profiles as `ProfileSpec`s, generated from their AXL
//! sources in `crates/aspect-cli/src/builtins/aspect/starlark_format/` by
//! `ORION_UPDATE_PROFILES=1 cargo test -p bazel-starlark-profile`. Do not edit.

use crate::profile::{ProfileSpec, TablesSpec};

fn s(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| s.to_string()).collect()
}

/// The names of the builtin profiles.
pub const NAMES: [&str; 3] = ["axl", "buildtools_2eb4fccefb52", "buildtools_eaa4d125b423"];

/// The default profile for user-facing formatting.
pub const DEFAULT: &str = "buildtools_2eb4fccefb52";

/// The builtin profile `name`, as written.
pub fn spec(name: &str) -> Option<ProfileSpec> {
    match name {
        "axl" => Some(ProfileSpec {
        name: "axl".into(),
        buildtools: "".into(),
        features: s(&[]),
        file_types: vec![],
        layouts: vec![],
        rewrites: vec![("listsort".into(), s(&["default"])), ("loadTop".into(), s(&["default"])), ("sameOriginLoad".into(), s(&["default"])), ("sortLoadStatements".into(), s(&["default"])), ("loadsort".into(), s(&["default"])), ("formatdocstrings".into(), s(&["default"])), ("reorderarguments".into(), s(&["default"])), ("editoctal".into(), s(&["default"])), ("editfloat".into(), s(&["default"])), ("collapseEmpty".into(), s(&["default"]))],
        keep_together: vec![],
        compact_calls: vec![],
        tables: TablesSpec {
            label_args: s(&["app_target", "appdir", "base_package", "build_deps", "cc_deps", "ccdeps", "common_deps", "compile_deps", "compiler", "data", "default_visibility", "dep", "deps", "deps_java", "dont_depend_on", "env_deps", "envscripts", "exported_deps", "exports", "externs_list", "files", "globals", "implementation", "implementation_deps", "implements", "includes", "interface", "jar", "jars", "javadeps", "lib_deps", "library", "malloc", "model", "mods", "module_deps", "module_target", "of", "plugins", "private_deps", "proto_deps", "proto_target", "protos", "resource", "resources", "runtime_deps", "scope", "shared_deps", "similar_deps", "source_jar", "src", "srcs", "stripped_targets", "suites", "swigdeps", "target", "target_devices", "target_platforms", "template", "test", "test_data", "test_deps", "test_srcs", "tests", "tests_deps", "tool", "tools", "visibility"]),
            label_denylist: s(&["package_group.includes"]),
            sortable_list_args: s(&["cc_deps", "common_deps", "compile_deps", "configs", "constraints", "data", "default_visibility", "deps", "deps_java", "exported_deps", "exports", "filegroups", "files", "hdrs", "implementation_deps", "imports", "includes", "inherits", "javadeps", "lib_deps", "module_deps", "outs", "packages", "plugin_modules", "private_deps", "proto_deps", "protos", "pubs", "resources", "runtime_deps", "shared_deps", "similar_deps", "srcs", "swig_includes", "swigdeps", "tags", "test_data", "test_deps", "test_srcs", "test_tags", "tests", "to_start_extensions", "tools", "visibility"]),
            sortable_denylist: s(&["cc_embed_data.srcs", "genrule.outs", "genrule.srcs"]),
            sortable_allowlist: s(&[]),
            name_priority: vec![("archive_override.module_name".into(), -99), ("git_override.module_name".into(), -99), ("local_path_override.module_name".into(), -99), ("multiple_version_override.module_name".into(), -99), ("name".into(), -99), ("single_version_override.module_name".into(), -99), ("bazel_dep.version".into(), -98), ("gwt_name".into(), -98), ("module.version".into(), -98), ("package_name".into(), -97), ("visible_node_name".into(), -96), ("size".into(), -95), ("timeout".into(), -94), ("testonly".into(), -93), ("src".into(), -92), ("srcdir".into(), -91), ("srcs".into(), -90), ("out".into(), -89), ("outs".into(), -88), ("hdrs".into(), -87), ("has_services".into(), -86), ("include".into(), -85), ("of".into(), -84), ("baseline".into(), -83), ("destdir".into(), 1), ("exports".into(), 2), ("runtime_deps".into(), 3), ("deps".into(), 4), ("implementation".into(), 5), ("implements".into(), 6), ("alwayslink".into(), 7)],
            strip_label_leading_slashes: false,
            shorten_absolute_labels_to_relative: false,
            module_overrides: s(&["archive_override", "git_override", "local_path_override", "multiple_version_override", "single_version_override"]),
        },
    }),
        "buildtools_2eb4fccefb52" => Some(ProfileSpec {
        name: "buildtools_2eb4fccefb52".into(),
        buildtools: "2eb4fccefb52eeea5cbae46bd145afc0dc625ad5".into(),
        features: s(&[]),
        file_types: vec![("name".into(), "module.bazel".into(), "module".into()), ("suffix".into(), ".module.bazel".into(), "module".into()), ("ext".into(), ".bzl".into(), "bzl".into()), ("ext".into(), ".sky".into(), "default".into()), ("ext".into(), ".build".into(), "build".into()), ("stem".into(), "build".into(), "build".into()), ("stem_prefix".into(), "build.".into(), "build".into()), ("ext".into(), ".workspace".into(), "workspace".into()), ("stem".into(), "workspace".into(), "workspace".into()), ("stem_prefix".into(), "workspace.".into(), "workspace".into())],
        layouts: vec![("build".into(), "declarative".into()), ("module".into(), "declarative".into()), ("workspace".into(), "declarative".into())],
        rewrites: vec![("removeParens".into(), s(&["build", "module", "workspace"])), ("callsort".into(), s(&["build", "module", "workspace"])), ("label".into(), s(&["build", "module", "workspace"])), ("listsort".into(), s(&["build", "bzl", "default", "module", "workspace"])), ("multiplus".into(), s(&["build", "module", "workspace"])), ("loadTop".into(), s(&["build", "bzl", "default", "module", "workspace"])), ("sameOriginLoad".into(), s(&["build", "bzl", "default", "module", "workspace"])), ("sortLoadStatements".into(), s(&["build", "bzl", "default", "module", "workspace"])), ("loadsort".into(), s(&["build", "bzl", "default", "module", "workspace"])), ("useRepoPositionalsSort".into(), s(&["module"])), ("formatdocstrings".into(), s(&["build", "bzl", "default", "module", "workspace"])), ("reorderarguments".into(), s(&["build", "bzl", "default", "module", "workspace"])), ("editoctal".into(), s(&["build", "bzl", "default", "module", "workspace"])), ("editfloat".into(), s(&["build", "bzl", "default", "module", "workspace"])), ("collapseEmpty".into(), s(&["build", "bzl", "default", "module", "workspace"]))],
        keep_together: vec![("module".into(), s(&["bazel_deps_of_same_type", "bazel_dep_with_override", "same_extension_proxy", "consecutive_includes"]))],
        compact_calls: vec![("module".into(), s(&["bazel_dep", "use_repo", "use_extension"]))],
        tables: TablesSpec {
            label_args: s(&["app_target", "appdir", "base_package", "build_deps", "cc_deps", "ccdeps", "common_deps", "compile_deps", "compiler", "data", "default_visibility", "dep", "deps", "deps_java", "dont_depend_on", "env_deps", "envscripts", "exported_deps", "exports", "externs_list", "files", "globals", "implementation", "implementation_deps", "implements", "includes", "interface", "jar", "jars", "javadeps", "lib_deps", "library", "malloc", "model", "mods", "module_deps", "module_target", "of", "plugins", "private_deps", "proto_deps", "proto_target", "protos", "resource", "resources", "runtime_deps", "scope", "shared_deps", "similar_deps", "source_jar", "src", "srcs", "stripped_targets", "suites", "swigdeps", "target", "target_devices", "target_platforms", "template", "test", "test_data", "test_deps", "test_srcs", "tests", "tests_deps", "tool", "tools", "visibility"]),
            label_denylist: s(&["package_group.includes"]),
            sortable_list_args: s(&["cc_deps", "common_deps", "compile_deps", "configs", "constraints", "data", "default_visibility", "deps", "deps_java", "exported_deps", "exports", "filegroups", "files", "hdrs", "implementation_deps", "imports", "includes", "inherits", "javadeps", "lib_deps", "module_deps", "outs", "packages", "plugin_modules", "private_deps", "proto_deps", "protos", "pubs", "resources", "runtime_deps", "shared_deps", "similar_deps", "srcs", "swig_includes", "swigdeps", "tags", "test_data", "test_deps", "test_srcs", "test_tags", "tests", "to_start_extensions", "tools", "visibility"]),
            sortable_denylist: s(&["cc_embed_data.srcs", "genrule.outs", "genrule.srcs"]),
            sortable_allowlist: s(&[]),
            name_priority: vec![("archive_override.module_name".into(), -99), ("git_override.module_name".into(), -99), ("local_path_override.module_name".into(), -99), ("multiple_version_override.module_name".into(), -99), ("name".into(), -99), ("single_version_override.module_name".into(), -99), ("bazel_dep.version".into(), -98), ("gwt_name".into(), -98), ("module.version".into(), -98), ("package_name".into(), -97), ("visible_node_name".into(), -96), ("size".into(), -95), ("timeout".into(), -94), ("testonly".into(), -93), ("src".into(), -92), ("srcdir".into(), -91), ("srcs".into(), -90), ("out".into(), -89), ("outs".into(), -88), ("hdrs".into(), -87), ("has_services".into(), -86), ("include".into(), -85), ("of".into(), -84), ("baseline".into(), -83), ("destdir".into(), 1), ("exports".into(), 2), ("runtime_deps".into(), 3), ("deps".into(), 4), ("implementation".into(), 5), ("implements".into(), 6), ("alwayslink".into(), 7)],
            strip_label_leading_slashes: false,
            shorten_absolute_labels_to_relative: false,
            module_overrides: s(&["archive_override", "git_override", "local_path_override", "multiple_version_override", "single_version_override"]),
        },
    }),
        "buildtools_eaa4d125b423" => Some(ProfileSpec {
        name: "buildtools_eaa4d125b423".into(),
        buildtools: "eaa4d125b4237660202c4c4624863e0de67a4d44".into(),
        features: s(&["block_trailing_comments", "bzl_visibility_sort", "clamp_negative_padding", "def_header_comments", "type_annotations", "walk_type_annotations"]),
        file_types: vec![("name".into(), "module.bazel".into(), "module".into()), ("suffix".into(), ".module.bazel".into(), "module".into()), ("name".into(), "repo.bazel".into(), "repo".into()), ("name".into(), "vendor.bazel".into(), "vendor".into()), ("ext".into(), ".bzl".into(), "bzl".into()), ("ext".into(), ".sky".into(), "default".into()), ("ext".into(), ".build".into(), "build".into()), ("stem".into(), "build".into(), "build".into()), ("stem_prefix".into(), "build.".into(), "build".into()), ("suffix".into(), ".build.bazel".into(), "build".into()), ("ext".into(), ".workspace".into(), "workspace".into()), ("stem".into(), "workspace".into(), "workspace".into()), ("stem_prefix".into(), "workspace.".into(), "workspace".into())],
        layouts: vec![("build".into(), "declarative".into()), ("module".into(), "declarative".into()), ("repo".into(), "declarative".into()), ("vendor".into(), "declarative".into()), ("workspace".into(), "declarative".into())],
        rewrites: vec![("removeParens".into(), s(&["build", "module", "repo", "vendor", "workspace"])), ("callsort".into(), s(&["build", "module", "repo", "vendor", "workspace"])), ("label".into(), s(&["build", "module", "repo", "vendor", "workspace"])), ("listsort".into(), s(&["build", "bzl", "default", "module", "repo", "vendor", "workspace"])), ("multiplus".into(), s(&["build", "module", "repo", "vendor", "workspace"])), ("loadTop".into(), s(&["build", "bzl", "default", "module", "repo", "vendor", "workspace"])), ("sameOriginLoad".into(), s(&["build", "bzl", "default", "module", "repo", "vendor", "workspace"])), ("sortLoadStatements".into(), s(&["build", "bzl", "default", "module", "repo", "vendor", "workspace"])), ("loadsort".into(), s(&["build", "bzl", "default", "module", "repo", "vendor", "workspace"])), ("useRepoPositionalsSort".into(), s(&["module"])), ("formatdocstrings".into(), s(&["build", "bzl", "default", "module", "repo", "vendor", "workspace"])), ("reorderarguments".into(), s(&["build", "bzl", "default", "module", "repo", "vendor", "workspace"])), ("editoctal".into(), s(&["build", "bzl", "default", "module", "repo", "vendor", "workspace"])), ("editfloat".into(), s(&["build", "bzl", "default", "module", "repo", "vendor", "workspace"])), ("collapseEmpty".into(), s(&["build", "bzl", "default", "module", "repo", "vendor", "workspace"]))],
        keep_together: vec![("module".into(), s(&["bazel_deps_of_same_type", "bazel_dep_with_override", "same_extension_proxy", "consecutive_includes"]))],
        compact_calls: vec![("module".into(), s(&["bazel_dep", "use_repo", "use_extension"]))],
        tables: TablesSpec {
            label_args: s(&["app_target", "appdir", "base_package", "build_deps", "cc_deps", "ccdeps", "common_deps", "compile_deps", "compiler", "data", "default_visibility", "dep", "deps", "deps_java", "dont_depend_on", "env_deps", "envscripts", "exported_deps", "exports", "externs_list", "files", "globals", "implementation", "implementation_deps", "implements", "includes", "interface", "jar", "jars", "javadeps", "lib_deps", "library", "malloc", "model", "mods", "module_deps", "module_target", "of", "plugins", "private_deps", "proto_deps", "proto_target", "protos", "resource", "resources", "runtime_deps", "scope", "shared_deps", "similar_deps", "source_jar", "src", "srcs", "stripped_targets", "suites", "swigdeps", "target", "target_devices", "target_platforms", "template", "test", "test_data", "test_deps", "test_srcs", "tests", "tests_deps", "tool", "tools", "visibility"]),
            label_denylist: s(&["package_group.includes"]),
            sortable_list_args: s(&["cc_deps", "common_deps", "compile_deps", "configs", "constraints", "data", "default_visibility", "deps", "deps_java", "exported_deps", "exports", "filegroups", "files", "hdrs", "implementation_deps", "imports", "includes", "inherits", "javadeps", "lib_deps", "module_deps", "outs", "packages", "plugin_modules", "private_deps", "proto_deps", "protos", "pubs", "resources", "runtime_deps", "shared_deps", "similar_deps", "srcs", "swig_includes", "swigdeps", "tags", "test_data", "test_deps", "test_srcs", "test_tags", "tests", "to_start_extensions", "tools", "visibility"]),
            sortable_denylist: s(&["cc_embed_data.srcs", "genrule.outs", "genrule.srcs"]),
            sortable_allowlist: s(&[]),
            name_priority: vec![("archive_override.module_name".into(), -99), ("git_override.module_name".into(), -99), ("local_path_override.module_name".into(), -99), ("multiple_version_override.module_name".into(), -99), ("name".into(), -99), ("single_version_override.module_name".into(), -99), ("bazel_dep.version".into(), -98), ("gwt_name".into(), -98), ("module.version".into(), -98), ("package_name".into(), -97), ("visible_node_name".into(), -96), ("size".into(), -95), ("timeout".into(), -94), ("testonly".into(), -93), ("src".into(), -92), ("srcdir".into(), -91), ("srcs".into(), -90), ("out".into(), -89), ("outs".into(), -88), ("hdrs".into(), -87), ("has_services".into(), -86), ("include".into(), -85), ("of".into(), -84), ("baseline".into(), -83), ("destdir".into(), 1), ("exports".into(), 2), ("runtime_deps".into(), 3), ("deps".into(), 4), ("implementation".into(), 5), ("implements".into(), 6), ("alwayslink".into(), 7)],
            strip_label_leading_slashes: false,
            shorten_absolute_labels_to_relative: false,
            module_overrides: s(&["archive_override", "git_override", "local_path_override", "multiple_version_override", "single_version_override"]),
        },
    }),
        _ => None,
    }
}
