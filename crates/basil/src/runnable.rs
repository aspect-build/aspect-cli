//! The `runnable` scenario: build each target on the command line for
//! running, as `aspect run` asks Bazel to, so a test can run what it built.
//!
//! A target `//pkg:name` is described by `pkg/name.basil.json` in the
//! workspace, a stand-in for its BUILD rule:
//!
//! ```json
//! {"executable": "name.sh", "data": ["data.txt"], "args": ["--flag"],
//!  "env": {"KEY": "value"}, "tags": ["some_tag"]}
//! ```
//!
//! Paths are relative to the package, as a BUILD file's are. Only
//! `executable` is required. A missing or malformed file, or a missing
//! source, fails the build with exit code 1 and no events for the target, as
//! a broken BUILD file does.
//!
//! Each build writes the target's outputs under the execution root,
//! `<output base>/execroot/_main` (see [`crate::output_base`]):
//!
//! - `bazel-out/basil-fastbuild/bin/pkg/name`: the executable, a copy of
//!   the source `executable` names.
//! - `name.runfiles_manifest` beside it: the executable as `_main/pkg/name`
//!   and each `data` file as `_main/pkg/<file>`, pointing at the source in the
//!   workspace, as Bazel's manifest points at a source file. Paths are written
//!   unescaped, so none may contain a space.
//! - `name.aspect_runinfo.json` beside it: what the `runinfo` aspect records.
//!
//! An output whose content is unchanged is left alone, and one that changed
//! is replaced by a rename, so a running executable is never written over.
//! The outputs a build changed are the spawn outputs of the
//! `--execution_log_compact_file` it writes, which a build always writes
//! when asked, empty when nothing changed: the log tells a `--watch` session
//! which outputs a rebuild changed, as a real build's spawns do.
//!
//! The event stream reports the execution root, then for each target its
//! default output group (the executable) and, under the `--aspects` the
//! command line names, its `aspect_runinfo` group (the capture and the
//! executable).
//!
//! The output base must be the same for every build of a session, or each
//! build's executable is a new path: set `BASIL_OUTPUT_BASE` or
//! `BASIL_SERVER_PID`.

use std::env;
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

/// One target, built.
struct Built {
    events: Vec<BuildEvent>,
    /// Exec-root-relative paths of the outputs this build changed.
    changed: Vec<String>,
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
    let exec_root = crate::output_base(crate::server_pid(args, verb))
        .join("execroot")
        .join("_main");
    let aspect = bazel::rc::last_flag_value(args, "--aspects", verb)
        .unwrap_or_else(|| DEFAULT_ASPECT.to_owned());

    let mut events = vec![build_started(), workspace_info(&exec_root)];
    let mut changed = Vec::new();
    let mut code = 0;
    for (index, label) in targets(args, verb).iter().enumerate() {
        match build(&workspace, &exec_root, label, &aspect, index) {
            Ok(built) => {
                events.extend(built.events);
                changed.extend(built.changed);
            }
            Err(err) => {
                eprintln!("ERROR: {err}");
                code = 1;
            }
        }
    }
    events.push(build_finished(code, true));

    if let Some(path) = execlog_path {
        crate::write_execlog_entries(path, execlog(&changed));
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

/// The labels after the verb.
fn targets<'a>(args: &'a [String], verb: &str) -> Vec<&'a str> {
    args.iter()
        .skip_while(|a| *a != verb)
        .skip(1)
        .filter(|a| a.starts_with("//"))
        .map(String::as_str)
        .collect()
}

/// The nearest directory up from the working directory with a
/// `MODULE.bazel`, as Bazel finds its workspace; the working directory when
/// there is none.
fn workspace_root() -> PathBuf {
    let cwd = env::current_dir().expect("basil: working directory");
    cwd.ancestors()
        .find(|dir| dir.join("MODULE.bazel").is_file())
        .unwrap_or(&cwd)
        .to_path_buf()
}

/// Build `label`, the `index`th target, writing its outputs under
/// `exec_root`.
fn build(
    workspace: &Path,
    exec_root: &Path,
    label: &str,
    aspect: &str,
    index: usize,
) -> Result<Built, String> {
    let (pkg, name) = label
        .strip_prefix("//")
        .and_then(|l| l.split_once(':'))
        .ok_or_else(|| format!("basil builds only //pkg:name labels, not '{label}'"))?;
    let pkg_dir = workspace.join(pkg);
    let rule_path = pkg_dir.join(format!("{name}.basil.json"));
    let rule: Value = fs::read_to_string(&rule_path)
        .map_err(|e| format!("no such target '{label}': {}: {e}", rule_path.display()))
        .and_then(|text| {
            serde_json::from_str(&text).map_err(|e| format!("{}: {e}", rule_path.display()))
        })?;
    let source = rule["executable"]
        .as_str()
        .ok_or_else(|| format!("{}: no \"executable\"", rule_path.display()))?;
    let executable = fs::read(pkg_dir.join(source))
        .map_err(|e| format!("{label}: missing input file '{source}': {e}"))?;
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
    let exe = exec_root.join(&bin).join(&exe_short);

    let mut manifest: Vec<String> = data
        .iter()
        .map(|d| format!("_main/{} {}", short_path(d), pkg_dir.join(d).display()))
        .collect();
    manifest.push(format!("_main/{exe_short} {}", exe.display()));
    manifest.sort();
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

    let mut changed = Vec::new();
    if write_if_changed(&exe, &executable, 0o755) {
        changed.push(format!("{bin}/{exe_short}"));
    }
    write_if_changed(
        &exe.with_file_name(format!("{name}.runfiles_manifest")),
        (manifest.join("\n") + "\n").as_bytes(),
        0o644,
    );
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
        changed,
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

/// Make `path` hold `contents` with `mode`, replacing it by a rename when it
/// differs. Whether it changed.
fn write_if_changed(path: &Path, contents: &[u8], mode: u32) -> bool {
    if fs::read(path).is_ok_and(|old| old == contents) {
        return false;
    }
    let dir = path.parent().expect("basil: output in a directory");
    fs::create_dir_all(dir).unwrap_or_else(|e| panic!("basil: creating {dir:?}: {e}"));
    let mut partial = path.as_os_str().to_owned();
    partial.push(".partial");
    let partial = PathBuf::from(partial);
    fs::write(&partial, contents).unwrap_or_else(|e| panic!("basil: writing {partial:?}: {e}"));
    fs::set_permissions(&partial, fs::Permissions::from_mode(mode))
        .unwrap_or_else(|e| panic!("basil: setting the mode of {partial:?}: {e}"));
    fs::rename(&partial, path).unwrap_or_else(|e| panic!("basil: publishing {path:?}: {e}"));
    true
}

/// One spawn per changed output, each with its output's file entry.
fn execlog(changed: &[String]) -> Vec<ExecLogEntry> {
    changed
        .iter()
        .zip(1u32..)
        .flat_map(|(path, n)| {
            let id = 2 * n - 1;
            [
                ExecLogEntry {
                    id,
                    r#type: Some(exec_log_entry::Type::File(exec_log_entry::File {
                        path: path.clone(),
                        digest: None,
                    })),
                },
                ExecLogEntry {
                    id: id + 1,
                    r#type: Some(exec_log_entry::Type::Spawn(exec_log_entry::Spawn {
                        outputs: vec![exec_log_entry::Output {
                            r#type: Some(exec_log_entry::output::Type::OutputId(id)),
                        }],
                        mnemonic: "BasilBuild".to_owned(),
                        ..Default::default()
                    })),
                },
            ]
        })
        .collect()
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
