//! What `aspect orion` would run: its options, resolved, and the languages it
//! would run with. Generation itself does not exist yet, so the task reports
//! this and stops.

use std::fmt::Write;

use crate::loader::Extensions;

/// `--mode`: what to do with the BUILD files Orion generates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Write them.
    Fix,
    /// Print a diff against the files on disk.
    Diff,
    /// Print them.
    Print,
}

/// `--index`: which directories' rules are indexed for resolution.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Index {
    /// Every directory in the repository.
    All,
    /// The directories updated, and those language directives ask for.
    Lazy,
    /// None: imports resolve only through overrides and finders.
    None,
}

/// `--recursive`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Recursive {
    /// Recursive only when no directories are given.
    Auto,
    True,
    False,
}

/// The options of one `aspect orion` run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Options {
    pub mode: Mode,
    pub index: Index,
    pub recursive: Recursive,
    /// The languages to run; empty for every configured one.
    pub langs: Vec<String>,
    pub strict: bool,
    pub fix: bool,
    pub watch: bool,
    /// The directories to update; empty for the whole repository.
    pub dirs: Vec<String>,
}

impl Mode {
    /// The flag value.
    pub fn as_str(self) -> &'static str {
        match self {
            Mode::Fix => "fix",
            Mode::Diff => "diff",
            Mode::Print => "print",
        }
    }

    pub fn parse(s: &str) -> anyhow::Result<Self> {
        Ok(match s {
            "fix" => Mode::Fix,
            "diff" => Mode::Diff,
            "print" => Mode::Print,
            _ => anyhow::bail!("--mode must be fix, diff or print, not {s:?}"),
        })
    }
}

impl Index {
    /// The flag value.
    pub fn as_str(self) -> &'static str {
        match self {
            Index::All => "all",
            Index::Lazy => "lazy",
            Index::None => "none",
        }
    }

    pub fn parse(s: &str) -> anyhow::Result<Self> {
        Ok(match s {
            "all" => Index::All,
            "lazy" => Index::Lazy,
            "none" => Index::None,
            _ => anyhow::bail!("--index must be all, lazy or none, not {s:?}"),
        })
    }
}

impl Recursive {
    pub fn parse(s: &str) -> anyhow::Result<Self> {
        Ok(match s {
            "auto" => Recursive::Auto,
            "true" => Recursive::True,
            "false" => Recursive::False,
            _ => anyhow::bail!("--recursive must be auto, true or false, not {s:?}"),
        })
    }
}

impl Options {
    /// Whether the run descends into subdirectories: `--recursive=auto` is
    /// recursive only when no directories are given.
    pub fn is_recursive(&self) -> bool {
        match self.recursive {
            Recursive::True => true,
            Recursive::False => false,
            Recursive::Auto => self.dirs.is_empty(),
        }
    }
}

/// The report of what a run with `options` would do over `extensions`.
/// Fails when `--lang` names a language no extension declares.
pub fn report(extensions: &Extensions, options: &Options) -> anyhow::Result<String> {
    let configured: Vec<&str> = extensions
        .languages
        .iter()
        .map(|l| l.spec.name.as_str())
        .collect();
    for lang in &options.langs {
        if !configured.contains(&lang.as_str()) {
            anyhow::bail!(
                "--lang={lang}: no configured Orion language is named `{lang}` (configured: {})",
                if configured.is_empty() {
                    "none".to_owned()
                } else {
                    configured.join(", ")
                }
            );
        }
    }
    let selected = extensions
        .languages
        .iter()
        .filter(|l| options.langs.is_empty() || options.langs.contains(&l.spec.name));

    let mut out = String::new();
    let flag = |b: bool| if b { "true" } else { "false" };
    let _ = writeln!(out, "aspect orion would run with:");
    let _ = writeln!(out, "  mode: {}", options.mode.as_str());
    let _ = writeln!(out, "  index: {}", options.index.as_str());
    let _ = writeln!(
        out,
        "  recursive: {}{}",
        flag(options.is_recursive()),
        if options.recursive == Recursive::Auto {
            " (auto)"
        } else {
            ""
        }
    );
    let _ = writeln!(
        out,
        "  directories: {}",
        if options.dirs.is_empty() {
            "the whole repository".to_owned()
        } else {
            options.dirs.join(" ")
        }
    );
    let _ = writeln!(
        out,
        "  strict: {}, fix: {}, watch: {}",
        flag(options.strict),
        flag(options.fix),
        flag(options.watch)
    );
    let selected: Vec<_> = selected.collect();
    if configured.is_empty() {
        let _ = writeln!(
            out,
            "No Orion languages are configured: declare them in a MODULE.aspect with \
             use_orion_language(\"<file>.axl\", \"<language>\")."
        );
    } else {
        let _ = writeln!(
            out,
            "Languages ({} configured, {} selected):",
            configured.len(),
            selected.len()
        );
    }
    for language in selected {
        let spec = &language.spec;
        let names = |items: Vec<&str>| {
            if items.is_empty() {
                "none".to_owned()
            } else {
                items.join(", ")
            }
        };
        let _ = writeln!(
            out,
            "  {} (api {}) from {} in module `{}`",
            spec.name,
            spec.api,
            language.file.display(),
            language.module
        );
        let _ = writeln!(
            out,
            "    kinds: {}",
            names(spec.kinds.iter().map(|k| k.name.as_str()).collect())
        );
        let _ = writeln!(
            out,
            "    directives: {}",
            names(spec.directives.iter().map(|(n, _)| n.as_str()).collect())
        );
        let _ = writeln!(
            out,
            "    sources: {}",
            names(spec.sources.iter().map(|(n, _)| n.as_str()).collect())
        );
        let _ = writeln!(
            out,
            "    extract: {}",
            names(spec.extract.iter().map(|(n, _)| n.as_str()).collect())
        );
        let hooks: Vec<String> = spec.hooks().map(|h| h.to_string()).collect();
        let _ = writeln!(
            out,
            "    callbacks: {}",
            names(hooks.iter().map(String::as_str).collect())
        );
    }
    for line in &extensions.prints {
        let _ = writeln!(out, "  (printed while loading) {line}");
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options() -> Options {
        Options {
            mode: Mode::Fix,
            index: Index::All,
            recursive: Recursive::Auto,
            langs: vec![],
            strict: false,
            fix: false,
            watch: false,
            dirs: vec![],
        }
    }

    #[test]
    fn auto_recursion_follows_the_directories() {
        assert!(options().is_recursive());
        let with_dirs = Options {
            dirs: vec!["a".into()],
            ..options()
        };
        assert!(!with_dirs.is_recursive());
        assert!(
            Options {
                recursive: Recursive::True,
                ..with_dirs
            }
            .is_recursive()
        );
    }

    #[test]
    fn values_parse_and_refuse_strangers() {
        assert_eq!(Mode::parse("diff").unwrap(), Mode::Diff);
        assert_eq!(Index::parse("lazy").unwrap(), Index::Lazy);
        assert_eq!(Recursive::parse("false").unwrap(), Recursive::False);
        assert!(Mode::parse("update").is_err());
    }

    #[test]
    fn with_no_languages_the_report_says_how_to_add_one() {
        let report = report(&Extensions::default(), &options()).unwrap();
        assert!(report.contains("use_orion_language"), "{report}");
        assert!(report.contains("the whole repository"), "{report}");
    }

    #[test]
    fn an_unknown_lang_is_refused() {
        let err = report(
            &Extensions::default(),
            &Options {
                langs: vec!["go".into()],
                ..options()
            },
        )
        .unwrap_err();
        assert!(err.to_string().contains("configured: none"), "{err}");
    }
}
