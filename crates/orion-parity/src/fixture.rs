//! Loading a tier-1 fixture directory into its input tree and expectations.
//!
//! The format is Gazelle's `gazelle_generation_test` layout with one naming rule
//! for every suite (see the crate docs): `<path>.in` is the input file `<path>`,
//! `<path>.out` the expected file `<path>`, a `.test-<name>` file is `.<name>`, and
//! every other file is both an input and an expected file that must be unchanged.
//! `arguments.txt` and the three `expected*.txt` files are read as configuration
//! wherever they appear, later files in walk order winning, and are not part of the
//! tree, as in Gazelle's runner. A `MODULE.aspect` at the case root is
//! configuration too: the extensions a case of aspect-gazelle's orion carries,
//! declared with `use_generate_language` and ordered by any
//! `generate_language_order`, as the reference took them from
//! `ORION_EXTENSIONS_DIR` rather than from a file of the tree. So is a
//! `gitTracked.txt` at the case root, which makes the tree a git work tree
//! ([`Fixture::materialize`]): git tracks every file `.gitignore` files do not
//! match, and the ignored files it lists, one path of the tree per line.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

pub const ARGUMENTS: &str = "arguments.txt";
pub const EXPECTED_STDOUT: &str = "expectedStdout.txt";
pub const EXPECTED_STDERR: &str = "expectedStderr.txt";
pub const EXPECTED_EXIT_CODE: &str = "expectedExitCode.txt";
pub const MODULE: &str = "MODULE.aspect";
pub const GIT_TRACKED: &str = "gitTracked.txt";

/// The file that marks an expected rendering in a `generated_rules` case.
pub const BUILD_WANT: &str = "BUILD.want";

/// A loaded fixture: the tree to run on and what the run must produce.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Fixture {
    /// Arguments, one per non-empty line of `arguments.txt`.
    pub arguments: Vec<String>,
    /// Expected stdout; empty when the fixture has no `expectedStdout.txt`.
    pub expected_stdout: String,
    /// Expected stderr; empty when the fixture has no `expectedStderr.txt`.
    pub expected_stderr: String,
    /// Expected exit code; 0 when the fixture has no `expectedExitCode.txt`.
    pub expected_exit_code: i32,
    /// The case root's `MODULE.aspect`, declaring the extensions the case
    /// carries, if it has one.
    pub module: Option<String>,
    /// The ignored files git tracks, from the case root's `gitTracked.txt`,
    /// when the tree is a git work tree.
    pub git_tracked: Option<Vec<String>>,
    /// Input files by slash-separated path relative to the case root.
    pub inputs: BTreeMap<String, Vec<u8>>,
    /// Files that must exist after the run, with their expected content.
    pub expected: BTreeMap<String, Vec<u8>>,
}

impl Fixture {
    /// Loads the fixture rooted at `dir`.
    pub fn load(dir: &Path) -> Result<Fixture> {
        let mut fixture = Fixture::default();
        let mut files = Vec::new();
        walk(dir, "", &mut files).with_context(|| format!("reading {}", dir.display()))?;
        for (rel, path) in files {
            let name = rel.rsplit('/').next().unwrap_or(&rel);
            let content = fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
            match name {
                MODULE if rel == MODULE => fixture.module = Some(utf8(&path, content)?),
                GIT_TRACKED if rel == GIT_TRACKED => {
                    fixture.git_tracked = Some(
                        utf8(&path, content)?
                            .lines()
                            .map(str::trim)
                            .filter(|l| !l.is_empty())
                            .map(str::to_owned)
                            .collect(),
                    );
                }
                ARGUMENTS => fixture.arguments = parse_arguments(&content),
                EXPECTED_STDOUT => fixture.expected_stdout = utf8(&path, content)?,
                EXPECTED_STDERR => fixture.expected_stderr = utf8(&path, content)?,
                EXPECTED_EXIT_CODE => {
                    let text = utf8(&path, content)?;
                    fixture.expected_exit_code = text.trim().parse().with_context(|| {
                        format!("{}: not an exit code: {text:?}", path.display())
                    })?;
                }
                _ => {
                    let rel = undot_test(&rel);
                    if let Some(input) = rel.strip_suffix(".in") {
                        fixture.inputs.insert(input.to_string(), content);
                    } else if let Some(output) = rel.strip_suffix(".out") {
                        fixture.expected.insert(output.to_string(), content);
                    } else {
                        fixture.inputs.insert(rel.clone(), content.clone());
                        fixture.expected.insert(rel, content);
                    }
                }
            }
        }
        Ok(fixture)
    }

    /// Writes the input tree under `dest`, which must exist. With
    /// `git_tracked`, `dest` becomes a git work tree whose index holds every
    /// file `.gitignore` files do not match (`git add -A`) and the listed
    /// ones (`git add -f`); git runs without system or global configuration.
    pub fn materialize(&self, dest: &Path) -> Result<()> {
        for (rel, content) in &self.inputs {
            let path = dest.join(rel);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::write(&path, content).with_context(|| format!("writing {}", path.display()))?;
        }
        if let Some(tracked) = &self.git_tracked {
            let git = |args: &[&str]| -> Result<()> {
                let out = std::process::Command::new("git")
                    .args(["-c", "init.defaultBranch=main"])
                    .args(args)
                    .current_dir(dest)
                    .env("GIT_CONFIG_NOSYSTEM", "1")
                    .env("GIT_CONFIG_GLOBAL", "/dev/null")
                    .env_remove("GIT_DIR")
                    .env_remove("GIT_INDEX_FILE")
                    .env_remove("GIT_WORK_TREE")
                    .output()
                    .context("running git")?;
                if !out.status.success() {
                    bail!(
                        "git {} in {}: {}",
                        args.join(" "),
                        dest.display(),
                        String::from_utf8_lossy(&out.stderr).trim_end()
                    );
                }
                Ok(())
            };
            git(&["init", "-q"])?;
            git(&["add", "-A"])?;
            if !tracked.is_empty() {
                let mut args = vec!["add", "-f", "--"];
                args.extend(tracked.iter().map(String::as_str));
                git(&args)?;
            }
        }
        Ok(())
    }

    /// Directories (relative, `""` for the root) holding a `BUILD.want`, with its
    /// content, for the `generated_rules` oracle.
    pub fn wanted_renderings(&self) -> BTreeMap<String, Vec<u8>> {
        self.inputs
            .iter()
            .filter_map(|(rel, content)| {
                let dir = match rel.rsplit_once('/') {
                    Some((dir, BUILD_WANT)) => dir,
                    None if rel == BUILD_WANT => "",
                    _ => return None,
                };
                Some((dir.to_string(), content.clone()))
            })
            .collect()
    }
}

/// Collects (relative path, absolute path) of every file below `dir`, in the
/// order Go's `filepath.WalkDir` visits them: depth first, entries sorted by name.
/// A `.git` directory at the top, the work tree a `gitTracked.txt` makes, is
/// not part of the tree.
pub(crate) fn walk(dir: &Path, rel: &str, out: &mut Vec<(String, PathBuf)>) -> Result<()> {
    let mut entries: Vec<_> = fs::read_dir(dir)?.collect::<std::io::Result<_>>()?;
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            bail!("non-UTF-8 file name in {}", dir.display());
        };
        let child_rel = if rel.is_empty() {
            name.to_string()
        } else {
            format!("{rel}/{name}")
        };
        let path = entry.path();
        if rel.is_empty() && name == ".git" {
            continue;
        }
        if path.is_dir() {
            walk(&path, &child_rel, out)?;
        } else {
            out.push((child_rel, path));
        }
    }
    Ok(())
}

/// Gazelle's reading of `arguments.txt`: the whole file passed through
/// [`normalize_space`], split on newlines, empty lines dropped.
fn parse_arguments(content: &[u8]) -> Vec<String> {
    normalize_space(&String::from_utf8_lossy(content))
        .split('\n')
        .filter(|a| !a.is_empty())
        .map(String::from)
        .collect()
}

fn utf8(path: &Path, content: Vec<u8>) -> Result<String> {
    String::from_utf8(content).with_context(|| format!("{}: not UTF-8", path.display()))
}

/// Maps a `.test-<name>` file to `.<name>`, the name aspect-gazelle's test macro
/// gives it before Gazelle runs.
pub(crate) fn undot_test(rel: &str) -> String {
    match rel.rsplit_once('/') {
        Some((dir, name)) if name.starts_with(".test-") => format!("{dir}/.{}", &name[6..]),
        None if rel.starts_with(".test-") => format!(".{}", &rel[6..]),
        _ => rel.to_string(),
    }
}

/// Gazelle's `normalizeSpace`: CRLF to LF, then surrounding whitespace trimmed.
pub fn normalize_space(s: &str) -> String {
    s.replace("\r\n", "\n").trim().to_string()
}

/// What [`clean_output`] writes for the workspace path.
pub const WORKSPACE_PATH: &str = "%WORKSPACEPATH%";

/// Gazelle's `cleanOutput` for stdout and stderr: the workspace path redacted,
/// backslashes made forward slashes, then [`normalize_space`].
pub fn clean_output(s: &str, workspace: &Path) -> String {
    let redacted = s.replace(&*workspace.to_string_lossy(), WORKSPACE_PATH);
    normalize_space(&redacted.replace('\\', "/"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(root: &Path, rel: &str, content: &str) {
        let path = root.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    #[test]
    fn loads_generation_test_layout() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(root, "WORKSPACE", "");
        write(root, "arguments.txt", "\n-mode=fix\r\n\n-repo_root=.\n");
        write(root, "expectedExitCode.txt", " 1\n");
        write(root, "expectedStderr.txt", "boom\n");
        write(root, "BUILD.bazel.in", "# in\n");
        write(root, "BUILD.bazel.out", "# out\n");
        write(root, "pkg/BUILD.out", "# new\n");
        write(root, "pkg/a.go", "package a\n");
        write(root, ".test-gitignore", "x\n");

        let f = Fixture::load(root).unwrap();
        assert_eq!(f.arguments, vec!["-mode=fix", "-repo_root=."]);
        assert_eq!(f.expected_exit_code, 1);
        assert_eq!(f.expected_stderr, "boom\n");
        assert_eq!(f.expected_stdout, "");
        let inputs: Vec<_> = f.inputs.keys().map(String::as_str).collect();
        assert_eq!(
            inputs,
            vec![".gitignore", "BUILD.bazel", "WORKSPACE", "pkg/a.go"]
        );
        let expected: Vec<_> = f.expected.keys().map(String::as_str).collect();
        assert_eq!(
            expected,
            vec![
                ".gitignore",
                "BUILD.bazel",
                "WORKSPACE",
                "pkg/BUILD",
                "pkg/a.go"
            ]
        );
        assert_eq!(f.inputs["BUILD.bazel"], b"# in\n");
        assert_eq!(f.expected["BUILD.bazel"], b"# out\n");
    }

    #[test]
    fn config_files_anywhere_are_config_and_last_wins() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "arguments.txt", "-a\n");
        write(dir.path(), "sub/arguments.txt", "-b\n");
        let f = Fixture::load(dir.path()).unwrap();
        assert_eq!(f.arguments, vec!["-b"]);
        assert!(f.inputs.is_empty());
    }

    #[test]
    fn a_root_module_is_config_and_a_nested_one_an_input() {
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            "MODULE.aspect",
            "use_generate_language(\"x.axl\", \"x\")\n",
        );
        write(dir.path(), "sub/MODULE.aspect", "");
        let f = Fixture::load(dir.path()).unwrap();
        assert_eq!(
            f.module.as_deref(),
            Some("use_generate_language(\"x.axl\", \"x\")\n")
        );
        assert_eq!(
            f.inputs.keys().collect::<Vec<_>>(),
            vec!["sub/MODULE.aspect"]
        );
    }

    #[test]
    fn bad_exit_code_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "expectedExitCode.txt", "one");
        assert!(Fixture::load(dir.path()).is_err());
    }

    #[test]
    fn materializes_inputs_only() {
        let src = tempfile::tempdir().unwrap();
        write(src.path(), "a/BUILD.in", "in");
        write(src.path(), "a/BUILD.out", "out");
        write(src.path(), "a/x.py", "x");
        let f = Fixture::load(src.path()).unwrap();
        let dest = tempfile::tempdir().unwrap();
        f.materialize(dest.path()).unwrap();
        assert_eq!(
            fs::read_to_string(dest.path().join("a/BUILD")).unwrap(),
            "in"
        );
        assert_eq!(fs::read_to_string(dest.path().join("a/x.py")).unwrap(), "x");
        assert!(!dest.path().join("a/BUILD.out").exists());
        assert!(!dest.path().join("a/BUILD.in").exists());
    }

    #[test]
    fn git_tracked_makes_a_work_tree_tracking_the_listed_ignored_files() {
        let src = tempfile::tempdir().unwrap();
        write(src.path(), ".test-gitignore", "*.gen\n");
        write(src.path(), "a.go", "");
        write(src.path(), "x.gen", "");
        write(src.path(), "y.gen", "");
        write(src.path(), GIT_TRACKED, "x.gen\n\n");
        let f = Fixture::load(src.path()).unwrap();
        assert_eq!(f.git_tracked, Some(vec!["x.gen".to_owned()]));
        assert!(!f.inputs.contains_key(GIT_TRACKED));
        let dest = tempfile::tempdir().unwrap();
        f.materialize(dest.path()).unwrap();
        let out = std::process::Command::new("git")
            .args(["ls-files"])
            .current_dir(dest.path())
            .env_remove("GIT_DIR")
            .env_remove("GIT_INDEX_FILE")
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            ".gitignore\na.go\nx.gen\n"
        );
        let mut files = Vec::new();
        walk(dest.path(), "", &mut files).unwrap();
        let files: Vec<_> = files.into_iter().map(|(rel, _)| rel).collect();
        assert_eq!(files, [".gitignore", "a.go", "x.gen", "y.gen"]);
    }

    #[test]
    fn wanted_renderings_by_directory() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "lib/BUILD.want", "want\n");
        write(dir.path(), "lib/sub/BUILD.want", "sub\n");
        write(dir.path(), "lib/BUILD.old", "");
        let f = Fixture::load(dir.path()).unwrap();
        let wanted = f.wanted_renderings();
        let dirs: Vec<_> = wanted.keys().map(String::as_str).collect();
        assert_eq!(dirs, vec!["lib", "lib/sub"]);
    }

    #[test]
    fn clean_output_redacts_and_trims() {
        let ws = Path::new("/tmp/ws");
        assert_eq!(
            clean_output("\r\nerror in /tmp/ws\\a\r\n\n", ws),
            "error in %WORKSPACEPATH%/a"
        );
    }
}
