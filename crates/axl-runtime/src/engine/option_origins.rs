//! A Bazel invocation's options and where each came from, for the run
//! view's Details tab ([`OptionOrigins`]). The CLI writes them, once it has
//! started the invocation, to [`FILE_NAME`] in that invocation's folder of
//! the task's history entry (`bazel/<n>`, beside its event stream), so a
//! prune or a dropped build takes them with its other files and a history
//! scan never reads them; `ctx.std.history` names the file
//! (`option_origins_file`). The TUI's bridge `build` message carries the
//! same object live (`private/tui/child.axl`).
//!
//! Everything kept is redacted: each value as a screen shows flags, and every
//! word of every origin scrubbed of the task's secrets and typed variables'
//! values ([`OptionOrigins::new`]). The file's JSON is this module's types
//! as serde writes them; the README's `ctx.std.history` section describes
//! it.

use std::io::Write;
use std::path::Path;

use bazel::rc::{ConfigRequest, Origin, OriginFields, RenderedOption};
use serde::{Deserialize, Serialize};

use super::task_record::scrub;

/// The file in a Bazel invocation's history folder that keeps them.
pub const FILE_NAME: &str = "option_origins.json";

/// The most options [`OptionOrigins::options`] keeps.
const MAX_OPTIONS: usize = 500;

/// The most bytes of JSON the options kept take, whatever their number.
const MAX_BYTES: usize = 256 << 10;

/// The most bytes of an option's value kept; a longer one is cut there (at a
/// character's end), `…` after it.
const MAX_VALUE_BYTES: usize = 2 << 10;

/// A Bazel invocation's options and where each came from. The flags the
/// runtime adds itself at the spawn (the event file, the profile), the
/// console's capture flags (`--isatty`, `--curses`, `--color`,
/// `--show_progress*`), which the call's `flags =` carry but are the
/// console's own, and the CLI's requests to itself
/// ([`bazel::cli_request`]) are not among them.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct OptionOrigins {
    /// The options the task's rc rendered, in the order Bazel applies them
    /// ([`bazel::rc::Bazelrc::resolve_with_options`]), then those the
    /// call's `flags =` added: the first [`MAX_OPTIONS`], as many as fit in
    /// [`MAX_BYTES`] (their own JSON, without `requests` and
    /// `requested_by`), none past the first that does not. Each value is
    /// redacted as a screen shows flags (`bazel.redact_flags`), and cut to
    /// [`MAX_VALUE_BYTES`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<OptionRecord>,
    /// The `--config` requests the options' `requested_by` point into, each
    /// once.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub requests: Vec<ConfigRequestRecord>,
    /// How many options were left out: all from the first past
    /// [`MAX_OPTIONS`] or [`MAX_BYTES`].
    #[serde(default, skip_serializing_if = "is_zero")]
    pub omitted: u32,
    /// Whether Bazel read its rc files itself, no rc being rendered for the
    /// call: only it knows where their options came from, so `options`
    /// holds the call's `flags =` alone.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub rc_read_by_bazel: bool,
}

fn is_zero(n: &u32) -> bool {
    *n == 0
}

impl OptionOrigins {
    /// `options`, those a call's rc rendered and its `flags =` added, as
    /// kept: the CLI's requests to itself left out; each value, and every
    /// word of each origin and request, scrubbed of `secrets`; the values
    /// then redacted all at once as a screen shows flags
    /// (`redact_shown_args`), so a two-token `--remote_header value` is
    /// redacted as a pair and `--define=API_TOKEN=x` hides its value; each
    /// request kept once in `requests`; each value cut to
    /// [`MAX_VALUE_BYTES`], and the list to the first [`MAX_OPTIONS`] that
    /// fit in [`MAX_BYTES`], every one after the first that does not left
    /// out too. An rc file's absolute path is left out.
    /// `rc_read_by_bazel` says no rc was rendered.
    pub fn new(options: &[RenderedOption], rc_read_by_bazel: bool, secrets: &[String]) -> Self {
        let options: Vec<&RenderedOption> = options
            .iter()
            .filter(|o| !bazel::cli_request::is_request(&o.option))
            .collect();
        let values: Vec<String> = options.iter().map(|o| o.option.clone()).collect();
        let values = scrub(&values, secrets);
        let values = bazel::bes::redact::redact_shown_args(values.iter().map(String::as_str), &[]);
        let mut kept = OptionOrigins {
            rc_read_by_bazel,
            ..Default::default()
        };
        let mut bytes = 0;
        let total = options.len();
        for (at, (o, option)) in options.iter().zip(values).enumerate() {
            let record = OptionRecord {
                option: cut(option),
                origin: kept_origin(&o.origin, secrets),
                requested_by: Vec::new(),
            };
            let size = serde_json::to_vec(&record).map_or(MAX_BYTES, |json| json.len());
            if kept.options.len() == MAX_OPTIONS || bytes + size > MAX_BYTES {
                // The rest all go, so the last of a flag listed is still the
                // one Bazel keeps among those listed.
                kept.omitted = (total - at) as u32;
                break;
            }
            bytes += size;
            let requested_by = o
                .requested_by
                .iter()
                .map(|r| kept.request_index(r, secrets))
                .collect();
            kept.options.push(OptionRecord {
                requested_by,
                ..record
            });
        }
        kept
    }

    /// The index of `request` in `requests`, added there the first time.
    fn request_index(&mut self, request: &ConfigRequest, secrets: &[String]) -> u32 {
        let scrubbed = scrub(&[request.flag.clone(), request.config.clone()], secrets);
        let record = ConfigRequestRecord {
            flag: cut(scrubbed[0].clone()),
            config: cut(scrubbed[1].clone()),
            origin: kept_origin(&request.origin, secrets),
        };
        let at = match self.requests.iter().position(|r| *r == record) {
            Some(at) => at,
            None => {
                self.requests.push(record);
                self.requests.len() - 1
            }
        };
        at as u32
    }

    /// Write them to [`FILE_NAME`] in `dir`, the invocation's history
    /// folder, readable by its user alone: through a temp file beside it,
    /// renamed over it, so a reader never sees half of one. Not synced to
    /// disk: they are for showing, as the build's other files are.
    pub fn write(&self, dir: &Path) -> std::io::Result<()> {
        let path = dir.join(FILE_NAME);
        let temp = path.with_extension(format!("{}.tmp", uuid::Uuid::new_v4()));
        let result = (|| {
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create_new(true);
            std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
            options.open(&temp)?.write_all(&serde_json::to_vec(self)?)?;
            std::fs::rename(&temp, &path)
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&temp);
        }
        result
    }
}

/// `value` cut to [`MAX_VALUE_BYTES`] at a character's end, `…` after it.
fn cut(value: String) -> String {
    if value.len() <= MAX_VALUE_BYTES {
        return value;
    }
    let mut end = MAX_VALUE_BYTES;
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &value[..end])
}

/// `origin` as kept: its fields but an rc file's absolute path, which its
/// shown `path` stands for, each word scrubbed of `secrets` (a `--config=$V`
/// names its section after a typed variable's value).
fn kept_origin(origin: &Origin, secrets: &[String]) -> OriginFields {
    let fields = OriginFields::from(origin);
    let scrub_one = |value: Option<String>| value.map(|v| scrub(&[v], secrets).remove(0));
    OriginFields {
        file: None,
        path: scrub_one(fields.path),
        section: scrub_one(fields.section),
        field: scrub_one(fields.field),
        arg: scrub_one(fields.arg),
        typed_as: scrub_one(fields.typed_as),
        ..fields
    }
}

/// One option of a Bazel invocation ([`OptionOrigins::options`]): the
/// option as Bazel reads it (`--jobs=8`), where it came from, and, for a
/// config's option, the `--config` requests that expanded it, innermost
/// first, as indexes into [`OptionOrigins::requests`].
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct OptionRecord {
    pub option: String,
    #[serde(flatten)]
    pub origin: OriginFields,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub requested_by: Vec<u32>,
}

/// One `--config` request in [`OptionOrigins::requests`]: the flag that
/// made it (`--config=ci`, or the `--enable_platform_specific_config`
/// setting that turned the platform config on), the config, and where the
/// flag came from.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ConfigRequestRecord {
    pub flag: String,
    pub config: String,
    #[serde(flatten)]
    pub origin: OriginFields,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    /// Options are kept redacted as a screen shows flags: a two-token header
    /// as a pair, a secret-named setting's value, a secret's value wherever
    /// it is, every word of an origin and a request too (a section named
    /// after a typed variable's value); each with its origin in the
    /// record's field names, its requests in one table it points into, an
    /// rc file's absolute path left out; the CLI's requests to itself left
    /// out; past [`MAX_OPTIONS`] counted, not kept; with Bazel reading its
    /// rc, only the call's own flags, said so; written private to the
    /// build's folder.
    #[test]
    fn options_are_kept_redacted_with_their_origins() {
        let option = |option: &str, origin: Origin| RenderedOption {
            option: option.to_owned(),
            origin,
            requested_by: Vec::new(),
        };
        let typed = Origin::CommandLine {
            arg: Some("bazel_flags".to_owned()),
            typed_as: Some("--bazel-flag".to_owned()),
        };
        let line = |at: usize, section: &str| Origin::RcFile {
            path: ".bazelrc".to_owned(),
            file: PathBuf::from("/ws/.bazelrc"),
            line: at,
            section: section.to_owned(),
        };
        let ci = ConfigRequest {
            flag: "--config=ci".to_owned(),
            config: "ci".to_owned(),
            origin: typed.clone(),
        };
        let secret_config = ConfigRequest {
            flag: "--config=hunter2-hunter2".to_owned(),
            config: "hunter2-hunter2".to_owned(),
            origin: typed.clone(),
        };
        let mut jobs = option("--jobs=8", line(12, "build:ci"));
        jobs.requested_by = vec![ci.clone()];
        let mut define = option("--define=API_TOKEN=s3cr3t-value", line(13, "build:ci"));
        define.requested_by = vec![ci.clone()];
        let mut hidden = option("--copt=-DX", line(14, "build:hunter2-hunter2"));
        hidden.requested_by = vec![secret_config];
        let options = vec![
            jobs,
            define,
            hidden,
            option("--remote_header", typed.clone()),
            option("Authorization=Bearer abc", typed.clone()),
            option("--build_metadata=NOTE=hunter2-hunter2", Origin::CallFlags),
            option(
                "--build_event_publish_all_actions=%aspect_cli%",
                Origin::CallFlags,
            ),
            option(
                "--execution_log_compact_file=%aspect_history%",
                Origin::Unspecified,
            ),
        ];
        let kept = OptionOrigins::new(&options, false, &["hunter2-hunter2".to_owned()]);
        let json = serde_json::to_value(&kept).unwrap();
        assert_eq!(
            json["options"][0],
            serde_json::json!({
                "option": "--jobs=8",
                "kind": "rc_file",
                "path": ".bazelrc",
                "line": 12,
                "section": "build:ci",
                "requested_by": [0],
            })
        );
        assert_eq!(json["options"][1]["requested_by"], serde_json::json!([0]));
        assert_eq!(json["options"][2]["requested_by"], serde_json::json!([1]));
        assert_eq!(json["options"][2]["section"], "build:<REDACTED>");
        assert_eq!(
            json["requests"][0],
            serde_json::json!({
                "flag": "--config=ci",
                "config": "ci",
                "kind": "command_line",
                "arg": "bazel_flags",
                "typed_as": "--bazel-flag",
            })
        );
        assert_eq!(json["requests"].as_array().unwrap().len(), 2);
        let text = json.to_string();
        for secret in ["abc", "hunter2", "s3cr3t", "/ws/.bazelrc", "%aspect_"] {
            assert!(!text.contains(secret), "{secret} in {text}");
        }
        assert_eq!(json["options"].as_array().unwrap().len(), 6, "{json}");
        assert_eq!(json["options"][5]["kind"], "call_flags");
        assert!(json.get("omitted").is_none() && json.get("rc_read_by_bazel").is_none());

        let dir = tempfile::tempdir().unwrap();
        kept.write(dir.path()).unwrap();
        let path = dir.path().join(FILE_NAME);
        let back: OptionOrigins = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(back, kept);
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );

        let many: Vec<RenderedOption> = (0..MAX_OPTIONS + 7)
            .map(|i| option(&format!("--copt=-D{i}"), Origin::CallFlags))
            .collect();
        let capped = OptionOrigins::new(&many, false, &[]);
        assert_eq!((capped.options.len(), capped.omitted), (MAX_OPTIONS, 7));

        let long = format!("--copt=-D{}", "é".repeat(MAX_VALUE_BYTES));
        let huge: Vec<RenderedOption> = (0..MAX_OPTIONS)
            .map(|_| option(&long, Origin::CallFlags))
            .collect();
        let bounded = OptionOrigins::new(&huge, false, &[]);
        let value = &bounded.options[0].option;
        assert!(
            value.ends_with('…') && value.len() <= MAX_VALUE_BYTES + '…'.len_utf8(),
            "{}",
            value.len()
        );
        assert!(serde_json::to_vec(&bounded).unwrap().len() <= MAX_BYTES + 64);
        assert_eq!(
            bounded.options.len() + bounded.omitted as usize,
            MAX_OPTIONS
        );
        assert!(bounded.omitted > 0);
        let mixed: Vec<RenderedOption> = (0..400)
            .map(|i| {
                option(
                    if i % 2 == 0 { &long } else { "--keep_going" },
                    Origin::CallFlags,
                )
            })
            .collect();
        let cut_off = OptionOrigins::new(&mixed, false, &[]);
        assert_eq!(
            cut_off.options.len() + cut_off.omitted as usize,
            400,
            "nothing listed past the first left out"
        );
        let shown: Vec<bool> = cut_off
            .options
            .iter()
            .map(|o| o.option == "--keep_going")
            .collect();
        let want: Vec<bool> = (0..cut_off.options.len()).map(|i| i % 2 == 1).collect();
        assert_eq!(shown, want, "the first ones, in order");
        assert!(cut_off.omitted > 0);

        let own = OptionOrigins::new(&[option("--keep_going", Origin::CallFlags)], true, &[]);
        assert_eq!(
            serde_json::to_value(own).unwrap(),
            serde_json::json!({"options": [{"option": "--keep_going", "kind": "call_flags"}], "rc_read_by_bazel": true})
        );
    }
}
