//! The extension API version this CLI speaks, and the optional capabilities
//! `generate.has` reports.
//!
//! An extension declares `api = N` in `generate.language(...)`. The CLI runs the
//! current version and, from version 1 on, the one before it; a newer version
//! is refused with a message that names both, so a ruleset that moved ahead of
//! the installed CLI says what to upgrade.

/// The newest API version this CLI implements.
pub const CURRENT: i32 = 0;

/// The oldest API version this CLI still runs. Version 0 is unstable, so
/// nothing older is kept.
pub const OLDEST: i32 = 0;

/// Optional capabilities an extension can probe with `generate.has(name)`. Empty
/// while version 0 has none to announce.
pub const FEATURES: &[&str] = &[];

/// Accept `api` when this CLI can run it, or say why not.
pub fn check(language: &str, api: i32) -> anyhow::Result<()> {
    if api > CURRENT {
        anyhow::bail!(
            "language `{language}` needs generate language API {api}, but this Aspect CLI \
             supports API {OLDEST} to {CURRENT}. Upgrade the Aspect CLI to use it."
        );
    }
    if api < OLDEST {
        anyhow::bail!(
            "language `{language}` declares generate language API {api}, which this Aspect CLI \
             no longer runs (it supports API {OLDEST} to {CURRENT}). Upgrade the extension."
        );
    }
    Ok(())
}

/// Whether this CLI provides the optional capability `feature`.
pub fn has(feature: &str) -> bool {
    FEATURES.contains(&feature)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_the_current_version() {
        check("go", CURRENT).unwrap();
    }

    #[test]
    fn refuses_a_newer_version_naming_both() {
        let err = check("go", CURRENT + 1).unwrap_err().to_string();
        assert!(err.contains("needs generate language API 1"), "{err}");
        assert!(err.contains("supports API 0 to 0"), "{err}");
        assert!(err.contains("Upgrade the Aspect CLI"), "{err}");
    }

    #[test]
    fn refuses_an_older_version() {
        let err = check("go", OLDEST - 1).unwrap_err().to_string();
        assert!(err.contains("no longer runs"), "{err}");
    }

    #[test]
    fn has_reports_only_listed_features() {
        assert!(!has("no_such_feature"));
    }
}
