//! The `runnable` scenario: build each target on the command line for
//! running, as `aspect run` asks Bazel to, so a test can run what it built.
//!
//! The targets are the arguments after `--`, where the CLI puts them. Each
//! is `//pkg:name`, described by `pkg/name.basil.json` in the workspace, a
//! stand-in for its BUILD rule:
//!
//! ```json
//! {"executable": "name.sh", "inputs": ["lib.sh"], "action": "spawn",
//!  "data": ["data.txt"], "args": ["--flag"], "env": {"KEY": "value"},
//!  "tags": ["some_tag"], "module_lock": true}
//! ```
//!
//! Paths are relative to the package, as a BUILD file's are. Only
//! `executable` is required. A rule file of `{"actual": "//pkg:other"}`
//! makes the target an alias: the build builds `//pkg:other` and reports
//! its outputs under the alias's label, as Bazel reports an `alias`. With
//! `module_lock`, the build writes the
//! workspace's `MODULE.bazel.lock` when there is none, as Bazel does on a
//! workspace's first build. A label in another form, a missing or
//! malformed rule file, or a missing source fails the build with exit code 1
//! and no events for the target, as a broken BUILD file does.
//!
//! Each build writes the target's outputs under the execution root,
//! `<output base>/execroot/_main` (see [`crate::output_base`]):
//!
//! - `bazel-out/basil-fastbuild/bin/pkg/name`: the executable. One action
//!   makes it from `executable` and `inputs`, of the kind `action` names:
//!   `spawn` (the default) copies `executable`; `symlink` links to it, as
//!   `sh_binary` does, so the source itself must be executable; `write`
//!   writes its content, as `expand_template` does, with no spawn. `inputs`
//!   are files the action reads without changing what it writes, as a
//!   comment is in a compiled source.
//! - `name.runfiles_manifest` beside it: the executable as `_main/pkg/name`
//!   and each `data` file as `_main/pkg/<file>`, pointing at the source in the
//!   workspace, as Bazel's manifest points at a source file. Paths are written
//!   unescaped, so none may contain a space.
//! - `name.aspect_runinfo.json` beside it: what the `runinfo` aspect records.
//!
//! The action runs when the content of any of its inputs differs from the
//! last build's, or its output is missing, as an action-cache miss does. A
//! spawn or symlink action that runs is listed in the
//! `--execution_log_compact_file` the build writes, even when its output
//! comes out byte-identical; a write action never is, as Bazel logs none.
//! The log is written whenever asked for, empty when nothing ran: it tells a
//! `--watch` session which outputs a rebuild touched, as a real build's does.
//! The action cache is `<output base>/basil-action-cache`. A file whose
//! content is unchanged is left alone, and one that changed is replaced by a
//! rename, so a running executable is never written over.
//!
//! The event stream reports the execution root, then for each target its
//! default output group (the executable) and, under the `--aspects` the
//! command line names, its `aspect_runinfo` group (the capture and the
//! executable).
//!
//! The output base must be the same for every build of a session, or each
//! build's executable is a new path: set `BASIL_OUTPUT_BASE` or
//! `BASIL_SERVER_PID`.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process;

use axl_proto::build_event_stream::{
    BuildEvent, BuildEventId, File, NamedSetOfFiles, OutputGroup, TargetComplete, WorkspaceConfig,
    build_event::Payload,
    build_event_id::{Id, NamedSetOfFilesId, TargetCompletedId, WorkspaceConfigId},
    file,
};
use axl_proto::tools::protos::{ExecLogEntry, exec_log_entry};
use bazel::command::run::RUNINFO_OUTPUT_GROUP;
use serde_json::{Value, json};

use crate::{ExitBehavior, Scenario, build_finished, build_started, write_scenario};

/// The configuration directory outputs go under, `bazel-out/<config>/bin`.
const CONFIG: &str = "basil-fastbuild";

/// The aspect a target's `aspect_runinfo` group is reported under when the
/// command line names none.
const DEFAULT_ASPECT: &str = "@@bazel_tools//aspect:aspect.bzl%runinfo";

/// An action a build ran, by the exec-root-relative path of its output.
#[derive(Debug, PartialEq)]
enum Executed {
    Spawn(String),
    Symlink { output: String, input: String },
    Write(String),
}

/// One target, built.
struct Built {
    events: Vec<BuildEvent>,
    executed: Vec<Executed>,
}

/// Build the targets on the command line, write the execution log and the
/// event stream, and exit 0, or 1 when any target failed.
pub fn run_runnable(
    args: &[String],
    verb: &str,
    bes_path: Option<&str>,
    execlog_path: Option<&str>,
) -> ! {
    let workspace = workspace_root();
    let output_base = crate::output_base(crate::server_pid(args, verb));
    let aspect = bazel::rc::last_flag_value(args, "--aspects", verb)
        .unwrap_or_else(|| DEFAULT_ASPECT.to_owned());
    let (events, executed, code) = build_all(&workspace, &output_base, targets(args), &aspect);

    if let Some(path) = execlog_path {
        crate::write_execlog_entries(path, execlog(&executed));
    }
    if let Some(path) = bes_path {
        let scenario = Scenario {
            attempts: vec![events],
            exit: ExitBehavior::Code(code),
            ..Default::default()
        };
        write_scenario(path, &scenario, None);
    }
    process::exit(code);
}

/// Build `labels`: the build's events, the actions it ran, and its exit code.
fn build_all(
    workspace: &Path,
    output_base: &Path,
    labels: &[String],
    aspect: &str,
) -> (Vec<BuildEvent>, Vec<Executed>, i32) {
    let exec_root = output_base.join("execroot").join("_main");
    let cache = output_base.join("basil-action-cache");
    let mut events = vec![build_started(), workspace_info(&exec_root)];
    let mut executed = Vec::new();
    let mut code = 0;
    for (index, label) in labels.iter().enumerate() {
        match build(workspace, &exec_root, &cache, label, aspect, index) {
            Ok(built) => {
                events.extend(built.events);
                executed.extend(built.executed);
            }
            Err(err) => {
                eprintln!("ERROR: {err}");
                code = 1;
            }
        }
    }
    events.push(build_finished(code, true));
    (events, executed, code)
}

/// The arguments after `--`.
fn targets(args: &[String]) -> &[String] {
    args.iter()
        .position(|a| a == "--")
        .map_or(&[], |at| &args[at + 1..])
}

/// The nearest directory up from the working directory with a
/// `MODULE.bazel`, as Bazel finds its workspace; the working directory when
/// there is none.
fn workspace_root() -> PathBuf {
    let cwd = std::env::current_dir().expect("basil: working directory");
    cwd.ancestors()
        .find(|dir| dir.join("MODULE.bazel").is_file())
        .unwrap_or(&cwd)
        .to_path_buf()
}

/// Build `label`, the `index`th target, writing its outputs under
/// `exec_root` and its action's key under `cache`.
fn build(
    workspace: &Path,
    exec_root: &Path,
    cache: &Path,
    label: &str,
    aspect: &str,
    index: usize,
) -> Result<Built, String> {
    let (pkg, name) = label
        .strip_prefix("//")
        .and_then(|l| l.split_once(':'))
        .filter(|(_, name)| !name.is_empty())
        .ok_or_else(|| format!("basil builds only //pkg:name labels, not '{label}'"))?;
    let pkg_dir = workspace.join(pkg);
    let rule_path = pkg_dir.join(format!("{name}.basil.json"));
    let rule: Value = fs::read_to_string(&rule_path)
        .map_err(|e| format!("no such target '{label}': {}: {e}", rule_path.display()))
        .and_then(|text| {
            serde_json::from_str(&text).map_err(|e| format!("{}: {e}", rule_path.display()))
        })?;
    if let Some(actual) = rule["actual"].as_str() {
        let mut built = build(workspace, exec_root, cache, actual, aspect, index)?;
        for event in &mut built.events {
            if let Some(BuildEventId {
                id: Some(Id::TargetCompleted(id)),
            }) = &mut event.id
            {
                id.label = label.to_owned();
            }
        }
        return Ok(built);
    }
    let source = rule["executable"]
        .as_str()
        .ok_or_else(|| format!("{}: no \"executable\"", rule_path.display()))?;
    let action = rule["action"].as_str().unwrap_or("spawn");
    if !["spawn", "symlink", "write"].contains(&action) {
        return Err(format!(
            "{}: \"action\" is spawn, symlink or write, not '{action}'",
            rule_path.display()
        ));
    }
    let read = |file: &str| {
        fs::read(pkg_dir.join(file))
            .map_err(|e| format!("{label}: missing input file '{file}': {e}"))
    };
    let executable = read(source)?;
    let mut key = format!("action={action}\n").into_bytes();
    for file in std::iter::once(source.to_owned()).chain(strings(&rule["inputs"])) {
        let content = read(&file)?;
        key.extend(format!("{file} {}\n", content.len()).bytes());
        key.extend(content);
    }
    let lockfile = workspace.join("MODULE.bazel.lock");
    if rule["module_lock"].as_bool().unwrap_or(false) && !lockfile.exists() {
        write_if_changed(&lockfile, b"{\"lockFileVersion\": 24}\n", 0o644);
    }
    let data = strings(&rule["data"]);
    if let Some(missing) = data.iter().find(|d| !pkg_dir.join(d).is_file()) {
        return Err(format!("{label}: missing input file '{missing}'"));
    }

    let short_path = |file: &str| {
        if pkg.is_empty() {
            file.to_owned()
        } else {
            format!("{pkg}/{file}")
        }
    };
    let bin = format!("bazel-out/{CONFIG}/bin");
    let exe_short = short_path(name);
    let exe_exec_path = format!("{bin}/{exe_short}");
    let exe = exec_root.join(&exe_exec_path);

    let mut executed = Vec::new();
    let key_path = cache.join(exe_exec_path.replace('/', "%"));
    let present = fs::symlink_metadata(&exe).is_ok();
    if !present || !fs::read(&key_path).is_ok_and(|old| old == key) {
        if action == "symlink" {
            let input = pkg_dir.join(source);
            link(&exe, &input);
            executed.push(Executed::Symlink {
                output: exe_exec_path.clone(),
                input: input.display().to_string(),
            });
        } else {
            write_if_changed(&exe, &executable, 0o755);
            executed.push(if action == "write" {
                Executed::Write(exe_exec_path.clone())
            } else {
                Executed::Spawn(exe_exec_path.clone())
            });
        }
        write_if_changed(&key_path, &key, 0o644);
    }

    let mut manifest: Vec<String> = data
        .iter()
        .map(|d| format!("_main/{} {}", short_path(d), pkg_dir.join(d).display()))
        .collect();
    manifest.push(format!("_main/{exe_short} {}", exe.display()));
    manifest.sort();
    write_if_changed(
        &exe.with_file_name(format!("{name}.runfiles_manifest")),
        (manifest.join("\n") + "\n").as_bytes(),
        0o644,
    );
    let runinfo = json!({
        "executable": exe_short,
        "args": rule.get("args").cloned().unwrap_or(json!([])),
        "environment": rule.get("env").cloned().unwrap_or(json!({})),
        "inherited_environment": [],
        "tags": rule.get("tags").cloned().unwrap_or(json!([])),
        "runfiles": true,
        "runfiles_manifest": true,
    });
    let runinfo_short = format!("{exe_short}.aspect_runinfo.json");
    write_if_changed(
        &exec_root.join(&bin).join(&runinfo_short),
        runinfo.to_string().as_bytes(),
        0o644,
    );

    let file = |short: &str| File {
        name: short.to_owned(),
        path_prefix: bin.split('/').map(str::to_owned).collect(),
        file: Some(file::File::Uri(format!(
            "file://{}",
            exec_root.join(&bin).join(short).display()
        ))),
        ..Default::default()
    };
    let default_set = format!("{index}-default");
    let runinfo_set = format!("{index}-runinfo");
    Ok(Built {
        events: vec![
            named_set(&default_set, vec![file(&exe_short)]),
            named_set(&runinfo_set, vec![file(&runinfo_short), file(&exe_short)]),
            completed(label, "", "default", &default_set),
            completed(label, aspect, RUNINFO_OUTPUT_GROUP, &runinfo_set),
        ],
        executed,
    })
}

/// The strings in a JSON array; none for anything else.
fn strings(value: &Value) -> Vec<String> {
    value
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

/// `path` with `suffix` appended to its file name.
fn sibling(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

/// Make `path` hold `contents` with `mode`, replacing it by a rename when it
/// differs.
fn write_if_changed(path: &Path, contents: &[u8], mode: u32) {
    let unchanged = fs::symlink_metadata(path).is_ok_and(|m| m.is_file())
        && fs::read(path).is_ok_and(|old| old == contents);
    if unchanged {
        return;
    }
    let dir = path.parent().expect("basil: output in a directory");
    fs::create_dir_all(dir).unwrap_or_else(|e| panic!("basil: creating {dir:?}: {e}"));
    let partial = sibling(path, ".partial");
    fs::write(&partial, contents).unwrap_or_else(|e| panic!("basil: writing {partial:?}: {e}"));
    fs::set_permissions(&partial, fs::Permissions::from_mode(mode))
        .unwrap_or_else(|e| panic!("basil: setting the mode of {partial:?}: {e}"));
    fs::rename(&partial, path).unwrap_or_else(|e| panic!("basil: publishing {path:?}: {e}"));
}

/// Make `path` a symlink to `target`, replacing whatever is there by a
/// rename.
fn link(path: &Path, target: &Path) {
    let dir = path.parent().expect("basil: output in a directory");
    fs::create_dir_all(dir).unwrap_or_else(|e| panic!("basil: creating {dir:?}: {e}"));
    let partial = sibling(path, ".partial");
    let _ = fs::remove_file(&partial);
    std::os::unix::fs::symlink(target, &partial)
        .unwrap_or_else(|e| panic!("basil: linking {partial:?}: {e}"));
    fs::rename(&partial, path).unwrap_or_else(|e| panic!("basil: publishing {path:?}: {e}"));
}

/// The execution log entries for the actions a build ran: a spawn with its
/// output's file entry, or a symlink action. A write action has none.
fn execlog(executed: &[Executed]) -> Vec<ExecLogEntry> {
    let mut entries = Vec::new();
    for action in executed {
        let id = entries.len() as u32 + 1;
        match action {
            Executed::Spawn(path) => {
                entries.push(ExecLogEntry {
                    id,
                    r#type: Some(exec_log_entry::Type::File(exec_log_entry::File {
                        path: path.clone(),
                        digest: None,
                    })),
                });
                entries.push(ExecLogEntry {
                    id: id + 1,
                    r#type: Some(exec_log_entry::Type::Spawn(exec_log_entry::Spawn {
                        outputs: vec![exec_log_entry::Output {
                            r#type: Some(exec_log_entry::output::Type::OutputId(id)),
                        }],
                        mnemonic: "BasilBuild".to_owned(),
                        ..Default::default()
                    })),
                });
            }
            Executed::Symlink { output, input } => entries.push(ExecLogEntry {
                id,
                r#type: Some(exec_log_entry::Type::SymlinkAction(
                    exec_log_entry::SymlinkAction {
                        input_path: input.clone(),
                        output_path: output.clone(),
                        mnemonic: "Symlink".to_owned(),
                        ..Default::default()
                    },
                )),
            }),
            Executed::Write(_) => {}
        }
    }
    entries
}

fn workspace_info(exec_root: &Path) -> BuildEvent {
    BuildEvent {
        id: Some(BuildEventId {
            id: Some(Id::Workspace(WorkspaceConfigId {})),
        }),
        payload: Some(Payload::WorkspaceInfo(WorkspaceConfig {
            local_exec_root: exec_root.display().to_string(),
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

/// `label`'s completion with one output group, reported under `aspect`
/// when it is not empty.
fn completed(label: &str, aspect: &str, group: &str, set: &str) -> BuildEvent {
    BuildEvent {
        id: Some(BuildEventId {
            id: Some(Id::TargetCompleted(TargetCompletedId {
                label: label.to_owned(),
                aspect: aspect.to_owned(),
                ..Default::default()
            })),
        }),
        payload: Some(Payload::Completed(TargetComplete {
            success: true,
            output_group: vec![OutputGroup {
                name: group.to_owned(),
                file_sets: vec![NamedSetOfFilesId { id: set.to_owned() }],
                ..Default::default()
            }],
            ..Default::default()
        })),
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const EXE: &str = "bazel-out/basil-fastbuild/bin/t";

    /// A workspace with `//:t` built from `rule`, and an output base.
    struct Fixture {
        dir: tempfile::TempDir,
    }

    impl Fixture {
        fn new(rule: &str) -> Self {
            let f = Self {
                dir: tempfile::tempdir().expect("temp dir"),
            };
            fs::create_dir_all(f.workspace()).expect("workspace");
            f.write("t.basil.json", rule);
            f.write("t.sh", "#!/bin/sh\necho 1\n");
            f.write("lib.sh", "# lib 1\n");
            f
        }

        fn workspace(&self) -> PathBuf {
            self.dir.path().join("ws")
        }

        fn write(&self, name: &str, content: &str) {
            fs::write(self.workspace().join(name), content).expect("writing");
        }

        /// One build of `labels`: the actions it ran and its exit code.
        fn build(&self, labels: &[&str]) -> (Vec<Executed>, i32) {
            let labels: Vec<String> = labels.iter().map(|l| (*l).to_owned()).collect();
            let (_, executed, code) = build_all(
                &self.workspace(),
                &self.dir.path().join("output_base"),
                &labels,
                DEFAULT_ASPECT,
            );
            (executed, code)
        }

        fn exe(&self) -> PathBuf {
            self.dir.path().join("output_base/execroot/_main").join(EXE)
        }
    }

    fn spawn() -> Vec<Executed> {
        vec![Executed::Spawn(EXE.to_owned())]
    }

    #[test]
    fn the_action_runs_when_an_input_changes_even_if_its_output_does_not() {
        let f = Fixture::new(r#"{"executable": "t.sh", "inputs": ["lib.sh"]}"#);
        assert_eq!(f.build(&["//:t"]), (spawn(), 0));
        assert_eq!(f.build(&["//:t"]), (vec![], 0), "an action-cache hit");

        let before = fs::read(f.exe()).expect("exe");
        f.write("lib.sh", "# lib 2\n");
        assert_eq!(f.build(&["//:t"]), (spawn(), 0));
        assert_eq!(fs::read(f.exe()).expect("exe"), before, "byte-identical");

        f.write("t.sh", "#!/bin/sh\necho 2\n");
        assert_eq!(f.build(&["//:t"]), (spawn(), 0));
        assert_eq!(
            fs::read_to_string(f.exe()).expect("exe"),
            "#!/bin/sh\necho 2\n"
        );
    }

    #[test]
    fn a_missing_output_runs_the_action_again() {
        let f = Fixture::new(r#"{"executable": "t.sh"}"#);
        f.build(&["//:t"]);
        fs::remove_file(f.exe()).expect("removing the output");
        assert_eq!(f.build(&["//:t"]), (spawn(), 0));
    }

    #[test]
    fn a_symlink_executable_is_made_by_a_symlink_action() {
        let f = Fixture::new(r#"{"executable": "t.sh", "action": "symlink"}"#);
        let (executed, code) = f.build(&["//:t"]);
        assert_eq!(code, 0);
        assert_eq!(
            executed,
            vec![Executed::Symlink {
                output: EXE.to_owned(),
                input: f.workspace().join("t.sh").display().to_string(),
            }]
        );
        assert_eq!(
            fs::read_link(f.exe()).expect("a symlink"),
            f.workspace().join("t.sh")
        );
        assert_eq!(f.build(&["//:t"]), (vec![], 0));
        let entries = execlog(&executed);
        assert!(matches!(
            entries[..],
            [ExecLogEntry {
                r#type: Some(exec_log_entry::Type::SymlinkAction(_)),
                ..
            }]
        ));
    }

    #[test]
    fn a_label_basil_cannot_build_fails_the_build() {
        let f = Fixture::new(r#"{"executable": "t.sh"}"#);
        for label in ["@//:t", ":t", "//:", "t", "//:missing"] {
            assert_eq!(f.build(&[label]), (vec![], 1), "{label}");
        }
        f.write("t.basil.json", r#"{"executable": "gone.sh"}"#);
        assert_eq!(f.build(&["//:t"]), (vec![], 1));
        f.write(
            "t.basil.json",
            r#"{"executable": "t.sh", "action": "copy"}"#,
        );
        assert_eq!(f.build(&["//:t"]), (vec![], 1));
    }

    #[test]
    fn an_alias_reports_its_actual_targets_outputs_under_its_own_label() {
        let f = Fixture::new(r#"{"executable": "t.sh"}"#);
        f.write("a.basil.json", r#"{"actual": "//:t"}"#);
        let labels = ["//:a".to_owned()];
        let (events, executed, code) = build_all(
            &f.workspace(),
            &f.dir.path().join("output_base"),
            &labels,
            DEFAULT_ASPECT,
        );
        assert_eq!((executed, code), (spawn(), 0));
        let completed: Vec<&str> = events
            .iter()
            .filter_map(|event| match &event.id {
                Some(BuildEventId {
                    id: Some(Id::TargetCompleted(id)),
                }) => Some(id.label.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(completed, ["//:a", "//:a"]);
        assert!(f.exe().is_file(), "the actual target's executable");
    }

    #[test]
    fn a_written_executable_is_left_out_of_the_execution_log() {
        let f = Fixture::new(r#"{"executable": "t.sh", "action": "write"}"#);
        let written = || vec![Executed::Write(EXE.to_owned())];
        assert_eq!(f.build(&["//:t"]), (written(), 0));
        assert!(execlog(&written()).is_empty());
        assert_eq!(f.build(&["//:t"]), (vec![], 0), "an action-cache hit");

        f.write("t.sh", "#!/bin/sh\necho 2\n");
        assert_eq!(f.build(&["//:t"]), (written(), 0));
        assert_eq!(
            fs::read_to_string(f.exe()).expect("exe"),
            "#!/bin/sh\necho 2\n"
        );
    }

    #[test]
    fn the_targets_are_the_arguments_after_the_separator() {
        let args: Vec<String> = ["build", "--build_event_binary_file", "/x.bin", "--", "//:t"]
            .iter()
            .map(|a| (*a).to_owned())
            .collect();
        assert_eq!(targets(&args), ["//:t"]);
        assert!(targets(&args[..3]).is_empty());
    }

    #[test]
    fn a_spawn_is_logged_with_its_outputs_file_entry() {
        let entries = execlog(&spawn());
        let [file, spawn] = &entries[..] else {
            panic!("{entries:?}")
        };
        assert!(matches!(&file.r#type, Some(exec_log_entry::Type::File(f)) if f.path == EXE));
        let Some(exec_log_entry::Type::Spawn(spawn)) = &spawn.r#type else {
            panic!("{spawn:?}")
        };
        assert_eq!(
            spawn.outputs[0].r#type,
            Some(exec_log_entry::output::Type::OutputId(file.id))
        );
    }
}
