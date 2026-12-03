//! Answering a build that asks for the `runinfo` aspect, as `ctx.bazel.run`
//! and `ctx.bazel.run_all` ask for it, from a fixture the test writes.
//!
//! `BASIL_RUNNABLES` names a JSON file mapping labels to what building them
//! produces:
//!
//! ```json
//! {
//!   "//tools/lint:eslint": {
//!     "executable": "#!/bin/sh\necho \"$@\"\n",
//!     "args": ["--from-attr"],
//!     "env": {"FROM_RULE": "1"},
//!     "runfiles": {"_main/tools/lint/config.json": "{}"},
//!     "fail": false
//!   }
//! }
//! ```
//!
//! Every field is optional. `executable` is the script body, `args` the
//! target's expanded `args` attribute, `env` its `RunEnvironmentInfo`, and
//! `runfiles` its data files keyed by runfiles path, the way the manifest
//! spells them (`_main/...` for the main repository). `fail` makes the target
//! fail to build. Labels are matched in their normalized form
//! ([`bazel::label::normalize_label`]), so any spelling of one works.
//!
//! The files land where Bazel puts them: under `<output_base>/execroot/_main`,
//! `bazel-out/<config>/bin/<package>/<name>` for the executable, its
//! `.aspect_runinfo.json` beside it, and `<name>.runfiles_manifest` naming the
//! executable, every runfile and `_repo_mapping`. The runfiles tree itself is
//! not built, as under `--nobuild_runfile_links`, so the CLI's own
//! materialization from the manifest is what a test exercises.
//!
//! The event stream is what Bazel writes for such a build: `BuildStarted`, the
//! workspace's execution root, then per target a `NamedSetOfFiles` and the
//! target's own `TargetCompleted` with its `default` group, and another set and
//! the aspect's `TargetCompleted` with its `aspect_runinfo` group, then
//! `BuildFinished`. A target with `fail` gets a failed `TargetCompleted` and no
//! aspect completion, and the build exits 1, as under `--keep_going`. A label
//! the fixture does not name is never reported, as Bazel reports an alias
//! under its actual label, so the build ends without it, its exit code untouched.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};

use axl_proto::build_event_stream::{
    BuildEvent, BuildEventId, File, NamedSetOfFiles, OutputGroup, TargetComplete, WorkspaceConfig,
    build_event::Payload,
    build_event_id::{
        ConfigurationId, Id, NamedSetOfFilesId, TargetCompletedId, WorkspaceConfigId,
    },
    file,
};
use bazel::command::run::RUNINFO_OUTPUT_GROUP;
use bazel::label::normalize_label;
use serde::Deserialize;

/// The environment variable naming the fixture.
const FIXTURE_ENV: &str = "BASIL_RUNNABLES";

/// The configuration basil builds in: its `bazel-out` directory and the id
/// its completions carry.
const CONFIGURATION: &str = "basil-fastbuild";

/// The main repository's name, in the execution root and in runfiles.
const MAIN_REPO: &str = "_main";

/// The symbol the `runinfo` aspect is applied by: `<file>%runinfo`.
const RUNINFO_SYMBOL: &str = "%runinfo";

/// One label's entry in the fixture.
#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct Target {
    #[serde(default)]
    executable: String,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
    #[serde(default)]
    runfiles: BTreeMap<String, String>,
    #[serde(default)]
    fail: bool,
}

/// The events and exit code for this build, when it asks for the `runinfo`
/// aspect and the test gave a fixture; `None` otherwise, leaving the build to
/// its scenario.
pub fn answer(args: &[String], verb: &str, output_base: &Path) -> Option<(Vec<BuildEvent>, i32)> {
    let aspect = runinfo_aspect(args)?;
    let fixture = std::env::var_os(FIXTURE_ENV)?;
    let text = fs::read_to_string(&fixture)
        .unwrap_or_else(|e| panic!("basil: reading {FIXTURE_ENV}={fixture:?}: {e}"));
    let fixture: HashMap<String, Target> = serde_json::from_str::<HashMap<String, Target>>(&text)
        .unwrap_or_else(|e| panic!("basil: parsing {FIXTURE_ENV}={fixture:?}: {e}"))
        .into_iter()
        .map(|(label, target)| (normalize_label(&label), target))
        .collect();
    let exec_root = output_base.join("execroot").join(MAIN_REPO);
    Some(events(&fixture, &targets(args, verb), &aspect, &exec_root))
}

/// The `--aspects` entry that applies the `runinfo` aspect, when the build also
/// requests its output group: what `ctx.bazel.run` and `run_all` inject.
fn runinfo_aspect(args: &[String]) -> Option<String> {
    let group = args.iter().any(|a| {
        a.strip_prefix("--output_groups=").is_some_and(|groups| {
            groups
                .split(',')
                .any(|g| g.trim_start_matches(['+', '-']) == RUNINFO_OUTPUT_GROUP)
        })
    });
    if !group {
        return None;
    }
    args.iter()
        .filter_map(|a| a.strip_prefix("--aspects="))
        .flat_map(|v| v.split(','))
        .find(|a| a.ends_with(RUNINFO_SYMBOL))
        .map(str::to_owned)
}

/// The build's target patterns: everything after `--`, else every non-flag
/// argument after the verb.
fn targets(args: &[String], verb: &str) -> Vec<String> {
    match args.iter().position(|a| a == "--") {
        Some(i) => args[i + 1..].to_vec(),
        None => args
            .iter()
            .skip_while(|a| *a != verb)
            .skip(1)
            .filter(|a| !a.starts_with('-'))
            .cloned()
            .collect(),
    }
}

fn events(
    fixture: &HashMap<String, Target>,
    patterns: &[String],
    aspect: &str,
    exec_root: &Path,
) -> (Vec<BuildEvent>, i32) {
    let mut events = vec![crate::build_started(), workspace_config(exec_root)];
    let mut code = 0;
    let mut next_set = 0;
    let mut seen = Vec::new();
    for pattern in patterns {
        let label = normalize_label(pattern);
        if seen.contains(&label) {
            continue;
        }
        seen.push(label.clone());
        let Some(target) = fixture.get(&label) else {
            continue;
        };
        if target.fail {
            code = 1;
            events.push(completed(&label, "", false, vec![]));
            continue;
        }
        let outputs = write_outputs(exec_root, &label, target);
        let mut set = |files: Vec<File>, events: &mut Vec<BuildEvent>| {
            let id = next_set.to_string();
            next_set += 1;
            events.push(named_set(&id, files));
            id
        };
        let default = set(vec![outputs.executable.clone()], &mut events);
        events.push(completed(&label, "", true, vec![("default", default)]));
        let runinfo = set(vec![outputs.runinfo, outputs.executable], &mut events);
        events.push(completed(
            &label,
            aspect,
            true,
            vec![(RUNINFO_OUTPUT_GROUP, runinfo)],
        ));
    }
    events.push(crate::build_finished(code, true));
    (events, code)
}

/// The BES files for a target's executable and its runinfo capture.
struct Outputs {
    executable: File,
    runinfo: File,
}

/// Write `target`'s executable, runinfo capture, runfiles and manifest under
/// `exec_root`, as building `label` with the `runinfo` aspect would.
fn write_outputs(exec_root: &Path, label: &str, target: &Target) -> Outputs {
    let (package, name) = package_and_name(label);
    let bin = exec_root.join("bazel-out").join(CONFIGURATION).join("bin");
    let short_path = if package.is_empty() {
        name.to_owned()
    } else {
        format!("{package}/{name}")
    };
    let exe = bin.join(&short_path);
    write(&exe, &target.executable);
    set_executable(&exe);

    let runinfo_path = format!("{short_path}.aspect_runinfo.json");
    let runinfo = serde_json::json!({
        "executable": short_path,
        "args": target.args,
        "environment": target.env,
        "inherited_environment": [],
        "tags": [],
        "runfiles": true,
        "runfiles_manifest": true,
    });
    write(&bin.join(&runinfo_path), &runinfo.to_string());

    let repo_mapping = bin.join(format!("{short_path}.repo_mapping"));
    write(&repo_mapping, "");
    let mut manifest = BTreeMap::new();
    manifest.insert(format!("{MAIN_REPO}/{short_path}"), exe.clone());
    manifest.insert("_repo_mapping".to_owned(), repo_mapping);
    for (path, content) in &target.runfiles {
        let file = runfile_output(&bin, path);
        write(&file, content);
        manifest.insert(path.clone(), file);
    }
    let text: String = manifest
        .iter()
        .map(|(path, file)| manifest_line(path, &file.to_string_lossy()))
        .collect();
    write(&bin.join(format!("{short_path}.runfiles_manifest")), &text);

    Outputs {
        executable: bes_file(&bin, &short_path),
        runinfo: bes_file(&bin, &runinfo_path),
    }
}

/// `//pkg/sub:name` as `("pkg/sub", "name")`. Only the main repository is
/// modelled.
fn package_and_name(label: &str) -> (&str, &str) {
    let rest = label.strip_prefix("//").unwrap_or_else(|| {
        panic!("basil: {FIXTURE_ENV} models main-repository labels only, not {label:?}")
    });
    rest.split_once(':')
        .unwrap_or_else(|| panic!("basil: normalized label without a name: {label:?}"))
}

/// Where a generated runfile lives: `_main/<path>` under `bin/<path>`, another
/// repository's `<repo>/<path>` under `bin/external/<repo>/<path>`.
fn runfile_output(bin: &Path, runfiles_path: &str) -> PathBuf {
    assert!(
        !runfiles_path.starts_with('/'),
        "basil: runfiles path {runfiles_path:?} is absolute"
    );
    match runfiles_path.strip_prefix(&format!("{MAIN_REPO}/")) {
        Some(path) => bin.join(path),
        None => bin.join("external").join(runfiles_path),
    }
}

/// One manifest line, in Bazel's escaped form when either side has a space,
/// newline or backslash.
fn manifest_line(path: &str, target: &str) -> String {
    let special = |s: &str| s.contains([' ', '\n', '\\']);
    if special(path) || special(target) {
        let escape = |s: &str| {
            s.replace('\\', "\\b")
                .replace(' ', "\\s")
                .replace('\n', "\\n")
        };
        format!(" {} {}\n", escape(path), escape(target))
    } else {
        format!("{path} {target}\n")
    }
}

fn bes_file(bin: &Path, short_path: &str) -> File {
    let path = bin.join(short_path);
    File {
        path_prefix: vec!["bazel-out".into(), CONFIGURATION.into(), "bin".into()],
        name: short_path.to_owned(),
        length: fs::metadata(&path).map(|m| m.len() as i64).unwrap_or(0),
        file: Some(file::File::Uri(format!("file://{}", path.display()))),
        ..Default::default()
    }
}

fn write(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .unwrap_or_else(|e| panic!("basil: creating {}: {e}", parent.display()));
    }
    fs::write(path, content).unwrap_or_else(|e| panic!("basil: writing {}: {e}", path.display()));
}

#[cfg(unix)]
fn set_executable(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o755))
        .unwrap_or_else(|e| panic!("basil: chmod {}: {e}", path.display()));
}

#[cfg(not(unix))]
fn set_executable(_path: &Path) {}

fn workspace_config(exec_root: &Path) -> BuildEvent {
    BuildEvent {
        id: Some(BuildEventId {
            id: Some(Id::Workspace(WorkspaceConfigId {})),
        }),
        payload: Some(Payload::WorkspaceInfo(WorkspaceConfig {
            local_exec_root: exec_root.to_string_lossy().into_owned(),
        })),
        ..Default::default()
    }
}

fn named_set(id: &str, files: Vec<File>) -> BuildEvent {
    BuildEvent {
        id: Some(BuildEventId {
            id: Some(Id::NamedSet(NamedSetOfFilesId { id: id.to_owned() })),
        }),
        payload: Some(Payload::NamedSetOfFiles(NamedSetOfFiles {
            files,
            ..Default::default()
        })),
        ..Default::default()
    }
}

/// A `TargetCompleted` for `label`, the target's own when `aspect` is empty,
/// with each `(group, file set id)`.
pub(crate) fn completed(
    label: &str,
    aspect: &str,
    success: bool,
    groups: Vec<(&str, String)>,
) -> BuildEvent {
    BuildEvent {
        id: Some(BuildEventId {
            id: Some(Id::TargetCompleted(TargetCompletedId {
                label: label.to_owned(),
                configuration: Some(ConfigurationId {
                    id: CONFIGURATION.to_owned(),
                }),
                aspect: aspect.to_owned(),
            })),
        }),
        payload: Some(Payload::Completed(TargetComplete {
            success,
            output_group: groups
                .into_iter()
                .map(|(name, set)| OutputGroup {
                    name: name.to_owned(),
                    file_sets: vec![NamedSetOfFilesId { id: set }],
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        })),
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn only_a_build_that_requests_the_runinfo_group_is_answered() {
        let aspect = "--aspects=@bazel_tools//aspect_0:aspect.bzl%runinfo";
        assert_eq!(
            runinfo_aspect(&argv(&["build", aspect, "--output_groups=+aspect_runinfo"])),
            Some("@bazel_tools//aspect_0:aspect.bzl%runinfo".to_owned())
        );
        assert_eq!(runinfo_aspect(&argv(&["build", aspect])), None);
        assert_eq!(
            runinfo_aspect(&argv(&["build", "--output_groups=+other"])),
            None
        );
    }

    #[test]
    fn targets_follow_the_separator_or_the_verb() {
        assert_eq!(
            targets(&argv(&["--x", "build", "--y", "--", "//a", "b"]), "build"),
            argv(&["//a", "b"])
        );
        assert_eq!(
            targets(&argv(&["--x", "build", "--y", "//a"]), "build"),
            argv(&["//a"])
        );
    }

    #[test]
    fn manifest_lines_escape_as_bazel_does() {
        assert_eq!(manifest_line("_main/a", "/x/a"), "_main/a /x/a\n");
        assert_eq!(
            manifest_line("_main/a b", "/x/a\\b"),
            " _main/a\\sb /x/a\\bb\n"
        );
        let parsed = bazel::runfiles::parse_manifest(&manifest_line("_main/a b", "/x/a\\b"));
        assert_eq!(parsed[0].path, "_main/a b");
        assert_eq!(parsed[0].target, Some(PathBuf::from("/x/a\\b")));
    }

    #[test]
    fn a_build_reports_every_fixture_target_and_skips_the_rest() {
        let root = std::env::temp_dir().join(format!("basil-runnables-{}", std::process::id()));
        let fixture = HashMap::from([
            (
                "//tools:ok".to_owned(),
                Target {
                    executable: "#!/bin/sh\n".into(),
                    runfiles: BTreeMap::from([("_main/tools/data.txt".into(), "data".into())]),
                    ..Default::default()
                },
            ),
            (
                "//tools:broken".to_owned(),
                Target {
                    fail: true,
                    ..Default::default()
                },
            ),
        ]);
        let (events, code) = events(
            &fixture,
            &argv(&["//tools:ok", "//tools:missing", "//tools:broken"]),
            "a%runinfo",
            &root,
        );
        assert_eq!(code, 1);
        let completions: Vec<(String, String, bool)> = events
            .iter()
            .filter_map(|e| match (&e.id.as_ref()?.id, &e.payload) {
                (Some(Id::TargetCompleted(id)), Some(Payload::Completed(tc))) => {
                    Some((id.label.clone(), id.aspect.clone(), tc.success))
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            completions,
            vec![
                ("//tools:ok".into(), "".into(), true),
                ("//tools:ok".into(), "a%runinfo".into(), true),
                ("//tools:broken".into(), "".into(), false),
            ]
        );
        let bin = root.join("bazel-out").join(CONFIGURATION).join("bin");
        let manifest = fs::read_to_string(bin.join("tools/ok.runfiles_manifest")).unwrap();
        let entries = bazel::runfiles::parse_manifest(&manifest);
        let paths: Vec<&str> = entries.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(
            paths,
            vec!["_main/tools/data.txt", "_main/tools/ok", "_repo_mapping"]
        );
        assert_eq!(
            fs::read_to_string(bin.join("tools/data.txt")).unwrap(),
            "data"
        );
        let _ = fs::remove_dir_all(&root);
    }
}
