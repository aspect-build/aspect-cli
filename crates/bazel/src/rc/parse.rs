use std::collections::HashMap;
use std::path::{Path, PathBuf};

use super::{BazelrcError, Origin, RcOption, preprocess, tokenize};

/// `path` as an error shows it: relative to the workspace root, or to the home
/// directory as `~/…`, where under one, else as it is.
fn shown_path(path: &Path, workspace_root: &Path) -> String {
    let root = workspace_root
        .canonicalize()
        .unwrap_or_else(|_| workspace_root.to_path_buf());
    if let Ok(rel) = path.strip_prefix(&root) {
        return rel.display().to_string();
    }
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from)
        && let Ok(rel) = path.strip_prefix(home.canonicalize().unwrap_or(home))
    {
        return format!("~/{}", rel.display());
    }
    path.display().to_string()
}

/// Recursively parse a bazelrc file, resolving imports.
///
/// `version_condition` carries the condition string from an enclosing
/// `try-import-if-bazel-version` directive. It is `None` for unconditional files.
/// `import_stack` tracks the current recursion chain for cycle detection.
/// Diamond imports (A→B, A→C, B→D, C→D) are allowed — only true cycles error.
pub(crate) fn parse_file(
    path: &Path,
    workspace_root: &Path,
    version_condition: Option<String>,
    sources: &mut Vec<PathBuf>,
    options: &mut HashMap<String, Vec<RcOption>>,
    import_stack: &mut Vec<PathBuf>,
) -> Result<(), BazelrcError> {
    parse_rc_file(
        path,
        workspace_root,
        version_condition,
        sources,
        options,
        import_stack,
        false,
    )
}

/// [`parse_file`], each file's bytes that are not UTF-8 read as U+FFFD
/// and a directive that fails skipped, rather than failing it: for what the
/// options hide, never to run with, since a value read so is not the one
/// Bazel reads. Fails only where `path` itself cannot be read.
pub(crate) fn parse_file_lossily(
    path: &Path,
    workspace_root: &Path,
    sources: &mut Vec<PathBuf>,
    options: &mut HashMap<String, Vec<RcOption>>,
    import_stack: &mut Vec<PathBuf>,
) -> Result<(), BazelrcError> {
    parse_rc_file(
        path,
        workspace_root,
        None,
        sources,
        options,
        import_stack,
        true,
    )
}

/// [`parse_file`] and [`parse_file_lossily`], `lossy` saying which, for
/// `path` and each file it imports.
fn parse_rc_file(
    path: &Path,
    workspace_root: &Path,
    version_condition: Option<String>,
    sources: &mut Vec<PathBuf>,
    options: &mut HashMap<String, Vec<RcOption>>,
    import_stack: &mut Vec<PathBuf>,
    lossy: bool,
) -> Result<(), BazelrcError> {
    let canonical = path.canonicalize().map_err(|e| BazelrcError::Io {
        file: path.to_path_buf(),
        source: e,
    })?;

    // Cycle detection: only the current recursion stack
    if import_stack.contains(&canonical) {
        let chain: Vec<String> = import_stack
            .iter()
            .map(|p| p.display().to_string())
            .chain(std::iter::once(canonical.display().to_string()))
            .collect();
        return Err(BazelrcError::ImportCycle { chain });
    }

    import_stack.push(canonical.clone());
    let source_index = sources.len();
    sources.push(canonical.clone());

    let read = if lossy {
        std::fs::read(&canonical).map(|bytes| {
            String::from_utf8(bytes)
                .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
        })
    } else {
        std::fs::read_to_string(&canonical)
    };
    let content = read.map_err(|e| BazelrcError::Io {
        file: canonical.clone(),
        source: e,
    })?;

    let lines = preprocess::process(&content);
    let shown = shown_path(&canonical, workspace_root);

    // A directive that fails (an import not found or with the wrong
    // arguments, a cycle, an imported file that fails) fails the parse; when
    // `lossy`, it is skipped and the rest is read, Bazel stopping before it
    // runs where it fails too.
    let depth = import_stack.len();
    macro_rules! fail {
        ($error:expr) => {{
            let error = $error;
            if lossy {
                import_stack.truncate(depth);
                continue;
            }
            return Err(error);
        }};
    }
    for joined in lines {
        let line = joined.text.clone();
        let located = tokenize::tokenize_with_offsets(&line);
        let tokens: Vec<String> = located.iter().map(|(_, token)| token.clone()).collect();
        if tokens.is_empty() {
            continue;
        }

        match tokens[0].as_str() {
            "import" => {
                if tokens.len() != 2 {
                    fail!(BazelrcError::InvalidImportArgs {
                        file: canonical.clone(),
                        directive: line.clone(),
                    });
                }
                let import_path = resolve_import_path(&tokens[1], workspace_root);
                if !import_path.exists() {
                    fail!(BazelrcError::ImportNotFound {
                        file: canonical.clone(),
                        directive: line.clone(),
                    });
                }
                if let Err(e) = parse_rc_file(
                    &import_path,
                    workspace_root,
                    version_condition.clone(),
                    sources,
                    options,
                    import_stack,
                    lossy,
                ) {
                    fail!(e);
                }
            }
            "try-import" => {
                if tokens.len() != 2 {
                    fail!(BazelrcError::InvalidImportArgs {
                        file: canonical.clone(),
                        directive: line.clone(),
                    });
                }
                let import_path = resolve_import_path(&tokens[1], workspace_root);
                // As Bazel, a file that cannot be read (a folder, no
                // permission) is skipped as a missing one is.
                if readable_file(&import_path) {
                    if let Err(e) = parse_rc_file(
                        &import_path,
                        workspace_root,
                        version_condition.clone(),
                        sources,
                        options,
                        import_stack,
                        lossy,
                    ) {
                        fail!(e);
                    }
                }
            }
            "try-import-if-bazel-version" => {
                if tokens.len() != 3 {
                    fail!(BazelrcError::InvalidImportArgs {
                        file: canonical.clone(),
                        directive: line.clone(),
                    });
                }
                let condition = tokens[1].clone();
                let import_path = resolve_import_path(&tokens[2], workspace_root);
                // Always try-import (skipped as `try-import` is); tag flags
                // with condition. Version evaluation is deferred to the caller.
                if readable_file(&import_path) {
                    if let Err(e) = parse_rc_file(
                        &import_path,
                        workspace_root,
                        Some(condition),
                        sources,
                        options,
                        import_stack,
                        lossy,
                    ) {
                        fail!(e);
                    }
                }
            }
            // `<command>[:<config>]` then options, each token a separate
            // RcOption; a line starting with `-` that is no import directive
            // is keyed the same way. A line with no options adds no key: as in
            // Bazel, `build:ci` alone does not define config `ci`.
            _ if tokens.len() > 1 => {
                let key = tokens[0].clone();
                let entry = options.entry(key.clone()).or_default();
                for (at, value) in &located[1..] {
                    entry.push(RcOption {
                        value: value.clone(),
                        command: key.clone(),
                        source_index,
                        version_condition: version_condition.clone(),
                        origin: Origin::RcFile {
                            path: shown.clone(),
                            file: canonical.clone(),
                            line: joined.line_at(*at),
                            section: key.clone(),
                        },
                        requested_by: Vec::new(),
                    });
                }
            }
            _ => {}
        }
    }

    import_stack.pop();
    Ok(())
}

/// Resolve import path: `%workspace%/rest` → `workspace_root/rest`, otherwise as-is.
fn resolve_import_path(raw: &str, workspace_root: &Path) -> PathBuf {
    if let Some(rest) = raw.strip_prefix("%workspace%/") {
        workspace_root.join(rest)
    } else {
        PathBuf::from(raw)
    }
}

/// Whether `path` is a file that can be read: what a `try-import` imports.
fn readable_file(path: &Path) -> bool {
    path.is_file() && std::fs::File::open(path).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn parse(path: &Path, root: &Path) -> Result<HashMap<String, Vec<RcOption>>, BazelrcError> {
        let mut sources = Vec::new();
        let mut options = HashMap::new();
        let mut stack = Vec::new();
        parse_file(path, root, None, &mut sources, &mut options, &mut stack)?;
        Ok(options)
    }

    // ── Import argument validation ────────────────────────────────────────────

    #[test]
    fn import_too_many_args() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let rc = root.join("test.bazelrc");
        fs::write(&rc, "import foo bar\n").unwrap();
        let err = parse(&rc, root).unwrap_err();
        assert!(matches!(err, BazelrcError::InvalidImportArgs { .. }));
    }

    #[test]
    fn try_import_too_many_args() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let rc = root.join("test.bazelrc");
        fs::write(&rc, "try-import foo bar\n").unwrap();
        let err = parse(&rc, root).unwrap_err();
        assert!(matches!(err, BazelrcError::InvalidImportArgs { .. }));
    }

    #[test]
    fn try_import_if_bazel_version_too_few_args() {
        // Only 2 tokens: directive + version condition, missing path
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let rc = root.join("test.bazelrc");
        fs::write(&rc, "try-import-if-bazel-version >=8\n").unwrap();
        let err = parse(&rc, root).unwrap_err();
        assert!(matches!(err, BazelrcError::InvalidImportArgs { .. }));
    }

    // ── %workspace% path resolution ───────────────────────────────────────────

    #[test]
    fn workspace_relative_import_resolves() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();

        let sub = root.join("sub.bazelrc");
        fs::write(&sub, "build --sub-flag\n").unwrap();

        let main_rc = root.join("main.bazelrc");
        fs::write(&main_rc, "import %workspace%/sub.bazelrc\n").unwrap();

        let opts = parse(&main_rc, root).unwrap();
        let build = opts.get("build").expect("build key");
        assert_eq!(build.len(), 1);
        assert_eq!(build[0].value, "--sub-flag");
    }

    // ── Import ordering ───────────────────────────────────────────────────────

    #[test]
    fn import_maintains_ordering() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();

        let imported = root.join("imported.bazelrc");
        fs::write(&imported, "build --from-import\n").unwrap();

        let main_rc = root.join("main.bazelrc");
        fs::write(
            &main_rc,
            format!(
                "build --before\nimport {}\nbuild --after\n",
                imported.display()
            ),
        )
        .unwrap();

        let opts = parse(&main_rc, root).unwrap();
        let values: Vec<&str> = opts["build"].iter().map(|o| o.value.as_str()).collect();
        assert_eq!(values, vec!["--before", "--from-import", "--after"]);
    }

    // ── Long import chain cycle detection ─────────────────────────────────────

    #[test]
    fn long_import_chain_cycle() {
        // A → B → C → D → B  (B appears twice → cycle)
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();

        let b = root.join("b.bazelrc");
        let c = root.join("c.bazelrc");
        let d = root.join("d.bazelrc");
        let a = root.join("a.bazelrc");

        fs::write(&d, format!("import {}\n", b.display())).unwrap();
        fs::write(&c, format!("import {}\n", d.display())).unwrap();
        fs::write(&b, format!("import {}\n", c.display())).unwrap();
        fs::write(&a, format!("import {}\n", b.display())).unwrap();

        let err = parse(&a, root).unwrap_err();
        assert!(matches!(err, BazelrcError::ImportCycle { .. }));
    }
}
