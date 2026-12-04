//! Generator inputs a Bazel build would hand the reference, rebuilt from the
//! repository's own files.
//!
//! Under Bzlmod, bazel-gazelle's runner passes `-repo_config` naming the file
//! the `go_deps` module extension writes from the root module's `go.mod` (or
//! `go.work`). [`go_repository_config`] writes it with the code `aspect
//! configure` derives the same configuration with ([`orion_core::go_deps`]),
//! so the reference and Orion read the same repositories.

use std::path::Path;

use anyhow::Result;

/// The `-repo_config` file for the repository at `root`.
pub fn go_repository_config(root: &Path) -> Result<String> {
    Ok(orion_core::go_deps::config(root)?.config)
}
