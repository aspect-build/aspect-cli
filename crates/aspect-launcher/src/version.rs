//! `aspect --version`: the launcher's own version, then the CLI it would run.
//!
//! The answer comes from local state only, never the network, so the
//! launcher's version is there offline and before any CLI was downloaded. The
//! CLI's version is the one pinned in `version.axl`; for an unpinned config,
//! the release the launcher last resolved, which the next run may move past.
//! The launcher's line comes first, so a script reading the first line gets
//! the launcher.

use std::fs;
use std::path::Path;

use aspect_telemetry::cargo_pkg_short_version;

use crate::cache::AspectCache;
use crate::config::{AspectLauncherConfig, ToolSource, ToolSpec, autoconf};
use crate::{ArtifactChoice, debug_cli_mode, error_chain};

/// Print the launcher's version and the CLI's. A config that does not load
/// leaves the CLI's version unknown, with the reason on stderr, rather than
/// failing the launcher's own answer.
pub fn print() {
    println!("aspect launcher {}", cargo_pkg_short_version());
    let cli = match autoconf() {
        Ok((root_dir, config)) => cli_version(
            &root_dir,
            dirs::home_dir().as_deref(),
            &config,
            AspectCache::locate().ok().as_ref(),
        ),
        Err(err) => {
            eprintln!(
                "warning: cannot tell which aspect cli to run: {}",
                error_chain(&err).trim_end()
            );
            "unknown".to_owned()
        }
    };
    println!("aspect cli {cli}");
}

/// The version of the CLI `config` selects, with where it comes from.
///
/// Walks the sources in the order the download does, stopping at the first
/// whose version can be told without fetching: a `local()` file that exists,
/// or any `github()` or `http()` source. `cache` holds the tag an unpinned
/// `github()` source last resolved; `None` reads as never resolved. An
/// unpinned `http()` URL with no `{version}` names its binary itself, so its
/// version is unknown.
fn cli_version(
    root_dir: &Path,
    home_dir: Option<&Path>,
    config: &AspectLauncherConfig,
    cache: Option<&AspectCache>,
) -> String {
    let tool = &config.aspect_cli;
    let launcher = cargo_pkg_short_version();
    let pinned = |version: &str| match &config.origin {
        Some(path) => format!("{version} (pinned in {})", shown(path, root_dir, home_dir)),
        None => version.to_owned(),
    };
    for source in tool.sources() {
        match source {
            ToolSource::Local { path } => {
                if root_dir.join(path).exists() {
                    return format!("local {path}");
                }
            }
            ToolSource::GitHub {
                org,
                repo,
                artifact,
                ..
            } => {
                if let Some(version) = tool.version() {
                    return pinned(version);
                }
                let choice = ArtifactChoice::resolve(
                    repo,
                    artifact,
                    &launcher,
                    debug_cli_mode(tool.debug()),
                );
                let tag = cache.and_then(|cache| {
                    fs::read_to_string(cache.latest_tag_path(&tool.name(), org, repo, &choice.name))
                        .ok()
                });
                return match tag {
                    Some(tag) => format!(
                        "{} (latest when last checked)",
                        tag.trim().trim_start_matches('v')
                    ),
                    None => "latest (not downloaded yet)".to_owned(),
                };
            }
            ToolSource::Http { url, .. } => {
                return match tool.version() {
                    Some(version) => pinned(version),
                    None if url.contains("{version}") => {
                        format!("{launcher} (unpinned, follows the launcher)")
                    }
                    None => "unknown (unpinned http() source)".to_owned(),
                };
            }
        }
    }
    if tool.sources().is_empty() {
        "unknown (no source configured)".to_owned()
    } else {
        "unknown (no local source exists)".to_owned()
    }
}

/// `path` as a user would type it: relative to the project root, else under
/// `~`, else in full.
fn shown(path: &Path, root_dir: &Path, home_dir: Option<&Path>) -> String {
    if let Ok(relative) = path.strip_prefix(root_dir) {
        return relative.display().to_string();
    }
    if let Some(relative) = home_dir.and_then(|home| path.strip_prefix(home).ok()) {
        return format!("~/{}", relative.display());
    }
    path.display().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::load_config;

    /// A project root holding `version_axl` (when given), plus a launcher
    /// cache and a home directory of its own.
    struct Fixture {
        dir: tempfile::TempDir,
    }

    impl Fixture {
        fn new(version_axl: Option<&str>) -> Self {
            let dir = tempfile::tempdir().unwrap();
            for sub in ["root/.aspect", "home", "cache"] {
                fs::create_dir_all(dir.path().join(sub)).unwrap();
            }
            if let Some(content) = version_axl {
                fs::write(dir.path().join("root/.aspect/version.axl"), content).unwrap();
            }
            Self { dir }
        }

        fn root(&self) -> std::path::PathBuf {
            self.dir.path().join("root")
        }

        fn home(&self) -> std::path::PathBuf {
            self.dir.path().join("home")
        }

        fn cache(&self) -> AspectCache {
            AspectCache::from(self.dir.path().join("cache"))
        }

        fn cli_version(&self) -> String {
            let config = load_config(&self.root().join(".aspect/version.axl")).unwrap();
            cli_version(
                &self.root(),
                Some(&self.home()),
                &config,
                Some(&self.cache()),
            )
        }

        /// Record `tag` as the release an unpinned default source resolved.
        fn resolved(&self, tag: &str) {
            let artifact = ArtifactChoice::derived("aspect-cli", debug_cli_mode(false)).name;
            let hint =
                self.cache()
                    .latest_tag_path("aspect-cli", "aspect-build", "aspect-cli", &artifact);
            fs::create_dir_all(hint.parent().unwrap()).unwrap();
            fs::write(hint, tag).unwrap();
        }
    }

    #[test]
    fn a_pinned_version_names_the_file_that_pins_it() {
        let fixture = Fixture::new(Some(r#"version("2026.47.12")"#));
        assert_eq!(
            fixture.cli_version(),
            "2026.47.12 (pinned in .aspect/version.axl)"
        );
    }

    #[test]
    fn a_pin_in_the_home_directory_is_shown_under_tilde() {
        let fixture = Fixture::new(None);
        let home_axl = fixture.home().join(".aspect/version.axl");
        fs::create_dir_all(home_axl.parent().unwrap()).unwrap();
        fs::write(&home_axl, r#"version("2026.47.12")"#).unwrap();
        let config = load_config(&home_axl).unwrap();
        assert_eq!(
            cli_version(&fixture.root(), Some(&fixture.home()), &config, None),
            "2026.47.12 (pinned in ~/.aspect/version.axl)"
        );
    }

    #[test]
    fn unpinned_reports_the_release_last_resolved() {
        let fixture = Fixture::new(None);
        fixture.resolved("v2026.48.3\n");
        assert_eq!(
            fixture.cli_version(),
            "2026.48.3 (latest when last checked)"
        );
    }

    #[test]
    fn unpinned_and_never_resolved_says_so() {
        let fixture = Fixture::new(None);
        assert_eq!(fixture.cli_version(), "latest (not downloaded yet)");
    }

    #[test]
    fn an_existing_local_source_wins() {
        let fixture = Fixture::new(Some(
            r#"version("2026.47.12", sources = [local("bin/aspect"), github(org = "aspect-build", repo = "aspect-cli")])"#,
        ));
        fs::create_dir_all(fixture.root().join("bin")).unwrap();
        fs::write(fixture.root().join("bin/aspect"), "").unwrap();
        assert_eq!(fixture.cli_version(), "local bin/aspect");
    }

    #[test]
    fn a_missing_local_source_falls_through_to_the_next() {
        let fixture = Fixture::new(Some(
            r#"version("2026.47.12", sources = [local("bin/aspect"), github(org = "aspect-build", repo = "aspect-cli")])"#,
        ));
        assert_eq!(
            fixture.cli_version(),
            "2026.47.12 (pinned in .aspect/version.axl)"
        );
    }

    #[test]
    fn an_unpinned_http_source_follows_the_launcher() {
        let fixture = Fixture::new(Some(
            r#"version(sources = [http(url = "https://example.com/{version}/{artifact}")])"#,
        ));
        assert_eq!(
            fixture.cli_version(),
            format!(
                "{} (unpinned, follows the launcher)",
                cargo_pkg_short_version()
            )
        );
    }

    #[test]
    fn an_unpinned_http_source_without_a_version_placeholder_is_unknown() {
        let fixture = Fixture::new(Some(
            r#"version(sources = [http(url = "https://example.com/aspect-cli")])"#,
        ));
        assert_eq!(fixture.cli_version(), "unknown (unpinned http() source)");
    }

    /// A debug run keys its hint on the `-debug-` artifact, so the primary
    /// binary's hint must not answer for it.
    #[test]
    fn a_debug_config_reads_the_debug_variants_hint() {
        let fixture = Fixture::new(Some(r#"version(debug = True)"#));
        let hint = |debug: bool| {
            let artifact = ArtifactChoice::derived("aspect-cli", debug).name;
            fixture
                .cache()
                .latest_tag_path("aspect-cli", "aspect-build", "aspect-cli", &artifact)
        };
        fs::create_dir_all(hint(false).parent().unwrap()).unwrap();
        fs::write(hint(false), "v2026.48.3").unwrap();
        assert_eq!(fixture.cli_version(), "latest (not downloaded yet)");

        fs::write(hint(true), "v2026.49.1").unwrap();
        assert_eq!(
            fixture.cli_version(),
            "2026.49.1 (latest when last checked)"
        );
    }

    #[test]
    fn only_missing_local_sources_is_unknown() {
        let fixture = Fixture::new(Some(
            r#"version("2026.47.12", sources = [local("bin/aspect")])"#,
        ));
        assert_eq!(fixture.cli_version(), "unknown (no local source exists)");
    }

    #[test]
    fn no_sources_is_unknown() {
        let fixture = Fixture::new(Some(r#"version("2026.47.12", sources = [])"#));
        assert_eq!(fixture.cli_version(), "unknown (no source configured)");
    }
}
