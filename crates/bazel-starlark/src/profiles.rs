//! The builtin formatting profiles, compiled in.
//!
//! Their source of truth is AXL: one file per profile in the CLI's
//! `@aspect//starlark_format/` module. `profiles_generated.rs` is generated from
//! those files (see `bazel-starlark-profile`), whose tests fail when it is out of
//! date. Each profile is checked and resolved once, on first use.

use std::sync::{Arc, OnceLock};

use starlark_cst::Buildtools;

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

/// The default profile for user-facing formatting: the latest synced buildifier
/// release.
pub fn default_profile() -> Arc<Profile> {
    get(DEFAULT).expect("the default profile is builtin")
}

/// The builtin profiles that reproduce a buildtools commit, in [`NAMES`] order.
pub fn buildtools() -> impl Iterator<Item = &'static Arc<Profile>> {
    all().iter().filter(|p| !p.buildtools.is_empty())
}

fn name_of(b: Buildtools) -> &'static str {
    match b {
        Buildtools::At2eb4fcc => "buildtools_2eb4fccefb52",
        Buildtools::AtEaa4d125 => "buildtools_eaa4d125b423",
    }
}

/// The builtin profile of a [`Buildtools`] commit.
pub fn for_buildtools(b: Buildtools) -> &'static Profile {
    let name = name_of(b);
    all()
        .iter()
        .find(|p| p.name == name)
        .expect("builtin profile")
}

pub(crate) fn for_buildtools_arc(b: Buildtools) -> Arc<Profile> {
    get(name_of(b)).expect("builtin profile")
}
