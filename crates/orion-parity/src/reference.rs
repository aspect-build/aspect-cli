//! The reference engine: runs the pinned reference generator binaries from
//! `orion/parity/reference/` as subprocesses, one per case, on the case's temporary
//! tree. It is a self-test of the harness and the imported fixtures: every case
//! should pass against the reference that settled its expected output. It is not
//! part of CI.
//!
//! The binaries come from the manifest `orion/parity/reference/build.sh` prints, or
//! from the manifest file named by `ORION_REFERENCE_MANIFEST`.
//!
//! Each case runs as Gazelle's test runners run it: in the case root, with
//! `BUILD_WORKSPACE_DIRECTORY` set to it, the case's arguments and environment,
//! and otherwise only `PATH` and a private `HOME`. The upstream tests use binaries
//! built with exactly the case's languages; the pinned binaries hold more, so the
//! engine narrows them:
//!
//! - `gazelle-v2` cases run the `gazelle` binary with `-lang=<languages>,defaults`
//!   (v2's `gazelle_binary` always adds `defaults`), unless the arguments already
//!   pass `-lang`.
//! - `aspect-gazelle` cases run the `aspect_gazelle` binary with `-bzlmod` and
//!   `ENABLE_LANGUAGES` from the case environment, or from its languages. That
//!   binary links an older buildtools than the one release Orion formats as, so
//!   each BUILD file it writes is then formatted again with the manifest's
//!   `buildfmt`, the `build.Format` oracle at that release ([`Reformat`]).
//!
//! Skipped: cases with a recorded `reference_skew`, `generated_rules` cases (the
//! binary has no generate-only mode), `gazelle-v1` cases (no v1 binary is built),
//! and cases whose languages the binary lacks, such as Gazelle's internal test
//! languages. Every other case should pass; a failure is an import or translation
//! bug to fix, or a skew to record in `orion/parity/import/sources.json`.

use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use crate::compare::is_build_file;
use crate::corpus::Oracle;
use crate::engine::{Engine, EngineInput, EngineOutput};

/// How long one case may run before it is killed.
const TIMEOUT: Duration = Duration::from_secs(120);

/// Gazelle subcommands; flags the engine adds go after one of these.
const COMMANDS: &[&str] = &["update", "fix", "update-repos", "help"];

pub struct ReferenceEngine {
    gazelle: PathBuf,
    aspect_gazelle: PathBuf,
    buildfmt: PathBuf,
}

#[derive(Deserialize)]
struct Manifest {
    binaries: Binaries,
}

#[derive(Deserialize)]
struct Binaries {
    gazelle: PathBuf,
    aspect_gazelle: PathBuf,
    buildfmt: PathBuf,
}

impl ReferenceEngine {
    /// Finds the reference binaries through `ORION_REFERENCE_MANIFEST` or by running
    /// `<parity_dir>/reference/build.sh`, which builds them on a cold cache.
    pub fn locate(parity_dir: &Path) -> Result<ReferenceEngine> {
        let manifest = match std::env::var_os("ORION_REFERENCE_MANIFEST") {
            Some(path) => std::fs::read_to_string(&path)
                .with_context(|| format!("reading {}", PathBuf::from(&path).display()))?,
            None => {
                let script = parity_dir.join("reference/build.sh");
                let out = Command::new(&script)
                    .stderr(Stdio::inherit())
                    .output()
                    .with_context(|| format!("running {}", script.display()))?;
                if !out.status.success() {
                    bail!("{} failed: {}", script.display(), out.status);
                }
                String::from_utf8(out.stdout).context("build.sh printed non-UTF-8")?
            }
        };
        let manifest: Manifest =
            serde_json::from_str(&manifest).context("parsing the reference manifest")?;
        for bin in [
            &manifest.binaries.gazelle,
            &manifest.binaries.aspect_gazelle,
            &manifest.binaries.buildfmt,
        ] {
            if !bin.is_file() {
                bail!("reference binary {} does not exist", bin.display());
            }
        }
        Ok(ReferenceEngine {
            gazelle: manifest.binaries.gazelle,
            aspect_gazelle: manifest.binaries.aspect_gazelle,
            buildfmt: manifest.binaries.buildfmt,
        })
    }

    /// The binary, extra flags and extra environment for a case, or why it is
    /// skipped.
    fn plan(&self, input: &EngineInput<'_>) -> std::result::Result<Plan, String> {
        if let Some(reason) = input.reference_skew {
            return Err(format!("recorded reference skew: {reason}"));
        }
        if let Some(feature) = input.orion_only {
            return Err(format!(
                "an Orion-only case, which no reference runs: {feature}"
            ));
        }
        if input.oracle == Oracle::GeneratedRules {
            return Err("generated_rules cases need a generate-only mode".into());
        }
        match input.reference {
            "gazelle-v2" => {
                let mut langs = map_languages(input.languages, gazelle_language)?;
                langs.push("defaults".into());
                let flags = if has_flag(input.arguments, "lang") {
                    vec![]
                } else {
                    vec![format!("-lang={}", langs.join(","))]
                };
                Ok(Plan {
                    binary: self.gazelle.clone(),
                    flags,
                    env: BTreeMap::new(),
                })
            }
            "aspect-gazelle" => {
                let mut env = BTreeMap::new();
                if !input.env.contains_key("ENABLE_LANGUAGES") {
                    let langs = map_languages(input.languages, aspect_gazelle_language)?;
                    env.insert("ENABLE_LANGUAGES".to_string(), langs.join(","));
                }
                let flags = if has_flag(input.arguments, "bzlmod") {
                    vec![]
                } else {
                    vec!["-bzlmod".into()]
                };
                Ok(Plan {
                    binary: self.aspect_gazelle.clone(),
                    flags,
                    env,
                })
            }
            "gazelle-v1" => Err("no Gazelle v1 reference binary is built".into()),
            other => Err(format!("unknown reference {other:?}")),
        }
    }
}

impl ReferenceEngine {
    /// The command that runs the reference on a case, with `home` as its
    /// `HOME`, or why the case is skipped. Its standard streams are left to
    /// the caller.
    pub fn command(
        &self,
        input: &EngineInput<'_>,
        home: &Path,
    ) -> std::result::Result<Command, String> {
        let plan = self.plan(input)?;
        let mut cmd = Command::new(&plan.binary);
        cmd.args(with_flags(input.arguments, &plan.flags))
            .current_dir(input.root)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", home)
            .env("BUILD_WORKSPACE_DIRECTORY", input.root)
            .stdin(Stdio::null());
        cmd.envs(input.env.iter().chain(plan.env.iter()));
        Ok(cmd)
    }

    /// The step that formats what the reference writes on a case as the synced
    /// buildtools release formats it, taken before the run, or `None` when the
    /// reference already formats as that release (every reference but
    /// `aspect-gazelle`).
    pub fn reformat(&self, input: &EngineInput<'_>) -> Result<Option<Reformat>> {
        if input.reference != "aspect-gazelle" {
            return Ok(None);
        }
        let names = flag_values(input.arguments, "build_file_name");
        let before = build_files(input.root, &names)?;
        Ok(Some(Reformat {
            buildfmt: self.buildfmt.clone(),
            root: input.root.to_path_buf(),
            names,
            before,
        }))
    }
}

#[derive(Debug)]
struct Plan {
    binary: PathBuf,
    flags: Vec<String>,
    env: BTreeMap<String, String>,
}

impl Engine for ReferenceEngine {
    fn name(&self) -> &str {
        "reference"
    }

    fn skip_reason(&self, input: &EngineInput<'_>) -> Option<String> {
        self.plan(input).err()
    }

    fn run(&self, input: &EngineInput<'_>) -> EngineOutput {
        let home = match tempfile::Builder::new()
            .prefix("orion-parity-home-")
            .tempdir()
        {
            Ok(home) => home,
            Err(e) => return failure(format!("creating HOME: {e}")),
        };
        let cmd = match self.command(input, home.path()) {
            Ok(cmd) => cmd,
            Err(reason) => return failure(format!("skipped case reached run: {reason}")),
        };
        let reformat = match self.reformat(input) {
            Ok(reformat) => reformat,
            Err(e) => return failure(format!("reading the case tree: {e:#}")),
        };
        let mut out = run_bounded(cmd, TIMEOUT);
        if let Some(Err(e)) = reformat.map(Reformat::apply) {
            out.exit_code = -1;
            out.stderr
                .push_str(&format!("orion-parity: formatting with buildfmt: {e:#}\n"));
        }
        out
    }
}

/// Formats the build files a reference run writes as the synced buildtools
/// release formats them, for a reference that links another buildtools (see
/// [`ReferenceEngine::reformat`]). It holds the bytes of the case tree's build
/// files from before the run; [`Reformat::apply`] then formats, with `buildfmt`
/// and as a BUILD file, each build file that is new or whose bytes changed.
/// Every file a Gazelle run writes is a build file, formatted whole by its own
/// buildtools.
///
/// A build file is one [`is_build_file`] names (`BUILD`, `BUILD.<anything>`)
/// or one the case's `-build_file_name` flags name; `.bzl`, `WORKSPACE` and
/// other files a run writes, such as `update-repos` output, are left as
/// written.
///
/// Only the files the reference writes are formatted: a build file it leaves
/// alone because its own buildtools considers it formatted stays as it is even
/// when the synced release would format it differently, and what it prints to
/// stdout, such as a `-mode=diff` diff, stays in its own layout.
pub struct Reformat {
    buildfmt: PathBuf,
    root: PathBuf,
    names: Vec<String>,
    before: BTreeMap<PathBuf, Vec<u8>>,
}

impl Reformat {
    /// Formats the build files the run wrote. It fails when `buildfmt` does not
    /// run, or does not parse one of them; the error carries its stderr, which
    /// names each file.
    pub fn apply(self) -> Result<()> {
        let written: Vec<PathBuf> = build_files(&self.root, &self.names)?
            .into_iter()
            .filter(|(path, bytes)| self.before.get(path) != Some(bytes))
            .map(|(path, _)| path)
            .collect();
        if written.is_empty() {
            return Ok(());
        }
        let mut batch = String::new();
        for path in &written {
            let path = path.to_str().context("a non-UTF-8 path")?;
            batch.push_str(&format!("BUILD\t{path}\t{path}\n"));
        }
        let mut child = Command::new(&self.buildfmt)
            .arg("-batch")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .with_context(|| format!("running {}", self.buildfmt.display()))?;
        // Written on a thread so that buildfmt cannot stall on a full stderr pipe
        // while this one waits to write its input.
        let mut stdin = child.stdin.take().expect("piped");
        let writer = std::thread::spawn(move || stdin.write_all(batch.as_bytes()));
        let output = child.wait_with_output()?;
        let wrote = writer.join().expect("the stdin writer panicked");
        let stderr = String::from_utf8_lossy(&output.stderr);
        match output.status.code() {
            Some(0) => Ok(wrote.context("writing to buildfmt")?),
            Some(1) => bail!("buildfmt cannot parse what the reference wrote:\n{stderr}"),
            _ => bail!(
                "{} failed ({}):\n{stderr}",
                self.buildfmt.display(),
                output.status
            ),
        }
    }
}

/// The bytes of each build file under `root` (see [`Reformat`]), by path;
/// `.git` and symlinks are not entered.
fn build_files(root: &Path, names: &[String]) -> Result<BTreeMap<PathBuf, Vec<u8>>> {
    fn walk(dir: &Path, names: &[String], out: &mut BTreeMap<PathBuf, Vec<u8>>) -> Result<()> {
        for entry in fs::read_dir(dir).with_context(|| format!("reading {}", dir.display()))? {
            let entry = entry?;
            let ty = entry.file_type()?;
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if ty.is_dir() && name != ".git" {
                walk(&entry.path(), names, out)?;
            } else if ty.is_file() && (is_build_file(&name) || names.iter().any(|n| *n == name)) {
                let path = entry.path();
                let bytes =
                    fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
                out.insert(path, bytes);
            }
        }
        Ok(())
    }
    let mut out = BTreeMap::new();
    walk(root, names, &mut out)?;
    Ok(out)
}

/// Runs `cmd`, killing it after `timeout`. Output is read on threads so a full
/// pipe cannot stall the child.
fn run_bounded(mut cmd: Command, timeout: Duration) -> EngineOutput {
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(e) => return failure(format!("spawning the reference: {e}")),
    };
    let mut stdout = child.stdout.take().expect("piped");
    let mut stderr = child.stderr.take().expect("piped");
    let out_reader = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = stdout.read_to_string(&mut s);
        s
    });
    let err_reader = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = stderr.read_to_string(&mut s);
        s
    });
    let start = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if start.elapsed() > timeout => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(5)),
            Err(_) => break None,
        }
    };
    let stdout = out_reader.join().unwrap_or_default();
    let mut stderr = err_reader.join().unwrap_or_default();
    let exit_code = match status {
        Some(status) => status.code().unwrap_or(-1),
        None => {
            stderr.push_str(&format!(
                "orion-parity: killed after {}s\n",
                timeout.as_secs()
            ));
            -1
        }
    };
    EngineOutput {
        exit_code,
        stdout,
        stderr,
        ..EngineOutput::default()
    }
}

fn failure(message: String) -> EngineOutput {
    EngineOutput {
        exit_code: -1,
        stderr: message + "\n",
        ..Default::default()
    }
}

fn map_languages(
    languages: &[String],
    map: fn(&str) -> Option<&'static str>,
) -> std::result::Result<Vec<String>, String> {
    languages
        .iter()
        .map(|l| {
            map(l)
                .map(String::from)
                .ok_or_else(|| format!("the reference binary has no {l:?} language"))
        })
        .collect()
}

/// The `gazelle` binary's name for an Orion language.
pub(crate) fn gazelle_language(lang: &str) -> Option<&'static str> {
    Some(match lang {
        "go" => "go",
        "proto" => "proto",
        "visibility" => "defaults",
        "bzl" => "starlark",
        "python" => "py",
        "cc" => "cc",
        _ => return None,
    })
}

/// The `aspect_gazelle` binary's `ENABLE_LANGUAGES` name for an Orion language.
fn aspect_gazelle_language(lang: &str) -> Option<&'static str> {
    Some(match lang {
        "js" => "js",
        "kotlin" => "kotlin",
        "orion" => "orion",
        "proto" => "proto",
        "go" => "go",
        "bzl" => "starlark",
        "python" => "python",
        "cc" => "cc",
        "buf" => "buf",
        "visibility" => "visibility_extension",
        _ => return None,
    })
}

/// Whether `args` pass flag `name` as `-name`, `--name`, `-name=...` or `--name=...`.
fn has_flag(args: &[String], name: &str) -> bool {
    args.iter().any(|a| {
        let Some(a) = a.strip_prefix("--").or_else(|| a.strip_prefix('-')) else {
            return false;
        };
        a == name
            || a.strip_prefix(name)
                .is_some_and(|rest| rest.starts_with('='))
    })
}

/// The comma-separated values of every `-name` flag in `args` (`-name=v`,
/// `-name v`, or with `--`), in order.
fn flag_values(args: &[String], name: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut args = args.iter();
    while let Some(a) = args.next() {
        let Some(flag) = a.strip_prefix("--").or_else(|| a.strip_prefix('-')) else {
            continue;
        };
        let value = match flag.strip_prefix(name) {
            Some("") => args.next().map(String::as_str),
            Some(rest) => rest.strip_prefix('='),
            None => None,
        };
        out.extend(
            value
                .into_iter()
                .flat_map(|v| v.split(','))
                .filter(|v| !v.is_empty())
                .map(String::from),
        );
    }
    out
}

/// `args` with `flags` inserted after a leading subcommand, or in front.
fn with_flags(args: &[String], flags: &[String]) -> Vec<String> {
    let at = usize::from(args.first().is_some_and(|a| COMMANDS.contains(&a.as_str())));
    let mut out = args[..at].to_vec();
    out.extend(flags.iter().cloned());
    out.extend(args[at..].iter().cloned());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn flags_go_after_the_subcommand() {
        let flags = strings(&["-lang=go,defaults"]);
        assert_eq!(
            with_flags(&strings(&["fix", "-go_prefix=x"]), &flags),
            strings(&["fix", "-lang=go,defaults", "-go_prefix=x"])
        );
        assert_eq!(
            with_flags(&strings(&["a"]), &flags),
            strings(&["-lang=go,defaults", "a"])
        );
        assert_eq!(with_flags(&[], &flags), flags);
    }

    #[test]
    fn detects_flags() {
        assert!(has_flag(&strings(&["-lang=go"]), "lang"));
        assert!(has_flag(&strings(&["--bzlmod"]), "bzlmod"));
        assert!(!has_flag(&strings(&["-language=go", "lang"]), "lang"));
    }

    #[test]
    fn maps_languages_or_explains() {
        assert_eq!(
            map_languages(&strings(&["proto", "python"]), gazelle_language).unwrap(),
            strings(&["proto", "py"])
        );
        assert!(
            map_languages(&strings(&["test_filegroup"]), gazelle_language)
                .unwrap_err()
                .contains("test_filegroup")
        );
        assert_eq!(
            map_languages(&strings(&["visibility", "bzl"]), aspect_gazelle_language).unwrap(),
            strings(&["visibility_extension", "starlark"])
        );
    }

    fn input<'a>(
        reference: &'a str,
        languages: &'a [String],
        arguments: &'a [String],
        env: &'a BTreeMap<String, String>,
    ) -> EngineInput<'a> {
        EngineInput {
            root: Path::new("/nonexistent"),
            arguments,
            env,
            module: None,
            languages,
            reference,
            reference_skew: None,
            orion_only: None,
            oracle: Oracle::Tree,
        }
    }

    #[test]
    fn plans_each_reference() {
        let engine = ReferenceEngine {
            gazelle: "/g".into(),
            aspect_gazelle: "/a".into(),
            buildfmt: "/f".into(),
        };
        let no_env = BTreeMap::new();
        let langs = strings(&["proto", "go"]);
        let fix = strings(&["fix"]);

        let plan = engine
            .plan(&input("gazelle-v2", &langs, &fix, &no_env))
            .unwrap();
        assert_eq!(plan.binary, PathBuf::from("/g"));
        assert_eq!(plan.flags, strings(&["-lang=proto,go,defaults"]));
        let own_lang = strings(&["-lang=go"]);
        assert!(
            engine
                .plan(&input("gazelle-v2", &langs, &own_lang, &no_env))
                .unwrap()
                .flags
                .is_empty()
        );

        let js = strings(&["proto", "js"]);
        let plan = engine
            .plan(&input("aspect-gazelle", &js, &[], &no_env))
            .unwrap();
        assert_eq!(plan.binary, PathBuf::from("/a"));
        assert_eq!(plan.flags, strings(&["-bzlmod"]));
        assert_eq!(
            plan.env.get("ENABLE_LANGUAGES").map(String::as_str),
            Some("proto,js")
        );
        let env = BTreeMap::from([("ENABLE_LANGUAGES".to_string(), "js".to_string())]);
        assert!(
            engine
                .plan(&input("aspect-gazelle", &js, &[], &env))
                .unwrap()
                .env
                .is_empty()
        );

        assert!(
            engine
                .plan(&input("gazelle-v1", &langs, &[], &no_env))
                .is_err()
        );
        let test_lang = strings(&["test_filegroup"]);
        assert!(
            engine
                .plan(&input("gazelle-v2", &test_lang, &[], &no_env))
                .is_err()
        );
        let mut skewed = input("gazelle-v2", &langs, &[], &no_env);
        skewed.reference_skew = Some("core differs");
        assert!(engine.plan(&skewed).unwrap_err().contains("core differs"));
        let mut generated = input("gazelle-v2", &langs, &[], &no_env);
        generated.oracle = Oracle::GeneratedRules;
        assert!(engine.plan(&generated).is_err());
    }

    /// A stand-in for `buildfmt -batch` at `dir/buildfmt`: writes each OUTPUT as
    /// NAME followed by the input, and fails with exit 1 on an input that
    /// holds `unparseable`, as buildfmt does on a syntax error.
    fn fake_buildfmt(dir: &Path) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let buildfmt = dir.join("buildfmt");
        fs::write(
            &buildfmt,
            r#"#!/bin/sh
failed=0
while IFS="$(printf '\t')" read -r name in out; do
  if grep -q unparseable "$in"; then
    echo "buildfmt: $in: syntax error" >&2
    failed=1
    continue
  fi
  { echo "$name"; cat "$in"; } > "$out.tmp" && mv "$out.tmp" "$out"
done
exit $failed
"#,
        )
        .unwrap();
        fs::set_permissions(&buildfmt, fs::Permissions::from_mode(0o755)).unwrap();
        buildfmt
    }

    fn reformat_of(buildfmt: &Path, root: &Path, names: &[&str]) -> Reformat {
        let names = strings(names);
        Reformat {
            buildfmt: buildfmt.to_path_buf(),
            root: root.to_path_buf(),
            before: build_files(root, &names).unwrap(),
            names,
        }
    }

    #[test]
    fn formats_only_the_build_files_a_run_writes() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("case");
        fs::create_dir_all(root.join("pkg")).unwrap();
        fs::write(root.join("BUILD.bazel"), "untouched\n").unwrap();
        fs::write(root.join("pkg/BUILD.bazel"), "old\n").unwrap();
        fs::write(root.join("pkg/BUCK"), "old\n").unwrap();
        let buildfmt = fake_buildfmt(tmp.path());
        let reformat = reformat_of(&buildfmt, &root, &["BUCK"]);
        // Same size, and likely the same modification time: only the bytes tell.
        fs::write(root.join("pkg/BUILD.bazel"), "new\n").unwrap();
        fs::write(root.join("pkg/BUCK"), "new\n").unwrap();
        fs::write(root.join("pkg/BUILD"), "created\n").unwrap();
        fs::write(root.join("pkg/deps.bzl"), "written\n").unwrap();
        fs::write(root.join("WORKSPACE"), "written\n").unwrap();
        reformat.apply().unwrap();
        let read = |p: &str| fs::read_to_string(root.join(p)).unwrap();
        assert_eq!(read("BUILD.bazel"), "untouched\n");
        assert_eq!(read("pkg/BUILD.bazel"), "BUILD\nnew\n");
        assert_eq!(read("pkg/BUCK"), "BUILD\nnew\n");
        assert_eq!(read("pkg/BUILD"), "BUILD\ncreated\n");
        assert_eq!(read("pkg/deps.bzl"), "written\n");
        assert_eq!(read("WORKSPACE"), "written\n");
    }

    #[test]
    fn a_written_file_buildfmt_cannot_parse_fails_naming_it() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("case");
        fs::create_dir_all(&root).unwrap();
        let buildfmt = fake_buildfmt(tmp.path());
        let reformat = reformat_of(&buildfmt, &root, &[]);
        fs::write(root.join("BUILD"), "unparseable\n").unwrap();
        let err = format!("{:#}", reformat.apply().unwrap_err());
        assert!(err.contains("cannot parse"), "{err}");
        assert!(
            err.contains(&format!("{}: syntax error", root.join("BUILD").display())),
            "{err}"
        );
    }

    #[test]
    fn a_failing_buildfmt_reports_its_stderr() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("case");
        fs::create_dir_all(&root).unwrap();
        let buildfmt = tmp.path().join("buildfmt");
        fs::write(
            &buildfmt,
            "#!/bin/sh\necho 'buildfmt: malformed batch line' >&2\nexit 2\n",
        )
        .unwrap();
        fs::set_permissions(&buildfmt, fs::Permissions::from_mode(0o755)).unwrap();
        let reformat = reformat_of(&buildfmt, &root, &[]);
        fs::write(root.join("BUILD"), "x\n").unwrap();
        let err = format!("{:#}", reformat.apply().unwrap_err());
        assert!(err.contains("malformed batch line"), "{err}");
    }

    #[test]
    fn reads_flag_values_in_either_form() {
        let args = strings(&[
            "update",
            "-build_file_name=BUILD,BUILD.bazel",
            "--build_file_name",
            "BUCK",
            "-build_file_names=x",
        ]);
        assert_eq!(
            flag_values(&args, "build_file_name"),
            ["BUILD", "BUILD.bazel", "BUCK"]
        );
    }

    #[test]
    fn bounded_run_captures_output_and_kills_on_timeout() {
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", "echo out; echo err >&2; exit 3"]);
        let out = run_bounded(cmd, Duration::from_secs(10));
        assert_eq!(
            (out.exit_code, out.stdout.as_str(), out.stderr.as_str()),
            (3, "out\n", "err\n")
        );

        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", "sleep 5"]);
        let out = run_bounded(cmd, Duration::from_millis(100));
        assert_eq!(out.exit_code, -1);
        assert!(out.stderr.contains("killed"));
    }
}
