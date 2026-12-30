//! The builtin formatting profiles, compiled in.
//!
//! Their source of truth is AXL: one file per profile in the CLI's
//! `@aspect//starlark_format/` module. `profiles_generated.rs` is generated from
//! those files (see `bazel-starlark-profile`), whose tests fail when it is out of
//! date. Each profile is checked and resolved once, on first use.

use std::sync::{Arc, OnceLock};

pub use crate::profiles_generated::{DEFAULT, NAMES};
use crate::{Profile, profiles_generated};

fn all() -> &'static [Arc<Profile>] {
    static ALL: OnceLock<Vec<Arc<Profile>>> = OnceLock::new();
    ALL.get_or_init(|| {
        NAMES
            .iter()
            .map(|name| {
                let spec = profiles_generated::spec(name).expect("generated profile");
                Arc::new(Profile::from_spec(&spec).unwrap_or_else(|e| panic!("{e}")))
            })
            .collect()
    })
}

/// The builtin profile `name`.
pub fn get(name: &str) -> Option<Arc<Profile>> {
    all().iter().find(|p| p.name == name).cloned()
}

/// The profile for formatting: buildifier at the synced buildtools release.
pub fn default_profile() -> Arc<Profile> {
    get(DEFAULT).expect("the default profile is builtin")
}
