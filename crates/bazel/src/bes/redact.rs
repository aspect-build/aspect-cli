//! Secret redaction for Build Event Protocol events and every shown command
//! line.
//!
//! Bazel's BEP stream faithfully echoes back every command-line flag the user
//! (or CI) passed, including values that frequently carry credentials:
//! `--remote_header=Authorization: Bearer <token>`,
//! `--bes_backend=grpcs://user:password@host:port`,
//! `--action_env=DEPLOY_TOKEN=<secret>`, etc. Without redaction, those secrets
//! flow downstream to every BES sink: the gRPC forwarder, file dumps uploaded
//! as artifacts, `bazel.build_events.iterator()` handles. We don't want that.
//!
//! This module rewrites events in place before fan-out ([`redact_event`]), so
//! every downstream consumer sees a scrubbed stream. Secrets never leave the
//! process.
//!
//! User-configurable allowlist: the user can pass
//! `--build_metadata=ALLOW_ENV=MY_VAR,OTHER_*` on the Bazel command to extend
//! (not replace) the default allowlist. We extract that flag from the same
//! event we're redacting - command-line events carry the flag in their own
//! args list, so there's no ordering dependency on BuildMetadata arrival.
//! Glob patterns (`*`, `?`) are supported.
//!
//! A single flag ([`redact_flag`]) is redacted in its `--name=value` form,
//! which is how BEP spells every flag: a header's value, an env var's not on
//! the allowlist, a URL's credentials (its login and any query parameter
//! named like a secret, [`redact_url_creds`]). A flag carried in another's
//! value (`--bazel-flag=--remote_header=…`) is redacted as itself, and so is
//! the flag an rc entry is restated as (`--default_override=N:section=<flag>`,
//! [`map_override_payload`]), the wrapper kept. A command line's arguments
//! are read together, so a header's or an env var's value given as the next
//! one is hidden too, and so is a fetched URL's login.
//!
//! Anything that shows or keeps a command line (the task history, the
//! `--announce-bazel-*` lines, the terminal UI, check runs, the exported
//! telemetry, through [`redact_shown_args`], [`redactor`] and
//! `bazel.redact_flags`) also hides what any setting named like a secret
//! holds (`--define=API_TOKEN=…`, [`secret_name`]), which the stream keeps
//! for its backend, and a value given as the next argument. The copy of the
//! stream a screen shows (the task history's) gets those rules too, by
//! structure ([`redact_event_shown`]: command lines, parsed options, action
//! command lines, build metadata, workspace status, make variables), and is
//! scrubbed by value of the secrets they hide that read as credentials,
//! wherever else in it they are ([`values_to_scrub`], [`scrubbable`],
//! [`scrub_encoded`]).

use axl_proto::build_event_stream::BuildEvent;
use axl_proto::build_event_stream::build_event::Payload;
use axl_proto::command_line::command_line_section::SectionType;
use axl_proto::command_line::{CommandLine, Option as CmdOption};
use std::borrow::Cow;

pub const REDACTED: &str = "<REDACTED>";

/// Bazel flag names whose values carry gRPC/HTTP headers - always redacted
/// since headers routinely carry bearer tokens, API keys, cookies, etc.
const HEADER_OPTION_NAMES: &[&str] = &[
    "remote_header",
    "remote_cache_header",
    "remote_exec_header",
    "remote_downloader_header",
    "bes_header",
];

/// Whether `name` (a flag's, no leading `--`) is a header flag's: one of
/// [`HEADER_OPTION_NAMES`], spelled with `_` or `-` (the CLI's own
/// `--bes-header`). Only those: a tool's `--header-filter` or
/// `--header_out` in an action's command line holds no header.
fn is_header_flag(name: &str) -> bool {
    HEADER_OPTION_NAMES.iter().any(|h| {
        h.len() == name.len()
            && h.bytes()
                .zip(name.bytes())
                .all(|(a, b)| a == b || (a == b'_' && b == b'-'))
    })
}

/// Bazel flag names of the `--foo=KEY=VALUE` env-passthrough form. The VALUE
/// portion is redacted unless the KEY matches the ALLOW_ENV allowlist.
const ENV_VAR_OPTION_NAMES: &[&str] = &[
    "action_env",
    "client_env",
    "host_action_env",
    "repo_env",
    "test_env",
];

/// Env var names whose value is expected to be a git repository URL. The URL
/// itself is informative, but any user:password prefix gets scrubbed.
const KNOWN_GIT_REPO_URL_KEYS: &[&str] = &[
    "REPO_URL",
    "GIT_URL",
    "TRAVIS_REPO_SLUG",
    "BUILDKITE_REPO",
    "GIT_REPOSITORY_URL",
    "CIRCLE_REPOSITORY_URL",
    "GITHUB_REPOSITORY",
    "CI_REPOSITORY_URL",
];

/// Metadata key used by some CI runners to store the original command line
/// as a JSON-encoded list of strings. When present, we decode, redact each
/// flag, and re-encode - otherwise any secrets nested inside
/// (`--remote_header=...`, `--action_env=TOKEN=...`) slip through on the
/// BuildMetadata event untouched.
const EXPLICIT_COMMAND_LINE_KEY: &str = "EXPLICIT_COMMAND_LINE";

/// Curated CI/VCS identifiers that are publicly safe to surface (commit SHA,
/// branch, PR number, run ID, repo URL - the kind of info that typically ends
/// up in the commit message or CI job name anyway). Values of env vars we
/// don't recognize are redacted by default.
const DEFAULT_ALLOW_ENV: &[&str] = &[
    // Who ran the build.
    "USER",
    "GITHUB_ACTOR",
    "BUILDKITE_BUILD_CREATOR",
    "GITLAB_USER_NAME",
    "CIRCLE_USERNAME",
    // Repo URLs (stripped of credentials separately).
    "GITHUB_REPOSITORY",
    "BUILDKITE_REPO",
    "TRAVIS_REPO_SLUG",
    "GIT_URL",
    "GIT_REPOSITORY_URL",
    "CI_REPOSITORY_URL",
    "REPO_URL",
    "CIRCLE_REPOSITORY_URL",
    // Commit SHAs.
    "GITHUB_SHA",
    "CIRCLE_SHA1",
    "BUILDKITE_COMMIT",
    "TRAVIS_COMMIT",
    "BITRISE_GIT_COMMIT",
    "GIT_COMMIT",
    "VOLATILE_GIT_COMMIT",
    "CI_COMMIT_SHA",
    "COMMIT_SHA",
    // Run identifiers.
    "GITHUB_RUN_ID",
    "BUILDKITE_BUILD_URL",
    "BUILDKITE_JOB_ID",
    // Branches / refs.
    "GITHUB_HEAD_REF",
    "GITHUB_REF",
    "CIRCLE_BRANCH",
    "BUILDKITE_BRANCH",
    "TRAVIS_BRANCH",
    "BITRISE_GIT_BRANCH",
    "GIT_BRANCH",
    "CI_COMMIT_BRANCH",
    "CI_MERGE_REQUEST_SOURCE_BRANCH_NAME",
    // Generic CI flags.
    "CI",
    "CI_RUNNER",
];

/// Values that are always safe to surface regardless of allowlist: no-op
/// markers and booleans that never carry secrets.
const SAFE_ENV_VALUES: &[&str] = &[
    "", "0", "1", "true", "false", "True", "False", "TRUE", "FALSE",
];

/// Case-insensitive glob match with `*` and `?` support. Iterative with
/// backtracking - no regex dependency.
fn glob_match(pattern: &str, name: &str) -> bool {
    let pat: Vec<char> = pattern.to_lowercase().chars().collect();
    let nm: Vec<char> = name.to_lowercase().chars().collect();
    let mut pi = 0usize;
    let mut ni = 0usize;
    let mut star_pi: Option<usize> = None;
    let mut star_ni = 0usize;
    loop {
        if ni < nm.len() && pi < pat.len() && (pat[pi] == '?' || pat[pi] == nm[ni]) {
            pi += 1;
            ni += 1;
        } else if pi < pat.len() && pat[pi] == '*' {
            star_pi = Some(pi);
            star_ni = ni;
            pi += 1;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_ni += 1;
            ni = star_ni;
        } else {
            return false;
        }
        if ni >= nm.len() {
            // Eat any trailing '*'s in the pattern.
            while pi < pat.len() && pat[pi] == '*' {
                pi += 1;
            }
            return pi == pat.len();
        }
    }
}

/// True if `name` matches any allowlist entry (exact or glob).
fn is_allowed_env(name: &str, allow_env: &[&str]) -> bool {
    allow_env.iter().any(|pat| {
        if pat.contains('*') || pat.contains('?') {
            glob_match(pat, name)
        } else {
            pat.eq_ignore_ascii_case(name)
        }
    })
}

/// Extract the user's `--build_metadata=ALLOW_ENV=...` patterns from any flag
/// string that looks like `--build_metadata=ALLOW_ENV=A,B,C_*`, bare or wrapped in a
/// `--default_override`. Case-insensitive on the key portion because Bazel
/// preserves user casing.
fn parse_allow_env_flag(flag: &str) -> Option<Vec<String>> {
    let flag = crate::rc::override_payload(flag).unwrap_or(flag);
    let rest = flag.strip_prefix("--build_metadata=")?;
    let (key, value) = rest.split_once('=')?;
    if !key.eq_ignore_ascii_case("ALLOW_ENV") {
        return None;
    }
    Some(
        value
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect(),
    )
}

/// Walk an iterator of flag strings and return every ALLOW_ENV pattern the
/// user supplied (later --build_metadata=ALLOW_ENV=... flags accumulate rather
/// than replace, matching Bazel's own repeated-flag semantics).
fn collect_allow_env<'a>(flags: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    let mut out = Vec::new();
    for f in flags {
        if let Some(v) = parse_allow_env_flag(f) {
            out.extend(v);
        }
    }
    out
}

/// Build the effective allowlist for a single event: default + user-provided.
/// The resulting Vec is owned but short-lived (one allocation per redacted
/// event; typically ~1-2 user patterns on top of the default set).
fn effective_allow_env<'a>(user_patterns: &'a [String]) -> Vec<&'a str> {
    let mut out: Vec<&str> = DEFAULT_ALLOW_ENV.to_vec();
    out.extend(user_patterns.iter().map(|s| s.as_str()));
    out
}

/// Rewrite `event` in place with credentials/secrets redacted. Returns true
/// if any field was modified (caller can skip re-encode on false).
///
/// Only a small set of event payload types carry sensitive values, so the
/// common case is a cheap payload-kind check that returns false
/// immediately; a fetch the event names (its id, its children) has its
/// URL's credentials hidden whatever its kind ([`redact_fetch_ids`]). A
/// command line's arguments are read together, so a header's or an env
/// var's value given as the next one (`--remote_header x-api-key=…`) is
/// hidden as its flag's, in a structured option's `--name value` too.
pub fn redact_event(event: &mut BuildEvent) -> bool {
    let fetched = redact_fetch_ids(event);
    let Some(payload) = event.payload.as_mut() else {
        return fetched;
    };
    fetched
        | match payload {
            Payload::Started(started) => {
                // options_description is a free-form shell-style summary of non-
                // default options, including quoted values with embedded spaces
                // (`--repo_env='JAVA_HOME=../bazel_tools/jdk'`). Token-level
                // redaction here would need a real shell-quote-aware tokenizer,
                // which is brittle and error-prone - a miss leaks a secret.
                //
                // StructuredCommandLine and OptionsParsed carry the same flags in
                // structured form, which we do redact precisely. No consumer in
                // this codebase reads options_description, so clearing it is the
                // simplest safe choice.
                if started.options_description.is_empty() {
                    false
                } else {
                    started.options_description = String::new();
                    true
                }
            }
            Payload::UnstructuredCommandLine(ucl) => {
                let user_patterns = collect_allow_env(ucl.args.iter().map(|s| s.as_str()));
                let allow_env = effective_allow_env(&user_patterns);
                redact_string_vec(&mut ucl.args, &allow_env)
            }
            Payload::StructuredCommandLine(cl) => {
                let user_patterns = collect_allow_env_from_command_line(cl);
                let allow_env = effective_allow_env(&user_patterns);
                redact_command_line(cl, &allow_env)
            }
            Payload::OptionsParsed(op) => {
                // ALLOW_ENV can appear in any of the four lists; collect from all.
                let user_patterns: Vec<String> = {
                    let mut v = collect_allow_env(op.startup_options.iter().map(|s| s.as_str()));
                    v.extend(collect_allow_env(
                        op.explicit_startup_options.iter().map(|s| s.as_str()),
                    ));
                    v.extend(collect_allow_env(op.cmd_line.iter().map(|s| s.as_str())));
                    v.extend(collect_allow_env(
                        op.explicit_cmd_line.iter().map(|s| s.as_str()),
                    ));
                    v
                };
                let allow_env = effective_allow_env(&user_patterns);
                let a = redact_string_vec(&mut op.startup_options, &allow_env);
                let b = redact_string_vec(&mut op.explicit_startup_options, &allow_env);
                let c = redact_string_vec(&mut op.cmd_line, &allow_env);
                let d = redact_string_vec(&mut op.explicit_cmd_line, &allow_env);
                a || b || c || d
            }
            Payload::WorkspaceStatus(ws) => {
                // Workspace status is user-provided via the workspace_status_command.
                // Keys (usually BUILD_*, STABLE_*) aren't secrets; values typically
                // carry git info. Strip URL credentials but leave values intact -
                // redacting them entirely would break the Aspect Web UI which reads
                // these for display.
                let mut modified = false;
                for item in ws.item.iter_mut() {
                    if let Cow::Owned(s) = redact_url_creds(&item.value) {
                        item.value = s;
                        modified = true;
                    }
                }
                modified
            }
            Payload::BuildMetadata(bm) => {
                // User-provided --build_metadata=KEY=VALUE entries. Two passes:
                //
                //   1. Only scrub URL creds from keys known to carry git URLs.
                //      Doing it unconditionally risks false positives on arbitrary
                //      metadata values that happen to contain `://...@`.
                //   2. Special-case EXPLICIT_COMMAND_LINE: some CI runners stuff
                //      the original command line into metadata as a JSON-encoded
                //      list of strings. Decode, redact each flag, re-encode -
                //      otherwise nested secrets (--remote_header=, --action_env=)
                //      slip through untouched.
                //
                // Users who put a bare secret in `--build_metadata=X=secret`
                // accepted that risk by passing it explicitly; we don't have
                // enough signal to redact arbitrary values.
                let mut modified = false;
                for key in KNOWN_GIT_REPO_URL_KEYS {
                    if let Some(value) = bm.metadata.get_mut(*key) {
                        if let Cow::Owned(s) = redact_url_creds(value) {
                            *value = s;
                            modified = true;
                        }
                    }
                }
                if let Some(raw) = bm.metadata.get_mut(EXPLICIT_COMMAND_LINE_KEY) {
                    // Parse ALLOW_ENV from the embedded command line first so user
                    // overrides apply to this payload (same self-describing pattern
                    // as the command-line events).
                    if let Ok(mut tokens) = serde_json::from_str::<Vec<String>>(raw) {
                        let user_patterns = collect_allow_env(tokens.iter().map(|s| s.as_str()));
                        let allow_env = effective_allow_env(&user_patterns);
                        if redact_string_vec(&mut tokens, &allow_env) {
                            if let Ok(encoded) = serde_json::to_string(&tokens) {
                                *raw = encoded;
                                modified = true;
                            }
                        }
                    }
                }
                modified
            }
            _ => false,
        }
}

/// `event` as a copy of the stream that a screen shows (the task
/// history's) keeps it, when that differs from the stream ([`redact_event`]
/// having run, which hides a fetched URL's credentials too): a command line
/// (an option given as two arguments, `--test_arg x`, read as two), its
/// options as parsed, an action's command line, the build metadata, the
/// workspace status and a configuration's make variables (every
/// `--define`) redacted as any shown command line is
/// ([`redact_shown_args`]; an entry as its `key=value` setting). None for
/// any other event, and for one with nothing more to hide; an action's is
/// only copied when it changes.
pub fn redact_event_shown(event: &BuildEvent) -> Option<BuildEvent> {
    let shown = |v: &[String]| redact_shown_args(v.iter().map(String::as_str));
    match event.payload.as_ref()? {
        Payload::Action(action) => {
            let new = shown(&action.command_line);
            if new == action.command_line {
                return None;
            }
            let mut event = event.clone();
            if let Some(Payload::Action(action)) = event.payload.as_mut() {
                action.command_line = new;
            }
            return Some(event);
        }
        Payload::UnstructuredCommandLine(_)
        | Payload::StructuredCommandLine(_)
        | Payload::OptionsParsed(_)
        | Payload::BuildMetadata(_)
        | Payload::WorkspaceStatus(_)
        | Payload::Configuration(_) => {}
        _ => return None,
    }
    let mut event = event.clone();
    let changed = match event.payload.as_mut()? {
        Payload::UnstructuredCommandLine(ucl) => {
            let new = shown(&ucl.args);
            set_each_changed(&mut ucl.args, new)
        }
        Payload::StructuredCommandLine(cl) => {
            let mut changed = false;
            for section in &mut cl.sections {
                match section.section_type.as_mut() {
                    Some(SectionType::ChunkList(chunks)) => {
                        let new = shown(&chunks.chunk);
                        changed |= set_each_changed(&mut chunks.chunk, new);
                    }
                    Some(SectionType::OptionList(list)) => {
                        let new = redact_combined_forms(&list.option, |args| {
                            redact_shown_args(args.iter().copied())
                        });
                        for (opt, combined) in list.option.iter_mut().zip(new) {
                            if combined != opt.combined_form {
                                let value = option_value_of(&opt.option_name, &combined);
                                changed |= set_if_changed(&mut opt.option_value, value);
                                changed |= set_if_changed(&mut opt.combined_form, combined);
                            }
                        }
                    }
                    None => {}
                }
            }
            changed
        }
        Payload::OptionsParsed(op) => {
            let all: Vec<&str> = [
                &op.startup_options,
                &op.explicit_startup_options,
                &op.cmd_line,
                &op.explicit_cmd_line,
            ]
            .into_iter()
            .flatten()
            .map(String::as_str)
            .collect();
            let user_patterns = collect_allow_env(all.iter().copied());
            let allow_env = effective_allow_env(&user_patterns);
            let mut changed = false;
            for list in [
                &mut op.startup_options,
                &mut op.explicit_startup_options,
                &mut op.cmd_line,
                &mut op.explicit_cmd_line,
            ] {
                let args: Vec<&str> = list.iter().map(String::as_str).collect();
                let new = redact_shown_with(&args, &allow_env);
                changed |= set_each_changed(list, new);
            }
            changed
        }
        Payload::BuildMetadata(bm) => {
            let mut changed = false;
            for (key, value) in bm.metadata.iter_mut() {
                changed |= hide_entry(key, value);
            }
            changed
        }
        Payload::WorkspaceStatus(ws) => {
            let mut changed = false;
            for item in &mut ws.item {
                changed |= hide_entry(&item.key, &mut item.value);
            }
            changed
        }
        Payload::Configuration(config) => {
            let mut changed = false;
            for (key, value) in config.make_variable.iter_mut() {
                changed |= hide_entry(key, value);
            }
            changed
        }
        _ => false,
    };
    changed.then_some(event)
}

/// Hide `value`, a workspace status, build metadata or make variable
/// entry's, as [`redact_entry`] shows it. True if it changed.
fn hide_entry(key: &str, value: &mut String) -> bool {
    let shown = redact_entry(key, value);
    set_if_changed(value, shown)
}

/// `value`, a workspace status, build metadata or make variable entry's,
/// as anything that shows it may: as [`redact_shown_args`] hides the
/// setting `key=value`, or, for the command line some CI runners keep in
/// `EXPLICIT_COMMAND_LINE`, that command line redacted so: a JSON list of
/// its arguments, else one string split at whitespace.
pub fn redact_entry(key: &str, value: &str) -> String {
    if key == EXPLICIT_COMMAND_LINE_KEY {
        if let Ok(tokens) = serde_json::from_str::<Vec<String>>(value) {
            let shown = redact_shown_args(tokens.iter().map(String::as_str));
            return serde_json::to_string(&shown).unwrap_or_else(|_| REDACTED.to_owned());
        }
        return redact_shown_args(value.split_whitespace()).join(" ");
    }
    let setting = format!("{key}={value}");
    let shown = redact_shown_args([setting.as_str()]).remove(0);
    match shown.strip_prefix(&format!("{key}=")) {
        Some(shown) => shown.to_owned(),
        None => REDACTED.to_owned(),
    }
}

/// Set each of `old` to its counterpart in `new`; true if any differed.
fn set_each_changed(old: &mut [String], new: Vec<String>) -> bool {
    old.iter_mut()
        .zip(new)
        .fold(false, |changed, (o, n)| set_if_changed(o, n) || changed)
}

/// Set `old` to `new`; true if they differed.
fn set_if_changed(old: &mut String, new: String) -> bool {
    if *old == new {
        return false;
    }
    *old = new;
    true
}

/// Extract ALLOW_ENV patterns from a structured command line by walking the
/// `--build_metadata` options nested inside OptionList sections.
fn collect_allow_env_from_command_line(cl: &CommandLine) -> Vec<String> {
    let mut out = Vec::new();
    for section in &cl.sections {
        let Some(section_type) = section.section_type.as_ref() else {
            continue;
        };
        match section_type {
            SectionType::ChunkList(cl) => {
                out.extend(collect_allow_env(cl.chunk.iter().map(|s| s.as_str())));
            }
            SectionType::OptionList(ol) => {
                for opt in &ol.option {
                    if let Some(v) = parse_allow_env_flag(&opt.combined_form) {
                        out.extend(v);
                    }
                    // Also check option_name/option_value in case combined_form
                    // is empty (e.g. canonical form).
                    if opt.option_name.eq_ignore_ascii_case("build_metadata") {
                        if let Some((key, val)) = opt.option_value.split_once('=') {
                            if key.eq_ignore_ascii_case("ALLOW_ENV") {
                                out.extend(
                                    val.split(',')
                                        .map(|s| s.trim().to_string())
                                        .filter(|s| !s.is_empty()),
                                );
                            }
                        }
                    }
                }
            }
        }
    }
    out
}

/// `v`, a command line's arguments, by the stream's rules
/// ([`redact_command_args`]), a value given as the next argument included.
/// True if any changed.
fn redact_string_vec(v: &mut [String], allow_env: &[&str]) -> bool {
    let args: Vec<&str> = v.iter().map(String::as_str).collect();
    let new = redact_command_args(&args, allow_env);
    set_each_changed(v, new)
}

fn redact_command_line(cl: &mut CommandLine, allow_env: &[&str]) -> bool {
    let mut modified = false;
    for section in cl.sections.iter_mut() {
        let Some(section_type) = section.section_type.as_mut() else {
            continue;
        };
        match section_type {
            SectionType::ChunkList(cl) => {
                modified |= redact_string_vec(&mut cl.chunk, allow_env);
            }
            SectionType::OptionList(ol) => {
                let new =
                    redact_combined_forms(&ol.option, |args| redact_command_args(args, allow_env));
                for (opt, combined) in ol.option.iter_mut().zip(new) {
                    let value = redact_option_value(&opt.option_name, &opt.option_value, allow_env);
                    if let Cow::Owned(value) = value {
                        opt.option_value = value;
                        modified = true;
                    }
                    modified |= set_if_changed(&mut opt.combined_form, combined);
                }
            }
        }
    }
    modified
}

/// The combined forms of `options` redacted by `redact`, one per option.
/// An option given as two arguments (`--test_arg x`,
/// `--remote_header x-api-key=…`) is written as one string with a space;
/// it is redacted as the one argument `--name=value`, so its value is read
/// as its flag's and never as a flag of its own (`--test_arg
/// --remote_header`), and written back with its space.
fn redact_combined_forms(
    options: &[CmdOption],
    redact: impl FnOnce(&[&str]) -> Vec<String>,
) -> Vec<String> {
    let spaced: Vec<Option<&str>> = options
        .iter()
        .map(|opt| {
            opt.combined_form
                .strip_prefix("--")?
                .strip_prefix(opt.option_name.as_str())?
                .strip_prefix(' ')
        })
        .collect();
    let joined: Vec<String> = options
        .iter()
        .zip(&spaced)
        .map(|(opt, value)| match value {
            Some(value) => format!("--{}={value}", opt.option_name),
            None => opt.combined_form.clone(),
        })
        .collect();
    let args: Vec<&str> = joined.iter().map(String::as_str).collect();
    redact(&args)
        .into_iter()
        .zip(options.iter().zip(&spaced))
        .map(|(redacted, (opt, value))| match value {
            None => redacted,
            Some(_) => {
                let flag = format!("--{}", opt.option_name);
                match redacted.strip_prefix(&format!("{flag}=")) {
                    Some(v) => format!("{flag} {v}"),
                    None => format!("{flag} {REDACTED}"),
                }
            }
        })
        .collect()
}

/// The value an option's redacted combined form `combined` gives it: what
/// follows `--<name>=` or `--<name> `, or the whole value hidden where
/// neither starts it.
fn option_value_of(name: &str, combined: &str) -> String {
    let flag = format!("--{name}");
    combined
        .strip_prefix(&flag)
        .and_then(|rest| rest.strip_prefix(['=', ' ']))
        .map_or_else(|| REDACTED.to_owned(), str::to_owned)
}

/// The URL of each fetch `event` names (its own id's, its children's) with
/// its credentials hidden ([`redact_url_creds`]), as a `--registry` or a
/// repository's URL may hold them. True if any changed.
fn redact_fetch_ids(event: &mut BuildEvent) -> bool {
    use axl_proto::build_event_stream::build_event_id::Id;
    let mut modified = false;
    for id in event.id.iter_mut().chain(event.children.iter_mut()) {
        if let Some(Id::Fetch(fetch)) = id.id.as_mut()
            && let Cow::Owned(url) = redact_url_creds(&fetch.url)
        {
            fetch.url = url;
            modified = true;
        }
    }
    modified
}

/// A whole command-line arg list by the stream's rules, each arg scrubbed by
/// [`redact_flag`] with `allow_env` (the env-passthrough allowlist): the
/// first pass of [`redact_shown_args`]. A header or env-passthrough flag
/// with no `=` takes the next argument as its value, which is redacted as
/// that flag's would be, an rc entry's (`--default_override=N:section=`)
/// alike.
fn redact_command_args(args: &[&str], allow_env: &[&str]) -> Vec<String> {
    let mut takes_value: Option<&str> = None;
    args.iter()
        .map(|&a| {
            if let Some(name) = takes_value.take() {
                return map_override_payload(a, |value| {
                    redact_option_value(name, value, allow_env)
                })
                .into_owned();
            }
            let option = crate::rc::override_payload(a).unwrap_or(a);
            if let Some(name) = option.strip_prefix("--")
                && stream_takes_value(name)
            {
                takes_value = Some(name);
            }
            redact_flag(a, allow_env).into_owned()
        })
        .collect()
}

/// Whether the stream's rules read the next argument after `--<name>` (a
/// header or env-passthrough flag given with no `=`) as its value.
fn stream_takes_value(name: &str) -> bool {
    is_header_flag(name) || ENV_VAR_OPTION_NAMES.contains(&name)
}

/// Words that mark a name as one that may hold a secret wherever in one of
/// its words they are (`API_TOKEN`, `TOKENFILE`, `JSESSIONID`,
/// `SIGNING_KEYSTORE`, `PRIVATEKEYDATA`, `AUTHDATA`, `COOKIEJAR`), but in
/// an ordinary word ([`ORDINARY_WORDS`]).
const SECRET_WORDS: &[&str] = &[
    "token",
    "password",
    "passwd",
    "passphrase",
    "passcode",
    "pwd",
    "secret",
    "credential",
    "creds",
    "auth",
    "key",
    "cookie",
    "session",
];

/// Ordinary words that hold one of [`SECRET_WORDS`] and mark no secret
/// (`COMMIT_AUTHOR`, `bes_keywords`).
const ORDINARY_WORDS: &[&str] = &[
    "author",
    "authored",
    "authority",
    "authorship",
    "keyword",
    "keyboard",
    "monkey",
    "turkey",
    "hockey",
    "donkey",
    "jockey",
    "whiskey",
];

/// Words that mark a name only as a whole word: as part of one they are
/// too often something else (`BYPASS`, `PATH`).
const WHOLE_SECRET_WORDS: &[&str] = &["pass", "pat", "jwt"];

/// A word that marks a name wherever in one of its words it is
/// (`X_HEADER_VALUE`, `XHEADER`, `--remote_header`, a lone `--header`), but
/// as the first word of a flag's name of more than one: a tool's
/// `--header-filter`, `--header_out` and `--headers-dir` hold no header.
const HEADER_WORD: &str = "header";

/// Whole names that read as a secret's but are none: the working
/// directory's variables (`PWD`).
const NOT_SECRET_NAMES: &[&str] = &["pwd", "oldpwd"];

/// The Bazel flags that take no value (booleans, expansions, startup flags
/// too), from the table `tools/gen_bazel_value_flags.sh` generates from
/// `bazel help` for the CLI's flag passthrough: every line of it that is a
/// quoted flag and a comma. A test asserts it holds more than 500 flags,
/// so a change of the table's shape fails it rather than emptying this.
static NO_VALUE_FLAGS: std::sync::LazyLock<std::collections::HashSet<&'static str>> =
    std::sync::LazyLock::new(|| {
        include_str!("../../../aspect-cli/src/builtins/aspect/bazel/no_value_flags.axl")
            .lines()
            .filter_map(|l| l.trim().strip_prefix('"')?.strip_suffix("\","))
            .collect()
    });

/// The words of `name`: split at each character that is no letter or
/// digit, and where a lowercase letter meets an uppercase one, lowercased,
/// trailing digits dropped (`GITHUB_TOKEN2`, `API_KEY2`), none empty.
fn name_words(name: &str) -> Vec<String> {
    let mut words: Vec<String> = vec![String::new()];
    let mut after_lower = false;
    for c in name.chars() {
        if !c.is_alphanumeric() || (after_lower && c.is_uppercase()) {
            words.push(String::new());
        }
        if c.is_alphanumeric() {
            words.last_mut().expect("a word").extend(c.to_lowercase());
        }
        after_lower = c.is_lowercase();
    }
    words
        .into_iter()
        .map(|w| w.trim_end_matches(|c: char| c.is_ascii_digit()).to_owned())
        .filter(|w| !w.is_empty())
        .collect()
}

/// Whether `word`, one of a name's ([`name_words`]), reads as a secret's:
/// it holds one of [`SECRET_WORDS`] and is none of [`ORDINARY_WORDS`], it
/// is one of [`WHOLE_SECRET_WORDS`] (a plural too), or, where `header`
/// counts, it holds [`HEADER_WORD`].
fn secret_word(word: &str, header: bool) -> bool {
    let single = word.strip_suffix('s').unwrap_or(word);
    let is = |list: &[&str]| list.contains(&word) || list.contains(&single);
    is(WHOLE_SECRET_WORDS)
        || (header && word.contains(HEADER_WORD))
        || (!is(ORDINARY_WORDS) && SECRET_WORDS.iter().any(|w| word.contains(w)))
}

/// Whether a flag's or a setting's `name` reads as one that may hold a
/// secret: one of its words does ([`secret_word`]). A single-dash flag's
/// letter is no part of its name (`-DPAT`, `-AJWT` read as `PAT`, `JWT`).
/// `header` counts in every word but the first of a flag's name of more
/// than one word (a tool's `--header-filter`, `--header_out`,
/// `--headers-dir`; a lone `--header`, as curl takes, holds one). A
/// setting (`NAME=`, an env var) named as one of [`NOT_SECRET_NAMES`]
/// (`PWD`) is none; a flag so named (`--pwd`) is.
fn secret_name(name: &str) -> bool {
    let flag = name.starts_with("--");
    let name = match name.strip_prefix('-') {
        Some(rest) if !flag => rest.get(1..).unwrap_or_default(),
        _ => name,
    };
    if !flag
        && NOT_SECRET_NAMES
            .iter()
            .any(|n| name.eq_ignore_ascii_case(n))
    {
        return false;
    }
    let words = name_words(name);
    words.iter().enumerate().any(|(i, w)| {
        let tool_header_flag =
            flag && words.len() > 1 && i == 0 && matches!(w.as_str(), "header" | "headers");
        secret_word(w, !tool_header_flag)
    })
}

/// A command line as anything that shows or keeps it may: Bazel's command
/// line in the task history and in the `--announce-bazel-*` lines, the
/// terminal UI and check runs (through `bazel.redact_flags`). The stream's
/// rules ([`redact_flag`]), then what a setting named like a secret holds
/// hidden ([`secret_name`]), which the stream keeps for its backend; the
/// `ALLOW_ENV` allowlist read from the args themselves. One string out per
/// string in; an rc entry (`--default_override=N:section=<option>`) is
/// hidden as its option typed would be ([`map_override_payload`]).
pub fn redact_shown_args<'a>(args: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    let args: Vec<&str> = args.into_iter().collect();
    let user_patterns = collect_allow_env(args.iter().copied());
    redact_shown_with(&args, &effective_allow_env(&user_patterns))
}

/// [`redact_shown_args`] with `allow_env` as the allowlist. What it hides
/// besides the stream's rules (`hide_secret_setting`): a secret-named
/// setting's value whatever flag carries it (`--client_secret=x`,
/// `--define=API_TOKEN=x`, `--test_arg=--password=x`, `--copt=-DKEY=x`,
/// `--test_arg=--token x`, `--bazel-flag=--define=API_TOKEN=x`), and a
/// positional `API_TOKEN=x` (a workspace status or build metadata entry,
/// given as `key=value`). A value may come as the next arg too:
///
/// - a flag whose value is a secret-named or header flag with none of its
///   own (`--test_arg=--password`, or `--test_arg` `--password`,
///   [`hides_next_value`]) hides the value of the next arg that is the
///   same flag again (`--test_arg=x`, or `--test_arg` `x`);
/// - a bare secret-named flag (`--password`, `--api-token`) hides the next
///   arg when that is no flag nor a value always safe to show (`true`),
///   unless Bazel takes no value for it ([`NO_VALUE_FLAGS`]:
///   `--google_default_credentials foo:bar` hides nothing); a header or
///   env-passthrough flag's value keeps what the stream's rules leave of
///   it (`Authorization:<REDACTED>`).
///
/// A value always safe to show (`SAFE_ENV_VALUES`: `true`, `0`) is never
/// hidden for its name (`--google_default_credentials=true`), nor is a
/// label a Starlark flag or a `--flag_alias` names
/// (`--//:auth_impl=//:key_target`).
fn redact_shown_with(args: &[&str], allow_env: &[&str]) -> Vec<String> {
    let mut owner: Option<String> = None;
    let mut bare: Option<String> = None;
    redact_command_args(args, allow_env)
        .into_iter()
        .map(|arg| {
            let after = bare.take();
            let owned_by = owner.take();
            map_override_payload(&arg, |option| {
                let flag_like = option.starts_with('-');
                if flag_like && !option.contains(['=', ' ']) {
                    if let Some(flag) = &after
                        && !hides_next_value(flag)
                        && hides_next_value(option)
                    {
                        owner = Some(flag.clone());
                    } else if owned_by.as_deref() == Some(option) {
                        owner = owned_by.clone();
                    }
                    bare = Some(option.to_owned());
                    return Cow::Borrowed(option);
                }
                if let Some(flag) = &after
                    && !flag_like
                    && (owned_by.as_deref() == Some(flag.as_str())
                        || (secret_name(flag)
                            && !stream_takes_value(flag.trim_start_matches('-'))
                            && !NO_VALUE_FLAGS.contains(flag.as_str())
                            && !SAFE_ENV_VALUES.contains(&option)))
                {
                    return Cow::Owned(REDACTED.to_owned());
                }
                let (name, value) = option.split_once('=').unwrap_or((option, ""));
                if option.contains('=') && owned_by.as_deref() == Some(name) {
                    return Cow::Owned(format!("{name}={REDACTED}"));
                }
                if option.contains('=')
                    && !value.contains(['=', ' '])
                    && value.starts_with('-')
                    && hides_next_value(value)
                {
                    owner = Some(name.to_string());
                }
                hide_secret_setting(option, allow_env)
            })
            .into_owned()
        })
        .collect()
}

/// Whether `flag` (`--password`, `--remote_header`), given as another
/// flag's value (`--test_arg=--password`), makes the next value of that
/// flag a secret: its name reads as a secret's, or it is a header flag.
fn hides_next_value(flag: &str) -> bool {
    secret_name(flag) || is_header_flag(flag.trim_start_matches('-'))
}

/// The shortest value [`values_to_scrub`] gives: a shorter one would match
/// too much of a scrubbed copy that is not it.
const MIN_SCRUBBED_LEN: usize = 8;

/// The values [`redact_shown_args`] hides in `args` that are secrets
/// whatever else holds them, for a copy of what Bazel was given that is
/// scrubbed by value ([`Scrubber`]), such as the task history's copy of the
/// build event stream or its telemetry, where they may also be in an
/// action's command line or Bazel's own output: a header's value, a URL's
/// credentials, a secret-named setting's value, each part of one that is
/// token-shaped ([`scrubbable`]). A hidden value is split into parts at
/// whitespace and `:` (`user:password`, `Bearer abc`), each trimmed of
/// quotes and `;`, a header's name (`Authorization:`) and a word that reads
/// as a relative label (`pkg:impl_v2`, [`reads_as_relative_label`]) left
/// out. Not an env
/// var's hidden only for being off the allowlist (`--action_env=CC=clang`),
/// nor a whole argument that is a flag taken as a value.
pub fn values_to_scrub<'a>(args: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    let args: Vec<&str> = args.into_iter().collect();
    let shown = redact_shown_with(&args, &["*"]);
    let mut out: Vec<String> = vec![];
    for (arg, shown) in args.iter().zip(&shown) {
        let option = crate::rc::override_payload(arg).unwrap_or(arg);
        for value in replaced_texts(arg, shown) {
            if value == option && value.starts_with('-') {
                continue;
            }
            for word in value.split_whitespace() {
                if secret_header_value_start(word).is_some_and(|at| at == word.len())
                    || reads_as_relative_label(word.trim_matches(['\'', '"', ';']))
                {
                    continue;
                }
                let mut parts: Vec<&str> = word.split(':').collect();
                if parts.len() > 1 && secret_header_value_start(word).is_some() {
                    parts.remove(0);
                }
                for part in parts {
                    let part = part.trim_matches(['\'', '"', ';']);
                    if scrubbable(part) && !out.iter().any(|v| v == part) {
                        out.push(part.to_owned());
                    }
                }
            }
        }
    }
    out
}

/// Whether `part`, of a secret a shown command line hides, is token-shaped,
/// so it may be scrubbed wherever else it is in a copy without rewriting
/// text that is no secret: [`MIN_SCRUBBED_LEN`] long or more, no flag
/// (`--verbose_failures`), no path, URL or anything else with a `/` in it
/// (`/home/runner/keys`, `include/foo`), no label or target pattern
/// ([`reads_as_label_or_pattern`]), no number or date (`20240101`), and no
/// plain word of lowercase letters, `_` and `-` (`production`,
/// `sentencepiece`), whatever the name it was given under. Such a part is
/// still hidden wherever a command line is shown; it is only not looked for
/// in other text, which holds labels, paths and words like it.
fn scrubbable(part: &str) -> bool {
    part.len() >= MIN_SCRUBBED_LEN
        && !part.starts_with("--")
        && !part.contains('/')
        && !reads_as_label_or_pattern(part)
        && !part
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'.' | b'-' | b'_' | b'+'))
        && !part
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b == b'_' || b == b'-')
}

/// Whether `word` reads as a label relative to the workspace, a package and
/// a target of lowercase letters, digits and `_./+-` (`pkg:impl_v2`,
/// `foo/bar:baz`), as a secret with a `:` in it (`ci:Passw0rd`) seldom
/// does.
fn reads_as_relative_label(word: &str) -> bool {
    let label_byte = |b: u8| {
        b.is_ascii_lowercase()
            || b.is_ascii_digit()
            || matches!(b, b'_' | b'.' | b'/' | b'+' | b'-')
    };
    word.split_once(':').is_some_and(|(package, target)| {
        !package.is_empty()
            && !target.is_empty()
            && package.bytes().all(label_byte)
            && target.bytes().all(|b| b != b'/' && label_byte(b))
    })
}

/// Whether `value` reads as a label or a target pattern: a target label
/// ([`is_target_label`]: `//pkg:x`, `:x`, `@repo//x`) or a pattern
/// (`pkg/...`). An `@` with no repository and `//` after it
/// (`@Sup3rSecret`) is none.
fn reads_as_label_or_pattern(value: &str) -> bool {
    is_target_label(value) || value.contains("...")
}

/// The text of `original` that each [`REDACTED`] in `redacted` stands for,
/// in order, where `redacted` is `original` with spans each replaced by one
/// (as every redaction here makes it): the text before the first marker
/// starts `original`, the text after the last ends it, and each between is
/// taken at its first place after the span before it. Nothing where
/// `redacted` is no such copy of `original`.
fn replaced_texts<'a>(original: &'a str, redacted: &str) -> Vec<&'a str> {
    let pieces: Vec<&str> = redacted.split(REDACTED).collect();
    let (Some(first), Some(last)) = (pieces.first(), pieces.last()) else {
        return vec![];
    };
    if pieces.len() < 2
        || original.len() < first.len() + last.len()
        || !original.starts_with(first)
        || !original[first.len()..].ends_with(last)
    {
        return vec![];
    }
    let end = original.len() - last.len();
    let mut at = first.len();
    let mut out = vec![];
    for piece in &pieces[1..pieces.len() - 1] {
        let Some(i) = original[at..end].find(piece) else {
            return vec![];
        };
        out.push(&original[at..at + i]);
        at += i + piece.len();
    }
    out.push(&original[at..end]);
    out
}

/// `redact(option)`, its wrapper kept, for the option a
/// `--default_override=N:section=<option>` token carries, which is how the
/// CLI restates an rc-file entry; `redact(arg)` for any other token. Every
/// rule that reads one flag goes through it, so an rc entry is redacted
/// exactly as the same flag typed on the command line.
fn map_override_payload<'a>(
    arg: &'a str,
    redact: impl FnOnce(&'a str) -> Cow<'a, str>,
) -> Cow<'a, str> {
    let Some(option) = crate::rc::override_payload(arg) else {
        return redact(arg);
    };
    let wrapper = &arg[..arg.len() - option.len()];
    match redact(option) {
        Cow::Owned(redacted) => Cow::Owned(format!("{wrapper}{redacted}")),
        Cow::Borrowed(_) => Cow::Borrowed(arg),
    }
}

/// `arg`, a flag, a setting or a word (not a `--default_override`, which
/// [`map_override_payload`] unwraps first), with what a secret in it holds
/// hidden:
///
/// - all of an argument that is a command written as one string (its name,
///   before the first `=`, has whitespace in it: `curl h; TOKEN=x ./run`),
///   or a header with no `=` (`Authorization: Bearer x`), read as a command
///   ([`hide_in_command`]);
/// - its whole value when `name` reads as a secret's ([`secret_name`];
///   `API_TOKEN=Bearer x` hides `Bearer x`), `name` never a URL;
/// - when its value is a secret-named flag and that flag's value as one
///   argument (`--test_arg=--token Bearer x`, `--token -abc`), all that
///   value;
/// - when its value is a flag (`--bazel-flag=--define=…`, `--copt=-DKEY=x`),
///   that flag as itself;
/// - when its value is a command or a header (`--run_under=env A=1 TOKEN=x
///   sh`, `--test_arg=Authorization: Bearer x`), each secret it holds
///   ([`hide_in_command`]);
/// - when its value is one setting (`--define=API_TOKEN=x`), all the rest
///   of it where its name reads as a secret's, else each secret its value
///   holds (`--define=X=Authorization: Bearer x`).
///
/// A header flag keeps what [`redact_flag`] leaves it, and a flag whose
/// name ends in `_env` takes the env-passthrough rule, `allow_env`
/// included, but for a variable whose name reads as a secret's, hidden
/// whatever `allow_env` lets through. A value always safe to show
/// (`SAFE_ENV_VALUES`) is kept, and so is a target label given to a
/// Starlark flag (`--//:auth_impl=//:impl`) or a `--flag_alias`
/// ([`is_target_label`]); any other value that looks like a label
/// (`--define=DB_PASSWORD=@pw`, `--@r//:api_key=@k1`) is hidden.
fn hide_secret_setting<'a>(arg: &'a str, allow_env: &[&str]) -> Cow<'a, str> {
    let Some((name, value)) = arg.split_once('=') else {
        return match secret_header_value_start(arg) {
            Some(_) => hide_in_command(arg),
            None => Cow::Borrowed(arg),
        };
    };
    if name.contains(char::is_whitespace) {
        return hide_in_command(arg);
    }
    let bare = name.strip_prefix("--").unwrap_or(name);
    if is_header_flag(bare) {
        return Cow::Borrowed(arg);
    }
    let safe = |v: &str| SAFE_ENV_VALUES.contains(&v);
    let rewrap = |v: Cow<'_, str>| match v {
        Cow::Owned(v) => Cow::Owned(format!("{name}={v}")),
        Cow::Borrowed(_) => Cow::Borrowed(arg),
    };
    if name.starts_with("--") && name.to_lowercase().ends_with("_env") {
        if let Some((key, val)) = value.split_once('=')
            && secret_name(key)
            && !safe(val)
        {
            return Cow::Owned(format!("{name}={key}={REDACTED}"));
        }
        return rewrap(redact_env_value(value, allow_env));
    }
    let starlark = name.starts_with("--//") || name.starts_with("--@");
    if !name.contains("://") && secret_name(name) {
        if safe(value) || (starlark && is_target_label(value)) {
            return Cow::Borrowed(arg);
        }
        return Cow::Owned(format!("{name}={REDACTED}"));
    }
    let first = value.split_whitespace().next().unwrap_or_default();
    if first.starts_with('-') && !first.contains('=') && secret_name(first) && first != value {
        let rest = value[first.len()..].trim_start();
        if !rest.is_empty() {
            let head = &value[..value.len() - rest.len()];
            return Cow::Owned(format!("{name}={head}{REDACTED}"));
        }
    }
    if value.starts_with('-') && value.contains('=') {
        return rewrap(hide_secret_setting(value, allow_env));
    }
    if (value.contains(char::is_whitespace) && !first.contains('='))
        || secret_header_value_start(value).is_some()
    {
        return rewrap(hide_in_command(value));
    }
    if let Some((inner, val)) = value.split_once('=') {
        if !inner.contains("://")
            && secret_name(inner)
            && !safe(val)
            && !(name == "--flag_alias" && is_target_label(val))
        {
            return Cow::Owned(format!("{name}={inner}={REDACTED}"));
        }
        if let Cow::Owned(v) = hide_in_command(val) {
            return Cow::Owned(format!("{name}={inner}={v}"));
        }
    }
    Cow::Borrowed(arg)
}

/// `command`, a command line written as one string (`env A=1 TOKEN=x sh`,
/// `curl https://h/x; API_TOKEN=y ./deploy`, `-H 'Authorization: Bearer x'`),
/// with what each secret in it holds hidden ([`command_secret_spans`]). Its
/// whitespace is kept.
fn hide_in_command(command: &str) -> Cow<'_, str> {
    let mut hidden = command_secret_spans(command);
    if hidden.is_empty() {
        return Cow::Borrowed(command);
    }
    hidden.sort_by_key(|r| r.start);
    let mut out = String::with_capacity(command.len());
    let mut copied = 0;
    for r in hidden {
        if r.start >= copied {
            out.push_str(&command[copied..r.start]);
            out.push_str(REDACTED);
        }
        copied = copied.max(r.end);
    }
    out.push_str(&command[copied..]);
    Cow::Owned(out)
}

/// Where the secrets of `command` ([`hide_in_command`]) are, word by word
/// ([`command_words`]):
///
/// - a quoted word (`'TOKEN=x ./run'`) is read as a command of its own;
/// - an HTTP header whose name reads as a secret's (`Authorization: Bearer
///   x`, `X-Api-Key:x`, [`secret_header_value_start`]), on its own or as a
///   flag's value (`--header=Authorization: x`), hides its value: the rest
///   of the word, or, for a word that ends with the name, every word after
///   it;
/// - a `NAME=value` word whose name reads as a secret's ([`secret_name`],
///   never a URL) hides its value, to its closing quote where it opens one
///   and past an escaped space (`TOKEN=a\ b`), the next word too where the
///   value is a scheme (`TOKEN=Bearer x`, [`AUTH_SCHEMES`]), and every word
///   after where it is a header's name alone (`--header=X-Foo: v`), but
///   for a value always safe to show;
/// - a secret-named flag with no value of its own (`--token x`) hides the
///   next word, unless that is a flag too, and the word after it where the
///   next is a scheme (`--token Bearer x`).
fn command_secret_spans(command: &str) -> Vec<std::ops::Range<usize>> {
    let words = command_words(command);
    let mut hidden: Vec<std::ops::Range<usize>> = vec![];
    for (i, word) in words.iter().enumerate() {
        let text = &command[word.clone()];
        if let Some(q) = text.chars().next().filter(|c| matches!(c, '"' | '\''))
            && text.len() >= 2
            && text.ends_with(q)
        {
            let inner = word.start + 1..word.end - 1;
            hidden.extend(
                command_secret_spans(&command[inner.clone()])
                    .into_iter()
                    .map(|r| r.start + inner.start..r.end + inner.start),
            );
            continue;
        }
        if let Some(at) = secret_header_value_start(text) {
            let rest = &text[at..];
            if rest.trim().is_empty() {
                if let (Some(next), Some(last)) = (words.get(i + 1), words.last()) {
                    hidden.push(next.start..last.end);
                }
                break;
            }
            let skip = rest.len() - rest.trim_start().len();
            hidden.push(word.start + at + skip..word.end);
            continue;
        }
        if let Some(eq) = text.find('=') {
            let (name, value) = (&text[..eq], &text[eq + 1..]);
            // A header given as a flag's value (`--header=Authorization:`).
            if let Some(at) = secret_header_value_start(value) {
                let rest = &value[at..];
                if rest.trim().is_empty() {
                    if let (Some(next), Some(last)) = (words.get(i + 1), words.last()) {
                        hidden.push(next.start..last.end);
                    }
                    break;
                }
                hidden.push(word.start + eq + 1 + at..word.end);
                continue;
            }
            if !value.is_empty()
                && !name.contains("://")
                && secret_name(name)
                && !SAFE_ENV_VALUES.contains(&value)
            {
                // A scheme (`TOKEN=Bearer x`) takes the next word with it, a
                // header's name alone (`--header=X-Foo:`) every word after.
                let end = match (words.get(i + 1), words.last()) {
                    (Some(_), Some(last)) if value.ends_with(':') => last.end,
                    (Some(next), _)
                        if AUTH_SCHEMES.iter().any(|s| s.eq_ignore_ascii_case(value)) =>
                    {
                        next.end
                    }
                    _ => word.end,
                };
                hidden.push(word.start + eq + 1..end);
            }
        } else if text.starts_with('-')
            && secret_name(text)
            && let Some(next) = words.get(i + 1)
            && !command[next.clone()].starts_with('-')
        {
            let scheme = AUTH_SCHEMES
                .iter()
                .any(|s| s.eq_ignore_ascii_case(&command[next.clone()]));
            match words.get(i + 2) {
                Some(after) if scheme => hidden.push(next.start..after.end),
                _ => hidden.push(next.clone()),
            }
        }
    }
    hidden
}

/// The schemes an `Authorization` value starts with, whose credentials are
/// the next word (`Bearer x`).
const AUTH_SCHEMES: &[&str] = &["bearer", "basic", "digest", "token", "bot", "negotiate"];

/// Where the value of an HTTP header written `Name: value` or `Name:value`
/// starts in `word` (a leading quote skipped), when its name reads as a
/// secret's (`Authorization`, `Proxy-Authorization`, `X-Api-Key`,
/// `Cookie`): the offset just past the `:`. None for any other word, a
/// URL's scheme (`https:`) among them.
fn secret_header_value_start(word: &str) -> Option<usize> {
    let skip = usize::from(word.starts_with(['"', '\'']));
    let rest = &word[skip..];
    let colon = rest.find(':')?;
    let name = &rest[..colon];
    (!name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        && !rest[colon..].starts_with("://")
        && secret_name(name))
    .then_some(skip + colon + 1)
}

/// Where each word of `command` is: split at whitespace outside quotes and
/// not escaped with a backslash, so a quoted part (`TOKEN="a b"`, `'x y'`,
/// `"a\" b"`) and an escaped space (`a\ b`) stay in their word, a quote
/// running to its closing quote or the end.
fn command_words(command: &str) -> Vec<std::ops::Range<usize>> {
    let mut words = vec![];
    let mut start: Option<usize> = None;
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for (i, c) in command.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match quote {
            Some('\'') if c == '\'' => quote = None,
            Some('\'') => {}
            Some(_) if c == '\\' => escaped = true,
            Some(q) if c == q => quote = None,
            Some(_) => {}
            None if c.is_whitespace() => {
                if let Some(s) = start.take() {
                    words.push(s..i);
                }
            }
            None => {
                start.get_or_insert(i);
                match c {
                    '\\' => escaped = true,
                    '"' | '\'' => quote = Some(c),
                    _ => {}
                }
            }
        }
    }
    if let Some(s) = start {
        words.push(s..command.len());
    }
    words
}

/// Whether `value` is a target label (`//pkg:x`, `:x`, `@repo//pkg:x`,
/// `@//pkg`), as a Starlark flag or a `--flag_alias` takes one: an `@` read
/// so only when a repository's name (lowercase) and `//` follow it, so
/// `@Sup3rSecret` is no label.
fn is_target_label(value: &str) -> bool {
    if value.starts_with("//") || value.starts_with(':') {
        return true;
    }
    let Some(rest) = value.strip_prefix('@') else {
        return false;
    };
    let repo_end = rest.find("//").unwrap_or(rest.len());
    rest[repo_end..].starts_with("//")
        && rest[..repo_end].bytes().all(|b| {
            b.is_ascii_lowercase()
                || b.is_ascii_digit()
                || matches!(b, b'_' | b'-' | b'.' | b'+' | b'~')
        })
}

/// Build a redactor closure that redacts a list of flags as
/// [`redact_shown_args`] does, a value given as the next flag included.
///
/// The `ALLOW_ENV` allowlist is collected once from `flags` (which should be
/// the full set the closure will be applied across, so inline
/// `--build_metadata=ALLOW_ENV=…` is honored). Use when flags are redacted
/// a part at a time, e.g. the `--announce-bazel-rc` disclosure, which
/// renders each rc file's sections apart.
pub fn redactor<'a>(flags: impl IntoIterator<Item = &'a str>) -> impl Fn(&[&str]) -> Vec<String> {
    let user_patterns = collect_allow_env(flags);
    move |part: &[&str]| redact_shown_with(part, &effective_allow_env(&user_patterns))
}

/// Scrub a single flag string (`--name=value` / `--name value` / positional).
///
/// - Name-only flags (no `=`): leave untouched.
/// - `--header-like=VALUE`: redact entire VALUE.
/// - `--env-like=KEY=VALUE`: redact VALUE unless KEY is on `allow_env` or
///   is a known-safe literal; strip URL creds when KEY is a known git URL var.
/// - Other `--name=value`: strip URL creds from VALUE, or, when VALUE is a
///   flag itself (`--bazel-flag=--remote_header=…`), redact it as one.
/// - `--default_override=N:section=<option>`: `<option>` by the rules above
///   ([`map_override_payload`]), since that is how the CLI restates rc-file
///   entries.
pub fn redact_flag<'a>(arg: &'a str, allow_env: &[&str]) -> Cow<'a, str> {
    map_override_payload(arg, |option| redact_one_flag(option, allow_env))
}

/// [`redact_flag`] for a token that is not a `--default_override`.
fn redact_one_flag<'a>(arg: &'a str, allow_env: &[&str]) -> Cow<'a, str> {
    // Positional / non-flag: only URL-creds scrub.
    if !arg.starts_with("--") {
        return redact_url_creds(arg);
    }
    let Some(eq) = arg.find('=') else {
        // `--flag` with no value - nothing to redact.
        return Cow::Borrowed(arg);
    };
    let name = &arg[2..eq];
    let value = &arg[eq + 1..];

    if is_header_flag(name) {
        return Cow::Owned(format!("--{}={}", name, redact_header_value(value)));
    }
    if ENV_VAR_OPTION_NAMES.contains(&name) {
        let new_value = redact_env_value(value, allow_env);
        return match new_value {
            Cow::Owned(v) => Cow::Owned(format!("--{}={}", name, v)),
            Cow::Borrowed(_) => Cow::Borrowed(arg),
        };
    }
    // A flag carried as another's value is redacted as itself.
    if value.starts_with("--") {
        return match redact_flag(value, allow_env) {
            Cow::Owned(v) => Cow::Owned(format!("--{}={}", name, v)),
            Cow::Borrowed(_) => Cow::Borrowed(arg),
        };
    }
    // Other flags: strip URL creds from the value.
    match redact_url_creds(value) {
        Cow::Owned(v) => Cow::Owned(format!("--{}={}", name, v)),
        Cow::Borrowed(_) => Cow::Borrowed(arg),
    }
}

/// The raw value portion of a structured command-line option. Uses the same
/// rules as `redact_flag` but starting from the `option_value` directly; only a
/// `--default_override`, whose value wraps a whole option, is rebuilt into a
/// token and redacted as one.
fn redact_option_value<'a>(name: &str, value: &'a str, allow_env: &[&str]) -> Cow<'a, str> {
    if name == crate::rc::DEFAULT_OVERRIDE_OPTION {
        let token = format!("--{name}={value}");
        return match redact_flag(&token, allow_env) {
            Cow::Owned(redacted) => Cow::Owned(redacted[token.len() - value.len()..].to_owned()),
            Cow::Borrowed(_) => Cow::Borrowed(value),
        };
    }
    if is_header_flag(name) {
        return Cow::Owned(redact_header_value(value));
    }
    if ENV_VAR_OPTION_NAMES.contains(&name) {
        return redact_env_value(value, allow_env);
    }
    redact_url_creds(value)
}

/// For `KEY=VALUE` env-passthrough values: redact VALUE unless KEY is on the
/// allowlist, or the value is a known safe literal, or KEY is a known git-URL
/// var (in which case we just strip URL creds).
fn redact_env_value<'a>(value: &'a str, allow_env: &[&str]) -> Cow<'a, str> {
    let Some(eq) = value.find('=') else {
        // No KEY=VALUE shape - just strip URL creds from the whole thing.
        return redact_url_creds(value);
    };
    let key = &value[..eq];
    let val = &value[eq + 1..];

    if SAFE_ENV_VALUES.contains(&val) {
        return Cow::Borrowed(value);
    }
    if is_allowed_env(key, allow_env) {
        // Allowlisted - keep the value, but still scrub URL creds from it.
        return match redact_url_creds(val) {
            Cow::Owned(v) => Cow::Owned(format!("{}={}", key, v)),
            Cow::Borrowed(_) => Cow::Borrowed(value),
        };
    }
    if KNOWN_GIT_REPO_URL_KEYS.contains(&key) {
        return match redact_url_creds(val) {
            Cow::Owned(v) => Cow::Owned(format!("{}={}", key, v)),
            Cow::Borrowed(_) => Cow::Borrowed(value),
        };
    }
    Cow::Owned(format!("{}={}", key, REDACTED))
}

/// Redact a request-header flag value, keeping the header name and hiding only
/// the value. Bazel accepts both `Name=Value` and `Name: Value` forms, so we
/// split on the first `=` or `:` (whichever comes first) and replace the rest:
///   `X-Aspect=tok`            → `X-Aspect=<REDACTED>`
///   `Authorization: Bearer t` → `Authorization:<REDACTED>`
/// A value with no separator has nothing to keep and is fully redacted.
fn redact_header_value(value: &str) -> String {
    let sep = [value.find('='), value.find(':')]
        .into_iter()
        .flatten()
        .min();
    match sep {
        Some(i) => format!("{}{}{}", &value[..i], &value[i..=i], REDACTED),
        None => REDACTED.to_string(),
    }
}

/// Hide the credentials of every URL in `s`: its login,
/// `scheme://user:password@host/...` becoming `scheme://<REDACTED>@host/...`
/// (see [`login_end`] for where a login ends), and the value of each query
/// or fragment parameter named like a secret
/// ([`secret_query_value_spans`]), `?token=t&x=1` becoming
/// `?token=<REDACTED>&x=1`. No-op when no URL in it has either.
pub fn redact_url_creds(s: &str) -> Cow<'_, str> {
    let mut hidden: Vec<std::ops::Range<usize>> = vec![];
    let mut search = 0;
    while let Some(found) = s[search..].find("://") {
        let start = search + found + 3;
        let end = s[start..]
            .find(char::is_whitespace)
            .map_or(s.len(), |i| start + i);
        search = start;
        if let Some(at) = login_end(&s[start..end]) {
            hidden.push(start..start + at);
            // A `://` within a login is none of its own.
            search = start + at;
        }
        hidden.extend(
            secret_query_value_spans(&s[start..end])
                .into_iter()
                .map(|r| start + r.start..start + r.end),
        );
    }
    if hidden.is_empty() {
        return Cow::Borrowed(s);
    }
    // A URL in a parameter's value is read again on its own: its spans
    // repeat those of the URL around it.
    hidden.sort_by_key(|r| r.start);
    let mut out = String::with_capacity(s.len());
    let mut copied = 0;
    for r in hidden {
        if r.start >= copied {
            out.push_str(&s[copied..r.start]);
            out.push_str(REDACTED);
        }
        copied = copied.max(r.end);
    }
    out.push_str(&s[copied..]);
    Cow::Owned(out)
}

/// Where in `url`, a URL's text after its `://`, the values of its query
/// and fragment parameters named like a secret are, in order: those from
/// its first `?` or `#` on, split at each `?`, `&`, `;` or `#` (a URL in a
/// parameter's value has its parameters read too), whose names, percent
/// decoded (`%74oken`), read as a secret's ([`secret_name`]: `token`,
/// `access_token`, `api_key`, `sessionid`) or a signature's (`sig`,
/// `X-Amz-Signature`), none empty. A login holds no `?` or `#` with a `=`
/// after it ([`login_end`]), so none is read as a parameter.
fn secret_query_value_spans(url: &str) -> Vec<std::ops::Range<usize>> {
    const SEPARATORS: [char; 4] = ['?', '&', ';', '#'];
    let Some(from) = url.find(['?', '#']) else {
        return vec![];
    };
    let mut spans = vec![];
    let mut at = from + 1;
    while at <= url.len() {
        let next = url[at..].find(SEPARATORS).map_or(url.len(), |i| at + i);
        if let Some((name, value)) = url[at..next].split_once('=') {
            let name = percent_decoded(name);
            let lower = name.to_lowercase();
            if !value.is_empty()
                && (secret_name(&name) || lower == "sig" || lower.contains("signature"))
            {
                spans.push(next - value.len()..next);
            }
        }
        at = next + 1;
    }
    spans
}

/// `s` with each `%XX` escape decoded, as a URL's query reads it; a byte
/// sequence that is no UTF-8 is replaced, an escape that is no hex pair
/// kept.
fn percent_decoded(s: &str) -> Cow<'_, str> {
    if !s.contains('%') {
        return Cow::Borrowed(s);
    }
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = |b: u8| (b as char).to_digit(16);
        if bytes[i] == b'%'
            && let (Some(hi), Some(lo)) = (
                bytes.get(i + 1).and_then(|&b| hex(b)),
                bytes.get(i + 2).and_then(|&b| hex(b)),
            )
        {
            out.push((hi * 16 + lo) as u8);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    Cow::Owned(String::from_utf8_lossy(&out).into_owned())
}

/// Where the login of the URL whose text after `://` is `url` ends: the
/// offset of its closing `@`, or None for a URL with none.
///
/// The login is up to the last `@` before the first `/`, `?` or `#`, so a
/// raw `@` in a password is part of it. With no `@` there, a later one still
/// closes a login when what comes before it reads as `user:password` with a
/// raw `/`, `?` or `#` in the password: a `:` before the first of those, not
/// starting a port (`host:8080/path@x` is a path), and no `=` or `&` (a
/// query's `?user=me@corp.com`; a bracketed IPv6 host, `[::1]:8080`, is
/// none); then the last `@` before the next `/`, `?` or `#` closes it.
pub fn login_end(url: &str) -> Option<usize> {
    let breaks = ['/', '?', '#'];
    let authority = url.find(breaks).unwrap_or(url.len());
    if let Some(at) = url[..authority].rfind('@') {
        return Some(at);
    }
    // A bracketed IPv6 host (`[::1]:8080`) has no login before it.
    if url.starts_with('[') {
        return None;
    }
    let colon = url[..authority].find(':')?;
    let port = &url[colon + 1..authority];
    if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let first = authority + url[authority..].find('@')?;
    if url[..first].contains(['=', '&']) {
        return None;
    }
    let next = url[first + 1..]
        .find(breaks)
        .map_or(url.len(), |i| first + 1 + i);
    url[..next].rfind('@')
}

/// Where in `hay` a secret is, as sorted byte ranges that do not overlap
/// (overlapping and nested matches merged into one, so no part of a longer
/// secret survives a shorter one inside it). A [`REDACTED`] already there
/// is no text a secret can be found in (a secret `DACT` would split it),
/// so redacting again changes nothing. Ranges in text fall on character
/// boundaries, as each secret is text too.
pub fn redaction_ranges(hay: &[u8], secrets: &[String]) -> Vec<std::ops::Range<usize>> {
    use memchr::memmem;
    let marked: Vec<std::ops::Range<usize>> = memmem::find_iter(hay, REDACTED.as_bytes())
        .map(|i| i..i + REDACTED.len())
        .collect();
    let mut found: Vec<std::ops::Range<usize>> = secrets
        .iter()
        .filter(|s| !s.is_empty())
        .flat_map(|s| memmem::find_iter(hay, s.as_bytes()).map(move |i| i..i + s.len()))
        .filter(|r| !marked.iter().any(|m| r.start < m.end && m.start < r.end))
        .collect();
    found.sort_by_key(|r| r.start);
    let mut merged: Vec<std::ops::Range<usize>> = vec![];
    for range in found {
        match merged.last_mut() {
            Some(last) if range.start <= last.end => last.end = last.end.max(range.end),
            _ => merged.push(range),
        }
    }
    merged
}

/// `hay` with each of [`redaction_ranges`] replaced by [`REDACTED`]; None
/// where there is none.
fn redact_bytes(hay: &[u8], secrets: &[String]) -> Option<Vec<u8>> {
    let ranges = redaction_ranges(hay, secrets);
    if ranges.is_empty() {
        return None;
    }
    let mut out = Vec::with_capacity(hay.len());
    let mut from = 0;
    for r in ranges {
        out.extend_from_slice(&hay[from..r.start]);
        out.extend_from_slice(REDACTED.as_bytes());
        from = r.end;
    }
    out.extend_from_slice(&hay[from..]);
    Some(out)
}

/// The secrets a copy of a stream is scrubbed of ([`scrub_encoded`]), each
/// with its byte search built once, for the copy's every event.
pub struct Scrubber {
    secrets: Vec<String>,
    finders: Vec<memchr::memmem::Finder<'static>>,
}

impl Scrubber {
    /// A scrubber of `secrets`, those that are not empty.
    pub fn new(secrets: Vec<String>) -> Self {
        let secrets: Vec<String> = secrets.into_iter().filter(|s| !s.is_empty()).collect();
        let finders = secrets
            .iter()
            .map(|s| memchr::memmem::Finder::new(s.as_bytes()).into_owned())
            .collect();
        Self { secrets, finders }
    }

    /// Whether any secret is in `bytes`.
    fn holds(&self, bytes: &[u8]) -> bool {
        self.finders.iter().any(|f| f.find(bytes).is_some())
    }

    /// Whether any secret is in `bytes` outside a [`REDACTED`] already
    /// there, so a secret that is part of the marker (`DACT`) does not
    /// count as left in what was just redacted.
    fn left_in(&self, bytes: &[u8]) -> bool {
        self.holds(bytes) && !redaction_ranges(bytes, &self.secrets).is_empty()
    }

    /// Whether there is nothing to scrub.
    pub fn is_empty(&self) -> bool {
        self.secrets.is_empty()
    }
}

/// What a copy of the stream does with one event ([`scrub_encoded`]).
#[derive(Debug, PartialEq)]
pub enum Scrubbed {
    /// It holds no secret: written as it came.
    Kept,
    /// It held one: written so, without.
    Rewritten(Vec<u8>),
    /// It holds one no rewrite removes (it does not decode, or a field the
    /// descriptors do not know holds it even without the unknown fields):
    /// left out of the copy, which never has it.
    Dropped,
}

/// `encoded`, one build event's bytes, scrubbed of `scrubber`'s secrets: the
/// values a run must show nowhere (a typed variable's, a secret flag's, and
/// those a shown command line hides as secrets whatever holds them,
/// [`values_to_scrub`]) wherever in the event they are, for a copy of the
/// stream a screen shows (the task history's), after
/// [`redact_event_shown`]. Found by its bytes first, so an event
/// without one costs a scan alone; one with is decoded by its descriptors
/// and every string and bytes field replaced, a map's keys too, however
/// deep ([`redaction_ranges`]: a secret inside another redacts the whole).
/// Fails closed: an event still holding one once rewritten (outside a
/// [`REDACTED`]) is rewritten again without its unknown fields, and one
/// that still does, or does not decode, is dropped.
pub fn scrub_encoded(encoded: &[u8], scrubber: &Scrubber) -> Scrubbed {
    use prost::Message as _;
    use prost_reflect::{DynamicMessage, MapKey, Value};
    if scrubber.is_empty() || !scrubber.holds(encoded) {
        return Scrubbed::Kept;
    }
    let secrets = &scrubber.secrets;
    fn text(s: &str, secrets: &[String]) -> String {
        match redact_bytes(s.as_bytes(), secrets) {
            Some(b) => String::from_utf8(b)
                .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned()),
            None => s.to_owned(),
        }
    }
    fn walk(value: &mut Value, secrets: &[String]) {
        match value {
            Value::String(s) => *s = text(s, secrets),
            Value::Bytes(b) => {
                if let Some(out) = redact_bytes(b, secrets) {
                    *b = prost::bytes::Bytes::from(out);
                }
            }
            Value::List(items) => items.iter_mut().for_each(|v| walk(v, secrets)),
            Value::Map(map) => {
                let entries: Vec<(MapKey, Value)> = map.drain().collect();
                for (key, mut v) in entries {
                    walk(&mut v, secrets);
                    let key = match key {
                        MapKey::String(k) => MapKey::String(text(&k, secrets)),
                        other => other,
                    };
                    map.insert(key, v);
                }
            }
            Value::Message(m) => message(m, secrets),
            _ => {}
        }
    }
    fn message(m: &mut DynamicMessage, secrets: &[String]) {
        for (_, v) in m.fields_mut() {
            walk(v, secrets);
        }
    }
    /// `m` without the fields its descriptors do not know, at every level.
    fn known_only(m: &mut DynamicMessage) {
        m.take_unknown_fields().for_each(drop);
        for (_, v) in m.fields_mut() {
            strip(v);
        }
    }
    fn strip(value: &mut Value) {
        match value {
            Value::Message(m) => known_only(m),
            Value::List(items) => items.iter_mut().for_each(strip),
            Value::Map(map) => map.values_mut().for_each(strip),
            _ => {}
        }
    }
    let Some(descriptor) = super::stored::BUILD_EVENT.clone().ok() else {
        return Scrubbed::Dropped;
    };
    let Ok(mut event) = DynamicMessage::decode(descriptor, encoded) else {
        return Scrubbed::Dropped;
    };
    message(&mut event, secrets);
    let out = event.encode_to_vec();
    if !scrubber.left_in(&out) {
        return Scrubbed::Rewritten(out);
    }
    known_only(&mut event);
    let out = event.encode_to_vec();
    if scrubber.left_in(&out) {
        Scrubbed::Dropped
    } else {
        Scrubbed::Rewritten(out)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use axl_proto::build_event_stream::{
        BuildEvent as ProtoBuildEvent, BuildMetadata as ProtoBuildMetadata,
        BuildStarted as ProtoBuildStarted, UnstructuredCommandLine as ProtoUnstructured,
    };
    use prost::Message;

    /// An event holding a secret is scrubbed of it in every string, a
    /// map's keys among them; one without is left alone, found so by its
    /// bytes.
    #[test]
    fn scrub_encoded_replaces_a_secret_everywhere_and_skips_an_event_without() {
        let scrubber = Scrubber::new(vec!["s3cr3tVal".to_string()]);
        let rewritten = |bytes: Vec<u8>| match scrub_encoded(&bytes, &scrubber) {
            Scrubbed::Rewritten(out) => ProtoBuildEvent::decode(out.as_slice()).expect("decodes"),
            other => panic!("{other:?}"),
        };
        let event = ProtoBuildEvent {
            payload: Some(Payload::UnstructuredCommandLine(ProtoUnstructured {
                args: vec!["build".into(), "--define=foo=s3cr3tVal".into()],
            })),
            ..Default::default()
        };
        let Some(Payload::UnstructuredCommandLine(cl)) = rewritten(event.encode_to_vec()).payload
        else {
            panic!("no command line");
        };
        assert_eq!(cl.args, ["build", "--define=foo=<REDACTED>"]);
        let mut metadata = ProtoBuildMetadata::default();
        metadata
            .metadata
            .insert("s3cr3tVal".into(), "x s3cr3tVal".into());
        let event = ProtoBuildEvent {
            payload: Some(Payload::BuildMetadata(metadata)),
            ..Default::default()
        };
        let Some(Payload::BuildMetadata(bm)) = rewritten(event.encode_to_vec()).payload else {
            panic!("no metadata");
        };
        assert_eq!(
            bm.metadata.get("<REDACTED>").map(String::as_str),
            Some("x <REDACTED>")
        );
        let plain = ProtoBuildEvent {
            payload: Some(Payload::Started(ProtoBuildStarted::default())),
            ..Default::default()
        };
        assert_eq!(
            scrub_encoded(&plain.encode_to_vec(), &scrubber),
            Scrubbed::Kept
        );
        assert_eq!(
            scrub_encoded(&plain.encode_to_vec(), &Scrubber::new(vec![])),
            Scrubbed::Kept
        );
    }

    /// A secret inside another (`s3cr3t` in `xs3cr3ty`) redacts the whole
    /// match, no part of the longer one left; text already redacted stays
    /// whole.
    #[test]
    fn nested_secrets_leave_no_part_behind() {
        let secrets = vec!["s3cr3t".to_string(), "xs3cr3ty".to_string()];
        assert_eq!(
            redact_bytes(b"a xs3cr3ty b", &secrets).as_deref(),
            Some(&b"a <REDACTED> b"[..])
        );
        assert!(redaction_ranges(b"<REDACTED>", &["DACT".to_string()]).is_empty());
        let scrubber = Scrubber::new(secrets);
        let event = ProtoBuildEvent {
            payload: Some(Payload::UnstructuredCommandLine(ProtoUnstructured {
                args: vec!["--define=x=xs3cr3ty".into()],
            })),
            ..Default::default()
        };
        let Scrubbed::Rewritten(out) = scrub_encoded(&event.encode_to_vec(), &scrubber) else {
            panic!("not rewritten");
        };
        assert!(!String::from_utf8_lossy(&out).contains("3ty"));
        // A secret that is part of the marker is no secret left in it.
        let marker = Scrubber::new(vec!["DACT".to_string()]);
        let event = ProtoBuildEvent {
            payload: Some(Payload::UnstructuredCommandLine(ProtoUnstructured {
                args: vec!["--x=<REDACTED>".into(), "--y=aDACTb".into()],
            })),
            ..Default::default()
        };
        let Scrubbed::Rewritten(out) = scrub_encoded(&event.encode_to_vec(), &marker) else {
            panic!("not rewritten");
        };
        let Some(Payload::UnstructuredCommandLine(cl)) = ProtoBuildEvent::decode(out.as_slice())
            .expect("decodes")
            .payload
        else {
            panic!("no command line");
        };
        assert_eq!(cl.args, ["--x=<REDACTED>", "--y=a<REDACTED>b"]);
    }

    /// A secret in a field the descriptors do not know is rid of with the
    /// unknown fields; bytes that do not decode are dropped, never written.
    #[test]
    fn scrub_encoded_fails_closed() {
        let scrubber = Scrubber::new(vec!["s3cr3tVal".to_string()]);
        let mut bytes = ProtoBuildEvent {
            payload: Some(Payload::Started(ProtoBuildStarted::default())),
            ..Default::default()
        }
        .encode_to_vec();
        // Field 999, length-delimited, holding the secret.
        prost::encoding::encode_key(999, prost::encoding::WireType::LengthDelimited, &mut bytes);
        prost::encoding::encode_varint(9, &mut bytes);
        bytes.extend_from_slice(b"s3cr3tVal");
        match scrub_encoded(&bytes, &scrubber) {
            Scrubbed::Rewritten(out) => {
                assert!(!String::from_utf8_lossy(&out).contains("s3cr3tVal"));
                ProtoBuildEvent::decode(out.as_slice()).expect("decodes");
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(
            scrub_encoded(b"\xff\xff\xff s3cr3tVal", &scrubber),
            Scrubbed::Dropped
        );
    }

    /// The CLI restates rc entries as `--default_override=N:section=<option>`,
    /// so a secret set in an rc file reaches the command line inside one. The
    /// wrapped option is redacted by the same rules as a literal one.
    #[test]
    fn a_default_override_payload_is_redacted_like_a_literal_flag() {
        assert_eq!(
            redact_flag(
                "--default_override=0:build=--remote_header=Authorization: Bearer abc",
                &[]
            ),
            "--default_override=0:build=--remote_header=Authorization:<REDACTED>"
        );
        assert_eq!(
            redact_flag(
                "--default_override=0:common=--action_env=API_TOKEN=xyz",
                &[]
            ),
            "--default_override=0:common=--action_env=API_TOKEN=<REDACTED>"
        );
        assert_eq!(
            redact_flag("--default_override=0:build=--jobs=4", &[]),
            "--default_override=0:build=--jobs=4"
        );
    }

    /// BEP's structured command line splits the same token into a name and a
    /// value; the value carries the wrapped option.
    #[test]
    fn a_structured_default_override_value_is_redacted() {
        assert_eq!(
            redact_option_value(
                "default_override",
                "0:build=--remote_header=Authorization: Bearer abc",
                &[]
            ),
            "0:build=--remote_header=Authorization:<REDACTED>"
        );
        assert_eq!(
            redact_option_value("default_override", "0:build=--jobs=4", &[]),
            "0:build=--jobs=4"
        );
    }

    /// An ALLOW_ENV pattern set in an rc file arrives wrapped the same way and
    /// still widens the allowlist.
    #[test]
    fn allow_env_is_read_out_of_a_default_override() {
        assert_eq!(
            collect_allow_env(["--default_override=0:build=--build_metadata=ALLOW_ENV=DEPLOY_ENV"]),
            vec!["DEPLOY_ENV".to_string()]
        );
    }

    #[test]
    fn event_roundtrip_unstructured_command_line_redacts_and_reencodes() {
        let mut ev = ProtoBuildEvent {
            payload: Some(Payload::UnstructuredCommandLine(ProtoUnstructured {
                args: vec![
                    "--remote_header=Authorization: Bearer abc".to_string(),
                    "--config=ci".to_string(),
                    "--bes_backend=grpcs://alice:swordfish@bes.example.com:443".to_string(),
                ],
            })),
            ..Default::default()
        };
        let modified = redact_event(&mut ev);
        assert!(modified);
        // Re-encode + decode the redacted event; assert the decoded form matches.
        let mut buf = Vec::new();
        ev.encode(&mut buf).unwrap();
        let decoded = ProtoBuildEvent::decode(&buf[..]).unwrap();
        let Some(Payload::UnstructuredCommandLine(ucl)) = decoded.payload else {
            panic!("unexpected payload");
        };
        assert_eq!(
            ucl.args,
            vec![
                "--remote_header=Authorization:<REDACTED>".to_string(),
                "--config=ci".to_string(),
                "--bes_backend=grpcs://<REDACTED>@bes.example.com:443".to_string(),
            ]
        );
    }

    #[test]
    fn event_build_metadata_strips_url_creds_only_on_known_git_keys() {
        let mut bm_map = std::collections::HashMap::new();
        bm_map.insert("COMMIT_SHA".to_string(), "abc123".to_string());
        bm_map.insert(
            "REPO_URL".to_string(),
            "https://ci:token@github.com/acme/repo".to_string(),
        );
        // Non-git-URL key with a value that looks URL-ish - should be left
        // alone so we don't mangle unrelated metadata.
        bm_map.insert(
            "WEIRD_KEY".to_string(),
            "not-really://a:b@url.example/path".to_string(),
        );
        let mut ev = ProtoBuildEvent {
            payload: Some(Payload::BuildMetadata(ProtoBuildMetadata {
                metadata: bm_map,
            })),
            ..Default::default()
        };
        let modified = redact_event(&mut ev);
        assert!(modified);
        let Some(Payload::BuildMetadata(bm)) = &ev.payload else {
            panic!("unexpected payload");
        };
        // COMMIT_SHA preserved verbatim.
        assert_eq!(bm.metadata.get("COMMIT_SHA").unwrap(), "abc123");
        // REPO_URL has user:pass stripped (known git-URL key).
        assert_eq!(
            bm.metadata.get("REPO_URL").unwrap(),
            "https://<REDACTED>@github.com/acme/repo"
        );
        // Unknown key left alone.
        assert_eq!(
            bm.metadata.get("WEIRD_KEY").unwrap(),
            "not-really://a:b@url.example/path"
        );
    }

    #[test]
    fn event_build_metadata_redacts_explicit_command_line() {
        // A CI runner stashes the original command line as JSON in metadata.
        // Secrets nested inside need to be redacted just like they are in the
        // top-level command-line events.
        let json = r#"["--config=ci","--remote_header=Authorization: Bearer sekrit","--action_env=API_TOKEN=xyz","--action_env=GITHUB_SHA=abc"]"#;
        let mut bm_map = std::collections::HashMap::new();
        bm_map.insert(EXPLICIT_COMMAND_LINE_KEY.to_string(), json.to_string());
        let mut ev = ProtoBuildEvent {
            payload: Some(Payload::BuildMetadata(ProtoBuildMetadata {
                metadata: bm_map,
            })),
            ..Default::default()
        };
        let modified = redact_event(&mut ev);
        assert!(modified);
        let Some(Payload::BuildMetadata(bm)) = &ev.payload else {
            panic!("unexpected payload");
        };
        let redacted: Vec<String> =
            serde_json::from_str(bm.metadata.get(EXPLICIT_COMMAND_LINE_KEY).unwrap()).unwrap();
        assert_eq!(
            redacted,
            vec![
                "--config=ci".to_string(),
                "--remote_header=Authorization:<REDACTED>".to_string(),
                "--action_env=API_TOKEN=<REDACTED>".to_string(),
                "--action_env=GITHUB_SHA=abc".to_string(), // allowlisted
            ]
        );
    }

    #[test]
    fn event_build_metadata_explicit_command_line_honors_user_allow_env() {
        // ALLOW_ENV embedded in the explicit command line itself should be
        // extracted and applied to that same list.
        let json = r#"["--build_metadata=ALLOW_ENV=DEPLOY_ENV","--action_env=DEPLOY_ENV=prod","--action_env=OTHER=secret"]"#;
        let mut bm_map = std::collections::HashMap::new();
        bm_map.insert(EXPLICIT_COMMAND_LINE_KEY.to_string(), json.to_string());
        let mut ev = ProtoBuildEvent {
            payload: Some(Payload::BuildMetadata(ProtoBuildMetadata {
                metadata: bm_map,
            })),
            ..Default::default()
        };
        redact_event(&mut ev);
        let Some(Payload::BuildMetadata(bm)) = &ev.payload else {
            panic!("unexpected payload");
        };
        let redacted: Vec<String> =
            serde_json::from_str(bm.metadata.get(EXPLICIT_COMMAND_LINE_KEY).unwrap()).unwrap();
        assert_eq!(redacted[1], "--action_env=DEPLOY_ENV=prod");
        assert_eq!(redacted[2], "--action_env=OTHER=<REDACTED>");
    }

    #[test]
    fn event_started_clears_options_description() {
        // options_description contains a quoted-value flag - we don't even try
        // to tokenize, we just clear. The structured command-line events carry
        // the same info in redacted form.
        let mut ev = ProtoBuildEvent {
            payload: Some(Payload::Started(ProtoBuildStarted {
                options_description: "--remote_header='Authorization: Bearer s3kret' --config=ci"
                    .to_string(),
                ..Default::default()
            })),
            ..Default::default()
        };
        let modified = redact_event(&mut ev);
        assert!(modified);
        let Some(Payload::Started(bs)) = &ev.payload else {
            panic!("unexpected payload");
        };
        assert_eq!(bs.options_description, "");
    }

    #[test]
    fn event_started_empty_options_description_is_not_modified() {
        let mut ev = ProtoBuildEvent {
            payload: Some(Payload::Started(ProtoBuildStarted::default())),
            ..Default::default()
        };
        assert!(!redact_event(&mut ev));
    }

    #[test]
    fn event_without_sensitive_payload_is_not_modified() {
        let mut ev = ProtoBuildEvent::default();
        assert!(!redact_event(&mut ev));
    }

    #[test]
    fn strips_url_creds_with_user_and_password() {
        assert_eq!(
            redact_url_creds("grpcs://alice:swordfish@bes.example.com:443"),
            "grpcs://<REDACTED>@bes.example.com:443"
        );
    }

    #[test]
    fn strips_url_creds_user_only() {
        assert_eq!(
            redact_url_creds("https://token@github.com/acme/repo.git"),
            "https://<REDACTED>@github.com/acme/repo.git"
        );
    }

    #[test]
    fn leaves_url_without_creds_untouched() {
        let s = "grpcs://bes.example.com:443";
        assert!(matches!(redact_url_creds(s), Cow::Borrowed(_)));
        assert_eq!(redact_url_creds(s), s);
    }

    #[test]
    fn leaves_non_url_strings_untouched() {
        let s = "hello world";
        assert!(matches!(redact_url_creds(s), Cow::Borrowed(_)));
    }

    fn default_allow() -> Vec<&'static str> {
        DEFAULT_ALLOW_ENV.to_vec()
    }

    #[test]
    fn redacts_header_flag_keeping_name() {
        // `Name: Value` form - split on the colon, keep the header name.
        assert_eq!(
            redact_flag(
                "--remote_header=Authorization: Bearer abc",
                &default_allow()
            ),
            "--remote_header=Authorization:<REDACTED>"
        );
        // `Name=Value` form - split on the equals.
        assert_eq!(
            redact_flag("--bes_header=X-Aspect=tok123", &default_allow()),
            "--bes_header=X-Aspect=<REDACTED>"
        );
        // No separator - nothing to keep, redact whole value.
        assert_eq!(
            redact_flag("--remote_header=opaque", &default_allow()),
            "--remote_header=<REDACTED>"
        );
    }

    #[test]
    fn redacts_env_passthrough_unknown_key() {
        assert_eq!(
            redact_flag("--client_env=GITHUB_TOKEN=ghp_deadbeef", &default_allow()),
            "--client_env=GITHUB_TOKEN=<REDACTED>"
        );
    }

    #[test]
    fn allows_env_passthrough_known_safe() {
        // CI=true is safe literal
        let s = "--action_env=CI=true";
        assert_eq!(redact_flag(s, &default_allow()), s);
    }

    #[test]
    fn allows_env_passthrough_allowlisted_key() {
        let s = "--action_env=GITHUB_SHA=abc123def";
        assert_eq!(redact_flag(s, &default_allow()), s);
    }

    #[test]
    fn strips_url_creds_in_env_passthrough_repo_url() {
        assert_eq!(
            redact_flag(
                "--repo_env=GIT_URL=https://user:token@github.com/acme/repo",
                &default_allow()
            ),
            "--repo_env=GIT_URL=https://<REDACTED>@github.com/acme/repo"
        );
    }

    #[test]
    fn strips_url_creds_in_generic_flag() {
        assert_eq!(
            redact_flag(
                "--bes_backend=grpcs://alice:swordfish@bes.example.com:443",
                &default_allow()
            ),
            "--bes_backend=grpcs://<REDACTED>@bes.example.com:443"
        );
    }

    #[test]
    fn leaves_benign_flag_untouched() {
        let s = "--config=ci";
        assert!(matches!(redact_flag(s, &default_allow()), Cow::Borrowed(_)));
    }

    #[test]
    fn leaves_positional_target_untouched() {
        let s = "//foo:bar";
        assert!(matches!(redact_flag(s, &default_allow()), Cow::Borrowed(_)));
    }

    // --- User-configurable ALLOW_ENV ---------------------------------------

    #[test]
    fn glob_match_basics() {
        assert!(glob_match("GITHUB_*", "GITHUB_SHA"));
        assert!(glob_match("GITHUB_*", "github_actor")); // case-insensitive
        assert!(glob_match("*_TOKEN", "MY_TOKEN"));
        assert!(glob_match("A?C", "abc"));
        assert!(!glob_match("GITHUB_*", "CIRCLE_SHA"));
        assert!(glob_match("*", "anything"));
    }

    #[test]
    fn parse_allow_env_flag_extracts_patterns() {
        assert_eq!(
            parse_allow_env_flag("--build_metadata=ALLOW_ENV=MY_VAR,OTHER_*"),
            Some(vec!["MY_VAR".to_string(), "OTHER_*".to_string()])
        );
        assert_eq!(
            parse_allow_env_flag("--build_metadata=COMMIT_SHA=abc"),
            None
        );
        assert_eq!(parse_allow_env_flag("--config=ci"), None);
    }

    #[test]
    fn user_allow_env_keeps_custom_var_visible() {
        // Without user override, DEPLOY_ENV would be redacted.
        let baseline = redact_flag("--action_env=DEPLOY_ENV=staging", &default_allow());
        assert_eq!(baseline, "--action_env=DEPLOY_ENV=<REDACTED>");

        // Event is self-describing - we redact using the ALLOW_ENV from the
        // same event. Simulate what redact_event does with UnstructuredCommandLine.
        let mut args = vec![
            "--build_metadata=ALLOW_ENV=DEPLOY_ENV,MY_*".to_string(),
            "--action_env=DEPLOY_ENV=staging".to_string(),
            "--action_env=MY_REGION=us-west-2".to_string(),
            "--action_env=SECRET_TOKEN=sk_abc".to_string(),
        ];
        let user_patterns = collect_allow_env(args.iter().map(|s| s.as_str()));
        assert_eq!(user_patterns, vec!["DEPLOY_ENV", "MY_*"]);
        let allow_env = effective_allow_env(&user_patterns);
        let modified = redact_string_vec(&mut args, &allow_env);
        assert!(modified);
        assert_eq!(args[1], "--action_env=DEPLOY_ENV=staging"); // kept
        assert_eq!(args[2], "--action_env=MY_REGION=us-west-2"); // kept via glob
        assert_eq!(args[3], "--action_env=SECRET_TOKEN=<REDACTED>"); // redacted
    }

    #[test]
    fn multiple_allow_env_flags_accumulate() {
        let args = vec![
            "--build_metadata=ALLOW_ENV=A,B",
            "--build_metadata=ALLOW_ENV=C",
        ];
        let patterns = collect_allow_env(args.iter().copied());
        assert_eq!(patterns, vec!["A", "B", "C"]);
    }

    #[test]
    fn event_honors_user_allow_env() {
        let mut ev = ProtoBuildEvent {
            payload: Some(Payload::UnstructuredCommandLine(ProtoUnstructured {
                args: vec![
                    "--build_metadata=ALLOW_ENV=DEPLOY_ENV".to_string(),
                    "--action_env=DEPLOY_ENV=prod".to_string(),
                    "--action_env=MY_SECRET=xyz".to_string(),
                ],
            })),
            ..Default::default()
        };
        let modified = redact_event(&mut ev);
        assert!(modified);
        let Some(Payload::UnstructuredCommandLine(ucl)) = &ev.payload else {
            panic!("unexpected payload");
        };
        assert_eq!(ucl.args[1], "--action_env=DEPLOY_ENV=prod"); // kept via user allowlist
        assert_eq!(ucl.args[2], "--action_env=MY_SECRET=<REDACTED>"); // redacted
    }

    #[test]
    fn redact_command_args_scrubs_and_honors_inline_allowlist() {
        let args = [
            "build",
            "--action_env=DB_PASSWORD=hunter2", // redacted (value hidden)
            "--action_env=USER=alice",          // kept (default allowlist)
            "--build_metadata=ALLOW_ENV=MY_*",  // extends allowlist from the args themselves
            "--action_env=MY_TOKEN=abc",        // kept (matches inline MY_*)
            "--remote_header=Authorization: Bearer t0ken", // value redacted, name kept
            "//foo:bar",
        ];
        let out = stream_args(&args);
        assert_eq!(
            out,
            vec![
                "build".to_string(),
                format!("--action_env=DB_PASSWORD={REDACTED}"),
                "--action_env=USER=alice".to_string(),
                "--build_metadata=ALLOW_ENV=MY_*".to_string(),
                "--action_env=MY_TOKEN=abc".to_string(),
                format!("--remote_header=Authorization:{REDACTED}"),
                "//foo:bar".to_string(),
            ]
        );
    }

    /// A header or env flag given as two arguments, as typed at a shell, and
    /// a flag carried in another's value.
    #[test]
    fn redact_command_args_takes_a_flag_and_its_value_as_two_args() {
        let args = [
            "--remote_header",
            "Authorization: Bearer t0ken",
            "--action_env",
            "DB_PASSWORD=hunter2",
            "--action_env",
            "USER=alice",
            "--bazel-flag=--remote_header=x-api-key=abc",
            "--bazel-flag=--action_env=TOKEN=abc",
            "--keep_going",
            "//foo:bar",
        ];
        assert_eq!(
            stream_args(&args),
            vec![
                "--remote_header".to_string(),
                format!("Authorization:{REDACTED}"),
                "--action_env".to_string(),
                format!("DB_PASSWORD={REDACTED}"),
                "--action_env".to_string(),
                "USER=alice".to_string(),
                format!("--bazel-flag=--remote_header=x-api-key={REDACTED}"),
                format!("--bazel-flag=--action_env=TOKEN={REDACTED}"),
                "--keep_going".to_string(),
                "//foo:bar".to_string(),
            ]
        );
        assert_eq!(
            stream_args(&["build", "--remote_header"]),
            vec!["build", "--remote_header"],
            "a flag at the end, its value missing"
        );
        assert_eq!(
            stream_args(&[
                "--default_override=0:build=--remote_header",
                "--default_override=0:build=Authorization: Bearer t0ken",
            ]),
            vec![
                "--default_override=0:build=--remote_header".to_string(),
                format!("--default_override=0:build=Authorization:{REDACTED}"),
            ],
            "rc entries as two arguments"
        );
    }

    /// [`redact_command_args`] with the allowlist the args give.
    fn stream_args(args: &[&str]) -> Vec<String> {
        let user_patterns = collect_allow_env(args.iter().copied());
        redact_command_args(args, &effective_allow_env(&user_patterns))
    }

    /// An allowlisted variable (`ALLOW_ENV=MY_*`) named like a secret is
    /// hidden all the same where the args are shown; another keeps its
    /// value.
    #[test]
    fn shown_args_hide_an_allowlisted_secret_named_variable() {
        let got = redact_shown_args([
            "--build_metadata=ALLOW_ENV=MY_*",
            "--action_env=MY_TOKEN=leak",
            "--action_env=MY_VAR=kept",
        ]);
        assert_eq!(got[1], format!("--action_env=MY_TOKEN={REDACTED}"));
        assert_eq!(got[2], "--action_env=MY_VAR=kept");
    }

    /// What a screen shows of the flags: the stream's rules, then a setting
    /// named like a secret hidden wherever a flag carries it, the next
    /// arg's value after a secret-named flag with none, and a `key=value`
    /// string read as such a setting.
    #[test]
    fn shown_args_hide_secret_named_settings() {
        let r = REDACTED;
        let args = [
            "--remote_header=Authorization=Bearer abc",
            "--action_env=TOKEN=zzz",
            "--action_env=USER=alice",
            "--remote_cache=grpcs://u:p@host",
            "--define=API_TOKEN=d1",
            "--test_arg=--password=t1",
            "--copt=-DKEY=c1",
            "--define=mode=fast",
            "--test_arg=--password",
            "--test_arg=hunter2",
            "--test_arg=--token x9",
            "--google_default_credentials",
            "//keep:me",
            "--test_arg=--token",
            "--copt=-Ikept",
            "--test_arg=after",
            "--client_secret=s3",
            "--default_override=0:build=--define=API_TOKEN=o1",
            "--run_env=DB_PASSWORD=e1",
            "STABLE_API_TOKEN=tok-123",
            "BUILD_USER=alice",
        ];
        let want = [
            format!("--remote_header=Authorization={r}"),
            format!("--action_env=TOKEN={r}"),
            "--action_env=USER=alice".into(),
            format!("--remote_cache=grpcs://{r}@host"),
            format!("--define=API_TOKEN={r}"),
            format!("--test_arg=--password={r}"),
            format!("--copt=-DKEY={r}"),
            "--define=mode=fast".into(),
            "--test_arg=--password".into(),
            format!("--test_arg={r}"),
            format!("--test_arg=--token {r}"),
            "--google_default_credentials".into(),
            "//keep:me".into(),
            "--test_arg=--token".into(),
            "--copt=-Ikept".into(),
            "--test_arg=after".into(),
            format!("--client_secret={r}"),
            format!("--default_override=0:build=--define=API_TOKEN={r}"),
            format!("--run_env=DB_PASSWORD={r}"),
            format!("STABLE_API_TOKEN={r}"),
            "BUILD_USER=alice".into(),
        ];
        assert_eq!(redact_shown_args(args), want);
    }

    /// The authority ends at the path, query or fragment: an `@` past it is
    /// no login.
    #[test]
    fn a_login_may_hold_raw_specials_and_every_url_is_checked() {
        let r = REDACTED;
        for (url, want) in [
            (
                "grpcs://alice:p@ssw0rd@bes.example.com",
                format!("grpcs://{r}@bes.example.com"),
            ),
            (
                "https://ci:pa/ss@github.com/x",
                format!("https://{r}@github.com/x"),
            ),
            ("https://u:p?ss@h", format!("https://{r}@h")),
            ("https://u:p#ss@h/x", format!("https://{r}@h/x")),
            ("https://h:8080/path@x", "https://h:8080/path@x".to_string()),
            ("https://h.example/a@b", "https://h.example/a@b".to_string()),
            (
                "http://[::1]:8080/~me@x",
                "http://[::1]:8080/~me@x".to_string(),
            ),
            ("https://host:abc/https://u:p@x", format!("https://{r}@x")),
            ("https://a:b://c@host", format!("https://{r}@host")),
            (
                "a=https://h.example b=https://u:pw@h2.example",
                format!("a=https://h.example b=https://{r}@h2.example"),
            ),
        ] {
            assert_eq!(redact_url_creds(url), want, "{url}");
        }
    }

    /// No text panics it, however its URLs nest: every string of up to five
    /// of the pieces a URL is parsed by, and the redaction changes only what
    /// it found a login in.
    #[test]
    fn no_text_panics_the_url_redaction() {
        let pieces = ["://", "@", ":", "/", "?", "#", "a", "1", "[", "]", " ", "é"];
        let mut texts = vec![String::new()];
        for _ in 0..5 {
            texts = texts
                .iter()
                .flat_map(|t| pieces.iter().map(move |p| format!("{t}{p}")))
                .collect();
            for t in &texts {
                let out = redact_url_creds(t);
                assert!(t.contains('@') || out == t.as_str(), "{t:?} -> {out:?}");
            }
        }
    }

    #[test]
    fn url_creds_are_only_in_the_authority() {
        assert_eq!(
            redact_url_creds("https://ci.example.com?user=me@corp.com"),
            "https://ci.example.com?user=me@corp.com"
        );
        assert_eq!(
            redact_url_creds("https://h.example#a@b"),
            "https://h.example#a@b"
        );
        assert_eq!(
            redact_url_creds("https://u:p@h.example?x=1"),
            format!("https://{REDACTED}@h.example?x=1")
        );
    }

    /// The closure seeds its allowlist from all flags it's told about, then
    /// redacts a part of them at a time (the shape `--announce-bazel-rc`
    /// needs), as a shown command line is: a secret-named setting hidden
    /// too, allowlisted or not, an rc entry's alike, and a value given as
    /// the next flag.
    #[test]
    fn redactor_redacts_a_part_at_a_time_with_the_whole_allowlist() {
        let redact = redactor(["--build_metadata=ALLOW_ENV=MY_*"]);
        let r = REDACTED;
        assert_eq!(
            redact(&[
                "--remote_header=Authorization: Bearer t",
                "--action_env=DB_PASSWORD=hunter2",
                "--action_env=MY_VAR=abc",
                "--action_env=MY_TOKEN=abc",
                "--define=API_TOKEN=abc",
                "--define=MODE=opt",
            ]),
            [
                format!("--remote_header=Authorization:{r}"),
                format!("--action_env=DB_PASSWORD={r}"),
                "--action_env=MY_VAR=abc".into(),
                format!("--action_env=MY_TOKEN={r}"),
                format!("--define=API_TOKEN={r}"),
                "--define=MODE=opt".into(),
            ]
        );
        assert_eq!(
            redact(&[
                "--remote_header",
                "Authorization: Bearer t",
                "--action_env",
                "SOMEVAR=x",
                "--test_arg",
                "--password",
                "--test_arg",
                "hunter2",
            ]),
            [
                "--remote_header".to_string(),
                format!("Authorization:{r}"),
                "--action_env".into(),
                format!("SOMEVAR={r}"),
                "--test_arg".into(),
                "--password".into(),
                "--test_arg".into(),
                r.into(),
            ],
            "values given as the next flag, as an rc file's line may"
        );
    }

    /// Each secret an rc file may hold is hidden in its
    /// `--default_override=0:<section>=` form exactly as the flag typed is,
    /// the prefix kept; settings that are no secret are kept, typed or not.
    #[test]
    fn shown_args_hide_an_rc_entry_as_the_flag_typed() {
        let r = REDACTED;
        let cases: [(&str, String); 10] = [
            ("--define=API_TOKEN=d1", format!("--define=API_TOKEN={r}")),
            (
                "--build_metadata=SECRET=m1",
                format!("--build_metadata=SECRET={r}"),
            ),
            ("--copt=-DPASSWORD=c1", format!("--copt=-DPASSWORD={r}")),
            ("--credential_helper=h1", format!("--credential_helper={r}")),
            (
                "--google_credentials=/tmp/g1.json",
                format!("--google_credentials={r}"),
            ),
            (
                "--bes_results_url=https://r.example/inv?token=u1&x=1",
                format!("--bes_results_url=https://r.example/inv?token={r}&x=1"),
            ),
            ("--jobs=4", "--jobs=4".into()),
            ("--define=MODE=opt", "--define=MODE=opt".into()),
            ("--copt=-O2", "--copt=-O2".into()),
            (
                "--bes_results_url=https://r.example/inv?x=1",
                "--bes_results_url=https://r.example/inv?x=1".into(),
            ),
        ];
        for section in ["build", "common", "test:ci"] {
            let prefix = format!("--default_override=0:{section}=");
            for (typed, want) in &cases {
                assert_eq!(&redact_shown_args([*typed])[0], want, "{typed}");
                let wrapped = format!("{prefix}{typed}");
                assert_eq!(
                    redact_shown_args([wrapped.as_str()])[0],
                    format!("{prefix}{want}"),
                    "{wrapped}"
                );
            }
        }
    }

    /// A secret-named flag with no value of its own hides the next one's,
    /// two rc entries as two typed flags.
    #[test]
    fn shown_args_hide_a_value_given_in_the_next_rc_entry() {
        let got = redact_shown_args([
            "--default_override=0:build=--test_arg=--password",
            "--default_override=0:build=--test_arg=hunter2",
            "--default_override=0:build=--test_arg=after",
        ]);
        assert_eq!(
            got,
            [
                "--default_override=0:build=--test_arg=--password".to_string(),
                format!("--default_override=0:build=--test_arg={REDACTED}"),
                "--default_override=0:build=--test_arg=after".to_string(),
            ]
        );
    }

    /// The stream keeps a secret-named setting for its backend, an rc
    /// entry's as a typed one's, but not a URL's query token.
    #[test]
    fn the_stream_hides_a_url_token_and_keeps_a_secret_named_setting() {
        let mut ev = ProtoBuildEvent {
            payload: Some(Payload::UnstructuredCommandLine(ProtoUnstructured {
                args: vec![
                    "--default_override=0:build=--define=API_TOKEN=d1".into(),
                    "--define=API_TOKEN=d2".into(),
                    "--default_override=0:build=--bes_results_url=https://r.example/i?token=u1"
                        .into(),
                    "--bes_results_url=https://r.example/i?token=u2".into(),
                ],
            })),
            ..Default::default()
        };
        assert!(redact_event(&mut ev));
        let Some(Payload::UnstructuredCommandLine(ucl)) = ev.payload else {
            panic!("payload");
        };
        assert_eq!(
            ucl.args,
            [
                "--default_override=0:build=--define=API_TOKEN=d1".to_string(),
                "--define=API_TOKEN=d2".to_string(),
                format!(
                    "--default_override=0:build=--bes_results_url=https://r.example/i?token={REDACTED}"
                ),
                format!("--bes_results_url=https://r.example/i?token={REDACTED}"),
            ]
        );
    }

    /// What a shown command line hides, value by value, for a copy scrubbed
    /// by value: a header's value, a URL's credentials, a secret-named
    /// setting's value, each 8 characters or more; not an env var's hidden
    /// only for being off the allowlist, nor anything it keeps.
    #[test]
    fn values_to_scrub_are_the_secrets_a_shown_command_line_hides() {
        let got = values_to_scrub([
            "--default_override=0:build=--define=API_TOKEN=rcToken1",
            "--build_metadata=SECRET=metaVal2",
            "--remote_header=Authorization: Bearer hdrVal33",
            "--bes_results_url=https://u:Pwd4Pwd4@r.example/i?token=urlVal05&x=1&key=urlVal06",
            "--define=USE_AUTH=true",
            "--define=SESSION_TIMEOUT=3600",
            "--action_env=CC_NAME=pkgalpha",
            "--repo_env=CC=clang",
            "--action_env=HOME=/home/runner",
            "--define=MODE=optimized",
            "--jobs=4",
            "--define=API_TOKEN=rcToken1",
            "--test_arg=--password",
            "--test_arg=pairVal7",
        ]);
        assert_eq!(
            got,
            [
                "rcToken1", "metaVal2", "hdrVal33", "Pwd4Pwd4", "urlVal05", "urlVal06", "pairVal7"
            ]
        );
    }

    /// The copy of the stream a screen shows is redacted by structure, as
    /// a shown command line is, in every command line, option list,
    /// metadata entry and status item; an event with nothing more to hide,
    /// or of another kind, is left as the stream has it.
    #[test]
    fn an_event_is_redacted_as_shown_by_structure() {
        use axl_proto::build_event_stream::{OptionsParsed, WorkspaceStatus, workspace_status};
        use axl_proto::command_line::{
            ChunkList, CommandLineSection, OptionList, command_line_section,
        };
        let r = REDACTED;
        let event = |payload| ProtoBuildEvent {
            payload: Some(payload),
            ..Default::default()
        };
        let shown = |payload| redact_event_shown(&event(payload)).and_then(|e| e.payload);

        let Some(Payload::UnstructuredCommandLine(ucl)) =
            shown(Payload::UnstructuredCommandLine(ProtoUnstructured {
                args: vec![
                    "--default_override=0:build=--define=API_TOKEN=t1".into(),
                    "--action_env=CC_NAME=pkgalpha".into(),
                    "//pkgalpha:x".into(),
                ],
            }))
        else {
            panic!("an unstructured command line");
        };
        assert_eq!(
            ucl.args,
            [
                format!("--default_override=0:build=--define=API_TOKEN={r}"),
                format!("--action_env=CC_NAME={r}"),
                "//pkgalpha:x".into(),
            ]
        );

        let Some(Payload::StructuredCommandLine(cl)) =
            shown(Payload::StructuredCommandLine(CommandLine {
                sections: vec![
                    CommandLineSection {
                        section_type: Some(command_line_section::SectionType::ChunkList(
                            ChunkList {
                                chunk: vec!["bazel".into(), "--define=API_TOKEN=t2".into()],
                            },
                        )),
                        ..Default::default()
                    },
                    CommandLineSection {
                        section_type: Some(command_line_section::SectionType::OptionList(
                            OptionList {
                                option: vec![CmdOption {
                                    combined_form:
                                        "--default_override=0:build=--copt=-DPASSWORD=t3".into(),
                                    option_name: "default_override".into(),
                                    option_value: "0:build=--copt=-DPASSWORD=t3".into(),
                                    ..Default::default()
                                }],
                            },
                        )),
                        ..Default::default()
                    },
                ],
                ..Default::default()
            }))
        else {
            panic!("a structured command line");
        };
        let Some(SectionType::ChunkList(chunks)) = &cl.sections[0].section_type else {
            panic!("chunks");
        };
        assert_eq!(chunks.chunk[1], format!("--define=API_TOKEN={r}"));
        let Some(SectionType::OptionList(list)) = &cl.sections[1].section_type else {
            panic!("options");
        };
        assert_eq!(
            list.option[0].combined_form,
            format!("--default_override=0:build=--copt=-DPASSWORD={r}")
        );
        assert_eq!(
            list.option[0].option_value,
            format!("0:build=--copt=-DPASSWORD={r}")
        );

        let Some(Payload::OptionsParsed(op)) = shown(Payload::OptionsParsed(OptionsParsed {
            cmd_line: vec![
                "--test_arg".into(),
                "--password".into(),
                "--test_arg".into(),
                "t4".into(),
            ],
            explicit_cmd_line: vec!["--google_credentials=/k/t5.json".into()],
            ..Default::default()
        })) else {
            panic!("options parsed");
        };
        assert_eq!(op.cmd_line[3], r);
        assert_eq!(op.explicit_cmd_line[0], format!("--google_credentials={r}"));

        let Some(Payload::BuildMetadata(bm)) = shown(Payload::BuildMetadata(ProtoBuildMetadata {
            metadata: [
                ("SECRET".to_string(), "t6".to_string()),
                ("COMMIT_AUTHOR".to_string(), "Ada".to_string()),
            ]
            .into(),
        })) else {
            panic!("build metadata");
        };
        assert_eq!(bm.metadata["SECRET"], r);
        assert_eq!(bm.metadata["COMMIT_AUTHOR"], "Ada");

        let Some(Payload::WorkspaceStatus(ws)) = shown(Payload::WorkspaceStatus(WorkspaceStatus {
            item: vec![workspace_status::Item {
                key: "STABLE_API_TOKEN".into(),
                value: "t7".into(),
            }],
        })) else {
            panic!("workspace status");
        };
        assert_eq!(ws.item[0].value, r);

        assert!(
            redact_event_shown(&event(Payload::UnstructuredCommandLine(
                ProtoUnstructured {
                    args: vec!["--jobs=4".into(), "//pkgalpha:x".into()],
                }
            )))
            .is_none(),
            "nothing more to hide"
        );
        assert!(redact_event_shown(&ProtoBuildEvent::default()).is_none());
    }

    /// A name reads as a secret's by its words: one holding a strong secret
    /// word anywhere, one that is `pass`, or one ending with a secret word,
    /// trailing digits dropped and camelCase split; not one that only
    /// starts with a weaker word.
    #[test]
    fn secret_names_are_read_by_word() {
        for name in [
            "API_TOKEN",
            "--password",
            "-DKEY",
            "-DPASSWORD",
            "--client_secret",
            "credential_helper",
            "google_credentials",
            "apiKey",
            "authValue",
            "NPM_AUTHTOKEN",
            "AUTHORIZATION",
            "X-Amz-Security-Token",
            "SESSION_ID",
            "GITHUB_TOKEN2",
            "KEYSTORE_PASS",
            "API_KEY2",
            "PASSWORD1",
            "secret2",
            "TOKENFILE",
            "CREDENTIALSFILE",
            "SESSIONID",
            "JSESSIONID",
            "GPG_PASSPHRASE",
            "AWS_CREDS",
            "GH_PAT",
            "PASSCODE",
            "KEYFILE",
            "KEYFILES",
            "GH_PATS",
            "JWT",
            "--pwd",
            "--header",
            "--headers",
            "-DPAT",
            "-DJWT",
            "-DPASS",
        ] {
            assert!(secret_name(name), "{name}");
        }
        for name in [
            "COMMIT_AUTHOR",
            "COMMIT_AUTHOR_EMAIL",
            "bes_keywords",
            "keyword",
            "authorName",
            "PASSTHROUGH",
            "BYPASS",
            "COMPASS",
            "DBPASS",
            "PATH",
            "PWD",
            "OLDPWD",
            "MODE",
            "BUILD_USER",
            "jobs",
            "",
        ] {
            assert!(!secret_name(name), "{name}");
        }
    }

    /// A secret given in a flag's value that is a flag itself, or as the
    /// next argument (a pair split across two, typed or from an rc file),
    /// is hidden; a target after a boolean flag is not.
    #[test]
    fn shown_args_hide_a_secret_in_a_flag_value_or_the_next_argument() {
        let r = REDACTED;
        assert_eq!(
            redact_shown_args([
                "--bazel-flag=--define=API_TOKEN=b1",
                "--bazel-flag=--define=MODE=opt",
            ]),
            [
                format!("--bazel-flag=--define=API_TOKEN={r}"),
                "--bazel-flag=--define=MODE=opt".into(),
            ]
        );
        assert_eq!(
            redact_shown_args([
                "--test_arg",
                "--password",
                "--test_arg",
                "p1",
                "--test_arg",
                "p2"
            ]),
            [
                "--test_arg",
                "--password",
                "--test_arg",
                r,
                "--test_arg",
                "p2"
            ],
            "only the value after the secret flag"
        );
        assert_eq!(
            redact_shown_args([
                "--default_override=0:build=--test_arg",
                "--default_override=0:build=--password",
                "--default_override=0:build=--test_arg",
                "--default_override=0:build=p3",
            ])[3],
            format!("--default_override=0:build={r}")
        );
        assert_eq!(
            redact_shown_args(["--test_arg=--password", "--test_arg", "p4"])[2],
            r
        );
        assert_eq!(
            redact_shown_args(["--test_arg", "--password", "--test_arg=p5"])[2],
            format!("--test_arg={r}")
        );
        assert_eq!(
            redact_shown_args(["--bes-header", "x-token=abc", "--password", "hunter2"]),
            ["--bes-header", &format!("x-token={r}")[..], "--password", r]
        );
        assert_eq!(
            redact_shown_args(["--google_default_credentials", "//pkg:x", "@repo//:y"]),
            ["--google_default_credentials", "//pkg:x", "@repo//:y"]
        );
        assert_eq!(
            redact_shown_args(["--keep_going", "word"]),
            ["--keep_going", "word"]
        );
    }

    /// `replaced_texts` reads back the spans a redaction replaced, and nothing
    /// from text that is no such copy.
    #[test]
    fn replaced_texts_are_what_each_marker_stands_for() {
        let r = REDACTED;
        assert_eq!(replaced_texts("a=b", "a=b"), Vec::<&str>::new());
        assert_eq!(replaced_texts("k=secret", &format!("k={r}")), ["secret"]);
        assert_eq!(
            replaced_texts("x://s1@h?t=s2&y=1", &format!("x://{r}@h?t={r}&y=1")),
            ["s1", "s2"]
        );
        assert_eq!(replaced_texts("abc", &format!("zz{r}")), Vec::<&str>::new());
        assert_eq!(replaced_texts("ab", &format!("ab{r}b")), Vec::<&str>::new());
    }

    /// A query or fragment parameter named like a secret, or a signature's,
    /// is a URL credential wherever the URL is, a URL in another's value
    /// too; others, and a query without one, are kept.
    #[test]
    fn a_url_query_secret_is_redacted() {
        let r = REDACTED;
        for (url, want) in [
            (
                "https://r.example/i?token=t1&x=1".to_string(),
                format!("https://r.example/i?token={r}&x=1"),
            ),
            (
                "grpcs://cache.example?api_key=k1".into(),
                format!("grpcs://cache.example?api_key={r}"),
            ),
            (
                "https://b.s3.example/o?X-Amz-Credential=c1&X-Amz-Signature=s1&X-Amz-Expires=60"
                    .into(),
                format!(
                    "https://b.s3.example/o?X-Amz-Credential={r}&X-Amz-Signature={r}&X-Amz-Expires=60"
                ),
            ),
            (
                "https://a.blob.example/c?sv=2024&sig=s2".into(),
                format!("https://a.blob.example/c?sv=2024&sig={r}"),
            ),
            (
                "https://app.example/cb#access_token=a1&state=x".into(),
                format!("https://app.example/cb#access_token={r}&state=x"),
            ),
            (
                "https://u:p@h.example/i?password=p2;page=2".into(),
                format!("https://{r}@h.example/i?password={r};page=2"),
            ),
            (
                "https://h.example/?next=https://u:p@i.example&token=t3".into(),
                format!("https://h.example/?next=https://{r}@i.example&token={r}"),
            ),
            (
                "see https://h.example/?token=t4 then https://g.example/?id=7".into(),
                format!("see https://h.example/?token={r} then https://g.example/?id=7"),
            ),
            (
                "https://h.example/?token=&x=1".into(),
                "https://h.example/?token=&x=1".into(),
            ),
            (
                format!("https://h.example/?token={r}"),
                format!("https://h.example/?token={r}"),
            ),
            (
                "https://h.example/a=token?page=2&sort=asc#top".into(),
                "https://h.example/a=token?page=2&sort=asc#top".into(),
            ),
            (
                "https://h/?next=https://i/?token=t6".into(),
                format!("https://h/?next=https://i/?token={r}"),
            ),
            (
                "https://h/?%74oken=t7&%73essionid=s1&x%3D=1".into(),
                format!("https://h/?%74oken={r}&%73essionid={r}&x%3D=1"),
            ),
            (
                "https://h/?sessionid=s2&JSESSIONID=s3".into(),
                format!("https://h/?sessionid={r}&JSESSIONID={r}"),
            ),
            ("token=t5 no url".into(), "token=t5 no url".into()),
        ] {
            assert_eq!(redact_url_creds(&url), want, "{url}");
        }
    }

    /// Bazel 9.3.3's structured command line writes an option given as two
    /// arguments as one string with a space (`--test_arg pw1`), and an rc
    /// entry as `--default_override` with the entry in `option_value`. The
    /// copy a screen shows reads them as the arguments they were, a value
    /// shorter than any scrubbed included, takes each option's value from
    /// its redacted combined form, and honours the user's `ALLOW_ENV`.
    #[test]
    fn a_structured_option_is_shown_as_the_arguments_bazel_was_given() {
        use axl_proto::command_line::{CommandLineSection, OptionList, command_line_section};
        let r = REDACTED;
        let option = |combined: &str, name: &str, value: &str| CmdOption {
            combined_form: combined.into(),
            option_name: name.into(),
            option_value: value.into(),
            ..Default::default()
        };
        let event = ProtoBuildEvent {
            payload: Some(Payload::StructuredCommandLine(CommandLine {
                sections: vec![CommandLineSection {
                    section_type: Some(command_line_section::SectionType::OptionList(OptionList {
                        option: vec![
                            option("--test_arg --password", "test_arg", "--password"),
                            option("--test_arg pw1", "test_arg", "pw1"),
                            option("--action_env TYVAR=v", "action_env", "TYVAR=v"),
                            option(
                                "--google_credentials /p.json",
                                "google_credentials",
                                "/p.json",
                            ),
                            option(
                                "--default_override=1:build=--define=API_TOKEN=rcPwLong11",
                                "default_override",
                                "1:build=--define=API_TOKEN=rcPwLong11",
                            ),
                            option(
                                "--build_metadata=ALLOW_ENV=KEEPME",
                                "build_metadata",
                                "ALLOW_ENV=KEEPME",
                            ),
                            option(
                                "--action_env=KEEPME=visible",
                                "action_env",
                                "KEEPME=visible",
                            ),
                            option("--nokeep_going", "keep_going", "false"),
                        ],
                    })),
                    ..Default::default()
                }],
                ..Default::default()
            })),
            ..Default::default()
        };
        let Some(Payload::StructuredCommandLine(cl)) =
            redact_event_shown(&event).and_then(|e| e.payload)
        else {
            panic!("a structured command line");
        };
        let Some(SectionType::OptionList(list)) = &cl.sections[0].section_type else {
            panic!("options");
        };
        let got: Vec<(&str, &str)> = list
            .option
            .iter()
            .map(|o| (o.combined_form.as_str(), o.option_value.as_str()))
            .collect();
        assert_eq!(
            got,
            [
                ("--test_arg --password", "--password"),
                (&format!("--test_arg {r}")[..], r),
                (
                    &format!("--action_env TYVAR={r}")[..],
                    &format!("TYVAR={r}")[..]
                ),
                (&format!("--google_credentials {r}")[..], r),
                (
                    &format!("--default_override=1:build=--define=API_TOKEN={r}")[..],
                    &format!("1:build=--define=API_TOKEN={r}")[..],
                ),
                ("--build_metadata=ALLOW_ENV=KEEPME", "ALLOW_ENV=KEEPME"),
                ("--action_env=KEEPME=visible", "KEEPME=visible"),
                ("--nokeep_going", "false"),
            ]
        );
    }

    /// A configuration's make variables carry every `--define`; the copy a
    /// screen shows hides a secret-named one's value and keeps the rest.
    #[test]
    fn a_configurations_make_variables_are_shown_redacted() {
        use axl_proto::build_event_stream::Configuration;
        let event = ProtoBuildEvent {
            payload: Some(Payload::Configuration(Configuration {
                make_variable: [
                    ("API_TOKEN".to_string(), "mv1".to_string()),
                    ("COMPILATION_MODE".to_string(), "fastbuild".to_string()),
                ]
                .into(),
                ..Default::default()
            })),
            ..Default::default()
        };
        let Some(Payload::Configuration(config)) =
            redact_event_shown(&event).and_then(|e| e.payload)
        else {
            panic!("a configuration");
        };
        assert_eq!(config.make_variable["API_TOKEN"], REDACTED);
        assert_eq!(config.make_variable["COMPILATION_MODE"], "fastbuild");
    }

    /// The command line a CI runner keeps in `EXPLICIT_COMMAND_LINE` is
    /// shown as any command line is.
    #[test]
    fn an_explicit_command_line_entry_is_shown_redacted() {
        let event = ProtoBuildEvent {
            payload: Some(Payload::BuildMetadata(ProtoBuildMetadata {
                metadata: [(
                    EXPLICIT_COMMAND_LINE_KEY.to_string(),
                    r#"["--define=API_TOKEN=e1","--test_arg","--password","--test_arg","e2","--jobs=4"]"#
                        .to_string(),
                )]
                .into(),
            })),
            ..Default::default()
        };
        let Some(Payload::BuildMetadata(bm)) = redact_event_shown(&event).and_then(|e| e.payload)
        else {
            panic!("build metadata");
        };
        let tokens: Vec<String> =
            serde_json::from_str(&bm.metadata[EXPLICIT_COMMAND_LINE_KEY]).expect("JSON");
        assert_eq!(
            tokens,
            [
                format!("--define=API_TOKEN={REDACTED}"),
                "--test_arg".into(),
                "--password".into(),
                "--test_arg".into(),
                REDACTED.into(),
                "--jobs=4".into(),
            ]
        );
    }

    /// The stream to a BES backend hides a header's or an env var's value
    /// given as the next argument, in an unstructured command line and in a
    /// structured option's `--name value`; and a fetched URL's credentials
    /// in the fetches an event names.
    #[test]
    fn the_stream_hides_a_value_given_as_the_next_argument_and_fetch_creds() {
        use axl_proto::build_event_stream::build_event_id::{FetchId, Id};
        use axl_proto::build_event_stream::{BuildEventId, Fetch};
        use axl_proto::command_line::{CommandLineSection, OptionList, command_line_section};
        let r = REDACTED;
        let mut ev = ProtoBuildEvent {
            payload: Some(Payload::UnstructuredCommandLine(ProtoUnstructured {
                args: vec![
                    "--remote_header".into(),
                    "x-api-key=SECRET".into(),
                    "--action_env".into(),
                    "TOKEN=s2".into(),
                ],
            })),
            ..Default::default()
        };
        assert!(redact_event(&mut ev));
        let Some(Payload::UnstructuredCommandLine(ucl)) = &ev.payload else {
            panic!("payload");
        };
        assert_eq!(
            ucl.args,
            [
                "--remote_header".to_string(),
                format!("x-api-key={r}"),
                "--action_env".into(),
                format!("TOKEN={r}"),
            ]
        );

        let mut ev = ProtoBuildEvent {
            payload: Some(Payload::StructuredCommandLine(CommandLine {
                sections: vec![CommandLineSection {
                    section_type: Some(command_line_section::SectionType::OptionList(OptionList {
                        option: vec![CmdOption {
                            combined_form: "--remote_header x-api-key=SECRET".into(),
                            option_name: "remote_header".into(),
                            option_value: "x-api-key=SECRET".into(),
                            ..Default::default()
                        }],
                    })),
                    ..Default::default()
                }],
                ..Default::default()
            })),
            ..Default::default()
        };
        assert!(redact_event(&mut ev));
        let Some(Payload::StructuredCommandLine(cl)) = &ev.payload else {
            panic!("payload");
        };
        let Some(SectionType::OptionList(list)) = &cl.sections[0].section_type else {
            panic!("options");
        };
        assert_eq!(
            list.option[0].combined_form,
            format!("--remote_header x-api-key={r}")
        );
        assert_eq!(list.option[0].option_value, format!("x-api-key={r}"));

        let fetch = |url: &str| BuildEventId {
            id: Some(Id::Fetch(FetchId {
                url: url.into(),
                ..Default::default()
            })),
        };
        let mut ev = ProtoBuildEvent {
            id: Some(fetch("https://u:p1@registry.example/m?token=t1")),
            children: vec![fetch("https://u:p2@registry.example/n")],
            payload: Some(Payload::Fetch(Fetch::default())),
            ..Default::default()
        };
        assert!(redact_event(&mut ev));
        let url = |id: &Option<BuildEventId>| match id.as_ref().and_then(|i| i.id.as_ref()) {
            Some(Id::Fetch(f)) => f.url.clone(),
            _ => panic!("a fetch id"),
        };
        assert_eq!(
            url(&ev.id),
            format!("https://{r}@registry.example/m?token={r}")
        );
        assert_eq!(
            url(&ev.children.first().cloned()),
            format!("https://{r}@registry.example/n")
        );
    }

    /// An action's command line is shown as any command line is, copied
    /// only when that changes it.
    #[test]
    fn an_actions_command_line_is_shown_redacted() {
        use axl_proto::build_event_stream::ActionExecuted;
        let action = |command_line: Vec<String>| ProtoBuildEvent {
            payload: Some(Payload::Action(ActionExecuted {
                command_line,
                ..Default::default()
            })),
            ..Default::default()
        };
        let Some(Payload::Action(shown)) =
            redact_event_shown(&action(vec!["cc".into(), "-DPASSWORD=a1".into()]))
                .and_then(|e| e.payload)
        else {
            panic!("an action");
        };
        assert_eq!(
            shown.command_line,
            ["cc".to_string(), format!("-DPASSWORD={REDACTED}")]
        );
        assert!(redact_event_shown(&action(vec!["cc".into(), "-O2".into()])).is_none());
    }

    /// Nothing that is no secret is hidden or scrubbed for following a
    /// secret-named flag: a boolean Bazel flag takes no value, a flag or a
    /// target pattern taken as a value is never scrubbed, a value always
    /// safe to show is kept, and the working directory's variables are no
    /// secrets.
    #[test]
    fn boolean_flags_safe_values_and_patterns_are_not_hidden_nor_scrubbed() {
        let r = REDACTED;
        assert_eq!(
            redact_shown_args([
                "--google_default_credentials",
                "foo/bar:baz",
                "--google_default_credentials=true",
                "--define=USE_AUTH=1",
                "--action_env=PWD=/home/runner/work",
            ]),
            [
                "--google_default_credentials",
                "foo/bar:baz",
                "--google_default_credentials=true",
                "--define=USE_AUTH=1",
                &format!("--action_env=PWD={r}")[..],
            ]
        );
        assert_eq!(
            values_to_scrub([
                "--google_default_credentials",
                "foo/bar:baz",
                "--test_arg=--password",
                "--test_arg=--verbose_failures",
                "--action_env=PWD=/home/runner/work",
                "--action_env=OLDPWD=/home/runner/old",
                "--password",
                "pkg/sub:target",
                "--password",
                "//pkg/...",
            ]),
            Vec::<String>::new()
        );
    }

    /// The no-value table is read from the CLI's generated file: a change
    /// of its shape that read nothing would let every boolean flag take
    /// the next word.
    #[test]
    fn the_no_value_flags_are_read_from_the_generated_table() {
        assert!(NO_VALUE_FLAGS.len() > 500, "{}", NO_VALUE_FLAGS.len());
        assert!(NO_VALUE_FLAGS.contains("--nogoogle_default_credentials"));
        assert!(NO_VALUE_FLAGS.contains("--google_default_credentials"));
        assert!(!NO_VALUE_FLAGS.contains("--test_arg"));
    }

    /// What is scrubbed by value reads as a credential: never a label or a
    /// target pattern wherever it sits, nor a plain lowercase word, nor a
    /// flag; but a secret that starts with one `-`, and the bare secret of
    /// a value with whitespace in it, are.
    #[test]
    fn only_credential_like_values_are_scrubbed() {
        assert_eq!(
            values_to_scrub([
                "--//:auth_impl=//:signing_key_target",
                "--define=SESSION_MODE=distributed",
                "--flag_alias=token=//foo:bar",
                "--define=API_TOKEN=@repo//pkg:secretish",
                "--define=SECRET=pkg/...",
                "--define=API_TOKEN=-abcDEF123456",
                "--remote_header=Authorization: Bearer abcDEFghijk",
                "--run_under=env TOKEN=abcdefghij123 sh",
            ]),
            ["-abcDEF123456", "abcDEFghijk", "abcdefghij123"]
        );
        assert_eq!(
            redact_shown_args(["--run_under=env TOKEN=abcdefghij123 sh"]),
            [format!("--run_under=env TOKEN={REDACTED} sh")]
        );
    }

    /// An option Bazel writes as `--name value` is redacted as the one
    /// argument it is: its value never starts another flag's
    /// (`--test_arg --remote_header`, then `--test_arg x-api-key=…`), in the
    /// stream or the copy a screen shows.
    #[test]
    fn a_spaced_options_value_is_never_read_as_a_flag() {
        use axl_proto::command_line::{CommandLineSection, OptionList, command_line_section};
        let option = |combined: &str, value: &str| CmdOption {
            combined_form: combined.into(),
            option_name: "test_arg".into(),
            option_value: value.into(),
            ..Default::default()
        };
        let options = vec![
            option("--test_arg --remote_header", "--remote_header"),
            option("--test_arg x-api-key=SECRET", "x-api-key=SECRET"),
            option("--test_arg after", "after"),
        ];
        let event = ProtoBuildEvent {
            payload: Some(Payload::StructuredCommandLine(CommandLine {
                sections: vec![CommandLineSection {
                    section_type: Some(command_line_section::SectionType::OptionList(OptionList {
                        option: options,
                    })),
                    ..Default::default()
                }],
                ..Default::default()
            })),
            ..Default::default()
        };
        let combined = |e: &ProtoBuildEvent| -> Vec<String> {
            let Some(Payload::StructuredCommandLine(cl)) = &e.payload else {
                panic!("payload");
            };
            let Some(SectionType::OptionList(list)) = &cl.sections[0].section_type else {
                panic!("options");
            };
            list.option
                .iter()
                .map(|o| o.combined_form.clone())
                .collect()
        };
        let mut stream = event.clone();
        redact_event(&mut stream);
        assert_eq!(
            combined(&stream),
            [
                "--test_arg --remote_header",
                "--test_arg x-api-key=SECRET",
                "--test_arg after"
            ]
        );
        let shown = redact_event_shown(&event).expect("a secret to hide");
        assert_eq!(
            combined(&shown),
            [
                "--test_arg --remote_header".to_string(),
                format!("--test_arg {REDACTED}"),
                "--test_arg after".into(),
            ]
        );
    }

    /// A tool's own header flags in an action's command line are no Bazel
    /// header flags and hold no secret; a secret-named setting there is.
    #[test]
    fn an_actions_tool_flags_named_like_headers_are_kept() {
        use axl_proto::build_event_stream::ActionExecuted;
        let event = ProtoBuildEvent {
            payload: Some(Payload::Action(ActionExecuted {
                command_line: vec![
                    "clang-tidy".into(),
                    "--header-filter=.*".into(),
                    "--header_out".into(),
                    "out/h.txt".into(),
                    "-DPASSWORD=abc".into(),
                ],
                ..Default::default()
            })),
            ..Default::default()
        };
        let Some(Payload::Action(action)) = redact_event_shown(&event).and_then(|e| e.payload)
        else {
            panic!("an action");
        };
        assert_eq!(
            action.command_line,
            [
                "clang-tidy".to_string(),
                "--header-filter=.*".into(),
                "--header_out".into(),
                "out/h.txt".into(),
                format!("-DPASSWORD={REDACTED}"),
            ]
        );
    }

    /// A secret with whitespace in it is hidden whole; only a setting inside
    /// a command (`env TOKEN=x sh`) ends at the next word.
    #[test]
    fn a_secret_with_spaces_is_hidden_whole() {
        let r = REDACTED;
        assert_eq!(
            redact_shown_args([
                "--define=API_TOKEN=Bearer abcDEF123456",
                "--define=Authorization=Bearer abcDEF123456",
                "AUTH=Basic dXNlcjpwYXNzd29yZA==",
                "--action_env=DB_PASSWORD=correct horse battery",
                "--test_env=DB_PASSWORD=correct horse battery",
                "--run_under=env TOKEN=abcDEF123456 sh",
            ]),
            [
                format!("--define=API_TOKEN={r}"),
                format!("--define=Authorization={r}"),
                format!("AUTH={r}"),
                format!("--action_env=DB_PASSWORD={r}"),
                format!("--test_env=DB_PASSWORD={r}"),
                format!("--run_under=env TOKEN={r} sh"),
            ]
        );
    }

    /// Every name main's terminal UI hid for its secret words is hidden
    /// still, a header-named one among them where `header` is its last
    /// word; a tool's `--header-filter` and ordinary words are not.
    #[test]
    fn header_and_compound_secret_names_are_read() {
        for name in [
            "X_HEADER",
            "MY_HEADERS",
            "AUTH_HEADER",
            "STABLE_X_HEADER",
            "SIGNING_KEYSTORE",
            "KEYID",
            "PRIVATEKEYDATA",
            "AUTHDATA",
            "COOKIEJAR",
            "OAUTH_CLIENT",
            "AUTHORIZATION",
        ] {
            assert!(secret_name(name), "{name}");
        }
        for name in [
            "--header-filter",
            "--header_out",
            "COMMIT_AUTHOR",
            "bes_keywords",
            "MONKEY_PATCH",
        ] {
            assert!(!secret_name(name), "{name}");
        }
        assert_eq!(redact_entry("X_HEADER", "abc"), REDACTED);
        assert_eq!(redact_entry("BUILD_USER", "alice"), "alice");
        assert_eq!(
            redact_entry(
                EXPLICIT_COMMAND_LINE_KEY,
                r#"["--define=API_TOKEN=e1","--jobs=4"]"#
            ),
            format!(r#"["--define=API_TOKEN={REDACTED}","--jobs=4"]"#)
        );
    }

    /// Only token-shaped words of a hidden value are scrubbed by value,
    /// whatever the name: never a plain lowercase word, every word of a
    /// spaced value checked alone. A label is kept visible only as a
    /// Starlark flag's or a `--flag_alias`'s value, and a URL is never read
    /// as a name.
    #[test]
    fn only_token_shaped_words_are_scrubbed_and_starlark_labels_shown() {
        assert_eq!(
            values_to_scrub([
                "--define=DB_PASSPHRASE=correcthorsebattery",
                "--define=SESSION_MODE=distributed",
                "--define=API_TOKEN=Bearer abcDEF123456 xyzXYZ987654",
                "--//:auth_impl=//:signing_key_target",
            ]),
            ["abcDEF123456", "xyzXYZ987654"]
        );
        let r = REDACTED;
        assert_eq!(
            redact_shown_args([
                "--//:auth_impl=//:signing_key_target",
                "--@r//:api_key=@k1",
                "--flag_alias=token=//foo:bar",
                "--define=DB_PASSWORD=@Sup3rSecretPw",
                "https://h.example/key=abc",
            ]),
            [
                "--//:auth_impl=//:signing_key_target".to_string(),
                format!("--@r//:api_key={r}"),
                "--flag_alias=token=//foo:bar".into(),
                format!("--define=DB_PASSWORD={r}"),
                "https://h.example/key=abc".into(),
            ]
        );
    }

    /// The shown rule `origin/main` had before this change, copied as the
    /// reference [`nothing_main_hid_shows`] holds the rule to: on top of the
    /// stream's rules, a setting's value hidden wherever its name holds one
    /// of these words as a substring.
    mod main_rule {
        use super::super::*;

        const SECRET_WORDS: &[&str] = &[
            "header",
            "token",
            "password",
            "passwd",
            "pwd",
            "secret",
            "credential",
            "auth",
            "key",
            "cookie",
            "session",
        ];

        fn secret_name(name: &str) -> bool {
            let lower = name.to_lowercase();
            SECRET_WORDS.iter().any(|w| lower.contains(w))
        }

        pub fn redact_shown_args(args: &[&str]) -> Vec<String> {
            let user_patterns = collect_allow_env(args.iter().copied());
            let allow_env = effective_allow_env(&user_patterns);
            let mut owner: Option<String> = None;
            redact_command_args(args, &allow_env)
                .into_iter()
                .map(|arg| {
                    let (name, value) = arg.split_once('=').unwrap_or((&arg, ""));
                    if let Some(o) = owner.take()
                        && arg.contains('=')
                        && name == o
                    {
                        return format!("{name}={REDACTED}");
                    }
                    if arg.contains('=')
                        && !value.contains(['=', ' '])
                        && value.starts_with('-')
                        && secret_name(value)
                    {
                        owner = Some(name.to_string());
                    }
                    hide_secret_setting(&arg, &allow_env).into_owned()
                })
                .collect()
        }

        fn hide_secret_setting<'a>(arg: &'a str, allow_env: &[&str]) -> Cow<'a, str> {
            if let Some(payload) = crate::rc::override_payload(arg) {
                let wrapper = &arg[..arg.len() - payload.len()];
                return match hide_secret_setting(payload, allow_env) {
                    Cow::Owned(hidden) => Cow::Owned(format!("{wrapper}{hidden}")),
                    Cow::Borrowed(_) => Cow::Borrowed(arg),
                };
            }
            let Some((name, value)) = arg.split_once('=') else {
                return Cow::Borrowed(arg);
            };
            let bare = name.strip_prefix("--").unwrap_or(name);
            if HEADER_OPTION_NAMES.contains(&bare) {
                return Cow::Borrowed(arg);
            }
            if name.starts_with("--") && name.to_lowercase().ends_with("_env") {
                if let Some((key, _)) = value.split_once('=')
                    && secret_name(key)
                {
                    return Cow::Owned(format!("{name}={key}={REDACTED}"));
                }
                return match redact_env_value(value, allow_env) {
                    Cow::Owned(v) => Cow::Owned(format!("{name}={v}")),
                    Cow::Borrowed(_) => Cow::Borrowed(arg),
                };
            }
            if secret_name(name) {
                return Cow::Owned(format!("{name}={REDACTED}"));
            }
            if let Some((inner, _)) = value.split_once('=')
                && !inner.contains("://")
                && secret_name(inner)
            {
                return Cow::Owned(format!("{name}={inner}={REDACTED}"));
            }
            if let Some((head, _)) = value.split_once(' ')
                && !head.contains("://")
                && secret_name(head)
            {
                return Cow::Owned(format!("{name}={head} {REDACTED}"));
            }
            Cow::Borrowed(arg)
        }
    }

    /// What main hid that the new rule shows on purpose, by class:
    ///
    /// - a name main read as a secret's only for an ordinary word in it
    ///   ([`ORDINARY_WORDS`]: `COMMIT_AUTHOR`, `bes_keywords`,
    ///   `MONKEY_PATCH`);
    /// - a setting named as one of [`NOT_SECRET_NAMES`] (`PWD`, `OLDPWD`),
    ///   an alias's name among them;
    /// - a flag whose name has more than one word and starts with `header`
    ///   (a tool's `--header-filter`, `--header_out`), a Starlark one too;
    /// - a target label given to a Starlark flag or a `--flag_alias`.
    fn shown_on_purpose(name: &str, given: Given, value: &str) -> bool {
        let words = name_words(name);
        let ordinary = words.iter().any(|w| {
            let single = w.strip_suffix('s').unwrap_or(w);
            ORDINARY_WORDS.contains(&w.as_str()) || ORDINARY_WORDS.contains(&single)
        });
        let as_given = match given {
            Given::Setting => name.to_owned(),
            _ => format!("--{}", name.to_lowercase()),
        };
        (ordinary && !secret_name(&as_given))
            || (given != Given::Flag
                && NOT_SECRET_NAMES
                    .iter()
                    .any(|n| n.eq_ignore_ascii_case(name)))
            || (given != Given::Setting
                && words.len() > 1
                && matches!(words[0].as_str(), "header" | "headers"))
            || (given == Given::StarlarkFlag && is_target_label(value))
    }

    /// How a corpus case gives its name.
    #[derive(Clone, Copy, PartialEq)]
    enum Given {
        /// As a setting (`NAME=`, `-DNAME=`, an env var, metadata).
        Setting,
        /// As a flag (`--name=`, `--test_arg=--name`).
        Flag,
        /// As a Starlark flag or a `--flag_alias`'s name.
        StarlarkFlag,
    }

    /// The forms a name and a value are given in, as the arguments of one
    /// command line: `{N}` the name, `{f}` it as a flag's (lowercase), `{V}`
    /// the value, each argument apart by `\x1f`.
    const FORMS: &[(&str, Given)] = &[
        ("--define={N}={V}", Given::Setting),
        ("--copt=-D{N}={V}", Given::Setting),
        ("--cxxopt=-D{N}={V}", Given::Setting),
        ("--javacopt=-A{N}={V}", Given::Setting),
        ("{N}={V}", Given::Setting),
        ("STABLE_{N}={V}", Given::Setting),
        ("--build_metadata={N}={V}", Given::Setting),
        ("--action_env={N}={V}", Given::Setting),
        ("--test_env={N}={V}", Given::Setting),
        ("--repo_env={N}={V}", Given::Setting),
        ("--host_action_env={N}={V}", Given::Setting),
        ("--client_env={N}={V}", Given::Setting),
        (
            "--default_override=0:build=--define={N}={V}",
            Given::Setting,
        ),
        ("--bazel-flag=--define={N}={V}", Given::Setting),
        ("--test_arg={N}={V}", Given::Setting),
        ("--define={N}=\"{V}\"", Given::Setting),
        ("--run_under=env MODE=1 {N}={V} sh", Given::Setting),
        ("--run_under=env {N}={V}", Given::Setting),
        ("--run_under={N}={V} ./tool", Given::Setting),
        ("--run_under=sh -c '{N}={V} ./x'", Given::Setting),
        ("curl https://h/x; {N}={V} ./deploy", Given::Setting),
        ("export {N}={V}; ./x", Given::Setting),
        ("--test_arg={N}: {V}", Given::Setting),
        ("--test_arg=-H\x1f--test_arg={N}: {V}", Given::Setting),
        ("--define=X={N}: {V}", Given::Setting),
        ("--run_under=curl -H '{N}: {V}' https://h", Given::Setting),
        (
            "--run_under=curl --header={N}: {V} https://h",
            Given::Setting,
        ),
        ("--test_arg=--header={N}: {V}", Given::Setting),
        ("--headers={N}:{V}", Given::Setting),
        ("--header\x1f{N}: {V}", Given::Setting),
        ("--{f}={V}", Given::Flag),
        ("--test_arg=--{f}={V}", Given::Flag),
        ("--default_override=0:build=--{f}={V}", Given::Flag),
        ("--test_arg=--{f}\x1f--test_arg={V}", Given::Flag),
        ("--{f}\x1f{V}", Given::Flag),
        ("--test_arg=--{f} {V}", Given::Flag),
        ("--test_arg=--{f}={V} --verbose", Given::Flag),
        ("--run_under=tool --{f} {V}", Given::Flag),
        ("--@r//:{f}={V}", Given::StarlarkFlag),
        ("--//:{f}={V}", Given::StarlarkFlag),
        ("--flag_alias={f}={V}", Given::StarlarkFlag),
    ];

    /// `form` ([`FORMS`]) with `name` and `value` in it.
    fn fill(form: &str, name: &str, value: &str) -> Vec<String> {
        form.replace("{N}", name)
            .replace("{f}", &name.to_lowercase())
            .replace("{V}", value)
            .split('\x1f')
            .map(str::to_owned)
            .collect()
    }

    /// The secret words main hid of `arg` (as `main` shows it) that `new`
    /// shows: each word of each span main replaced that holds the corpus's
    /// marker (`zqv`, any case), quotes and `;` trimmed.
    fn leaked_words(arg: &str, main: &str, new: &str) -> Vec<String> {
        replaced_texts(arg, main)
            .into_iter()
            .flat_map(str::split_whitespace)
            .map(|w| w.trim_matches(['\'', '"', ';']))
            .filter(|w| w.to_lowercase().contains("zqv") && new.contains(w))
            .map(str::to_owned)
            .collect()
    }

    /// The argument lists of the corpus: each name in each form
    /// ([`FORMS`]) with values of each shape (a token, label-like, a
    /// pattern, spaced, a plain word, quoted, an escaped space, a header),
    /// plus the cases reviews named. Each with whether main's hiding of it
    /// may differ on purpose ([`shown_on_purpose`]).
    fn shown_rule_corpus() -> Vec<(Vec<String>, bool)> {
        let names = [
            "API_TOKEN",
            "GITHUB_TOKEN2",
            "TOKENFILE",
            "DB_PASSWORD",
            "PASSWORD1",
            "PASSWD",
            "DB_PASSPHRASE",
            "PASSCODE",
            "PWDFILE",
            "MY_SECRET",
            "CLIENT_SECRET",
            "CREDENTIAL",
            "AWS_CREDS",
            "GOOGLE_CREDENTIALS",
            "AUTH",
            "OAUTH_CLIENT",
            "AUTHORIZATION",
            "Authorization",
            "Proxy-Authorization",
            "X-Api-Key",
            "Cookie",
            "AUTHDATA",
            "API_KEY",
            "KEYID",
            "KEYSTORE",
            "SIGNING_KEYSTORE",
            "PRIVATEKEYDATA",
            "apiKey",
            "COOKIE",
            "COOKIEJAR",
            "SESSION",
            "SESSIONID",
            "JSESSIONID",
            "SESSION_MODE",
            "TOKEN_TTL",
            "API_KEY_PATH",
            "X_HEADER",
            "CUSTOM_HEADER_VALUE",
            "X_HEADER_VALUE",
            "XHEADER",
            "AUTH_HEADER",
            "MY_HEADERS",
            "HEADER_DIR",
            "HEADER",
            "KEYSTORE_PASS",
            "TOKENIZER",
            "KEYSPACE",
            "COMMIT_AUTHOR",
            "COMMIT_AUTHOR_EMAIL",
            "AUTHOR",
            "AUTHORITY_URL",
            "bes_keywords",
            "KEYWORD",
            "KEYBOARD_LAYOUT",
            "MONKEY_PATCH",
            "header-filter",
            "header_out",
            "PWD",
            "OLDPWD",
            "MODE",
            "BUILD_USER",
        ];
        let values = [
            "zQv1Tok",
            "@zQv2",
            ":zQv3",
            "zQv4...xyz",
            "Bearer zQv5",
            "zqvlowerword",
            "\"zQv6 quoted\"",
            "zQv7\\ escaped",
            "Basic zQv8",
            "-zQv9dash",
        ];
        let mut out = vec![];
        for name in names {
            for value in values {
                for (form, given) in FORMS {
                    out.push((
                        fill(form, name, value),
                        shown_on_purpose(name, *given, value),
                    ));
                }
            }
        }
        for args in [
            vec!["--define=DB_PASSWORD=@Sup3rSecretPwzQv"],
            vec!["--define=DB_PASSWORD=:abczQv"],
            vec!["--define=DB_PASSWORD=abc...zQv"],
            vec!["--copt=-DPASSWORD=@pwzQv"],
            vec!["API_TOKEN=@pw3zQv"],
            vec!["--@r//:api_key=@k1zQv"],
            vec!["curl https://h/x; API_TOKEN=tok999zQv ./deploy"],
            vec!["--run_under=env A=1 TOKEN=tok1zQv KEY=key2zQv sh"],
            vec!["--run_under=env SECRET='a zQv' sh -c 'echo $SECRET'"],
            vec!["--run_under=env TOKEN=abc\\ DEFzQv sh"],
            vec!["--run_under=env TOKEN=\"a\\\" DEFzQv\" sh"],
            vec!["--test_arg=Authorization: Bearer abczQv"],
            vec!["--test_arg=-H", "--test_arg=Authorization: Bearer abczQv"],
            vec!["--define=X=Authorization: Bearer abczQv"],
            vec!["--test_arg=--token Bearer abczQv"],
        ] {
            out.push((args.into_iter().map(str::to_owned).collect(), false));
        }
        out
    }

    /// Invariant A: nothing main's shown rule hid is shown now. For every
    /// argument of the corpus whose text main hid, no word of what main
    /// replaced shows in the new rule's ([`leaked_words`]), but for what is
    /// shown on purpose ([`shown_on_purpose`]).
    #[test]
    fn nothing_main_hid_shows() {
        let corpus = shown_rule_corpus();
        assert!(corpus.len() > 20000, "{}", corpus.len());
        let mut checked = 0;
        for (args, on_purpose) in &corpus {
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            let main = main_rule::redact_shown_args(&args);
            let new = redact_shown_args(args.iter().copied());
            for ((arg, main), new) in args.iter().zip(&main).zip(&new) {
                if main == arg || *on_purpose {
                    continue;
                }
                checked += 1;
                let leaked = leaked_words(arg, main, new);
                assert!(
                    leaked.is_empty(),
                    "main hid {leaked:?} in {arg:?}, now shown: {new:?} (args {args:?})"
                );
            }
        }
        assert!(checked > 10000, "{checked}");
        // Beyond main: a value given as the next word.
        assert_eq!(redact_shown_args(["--password", "@pw2"])[1], REDACTED);
    }

    /// Whether `value`, given in `form`, is several words of a shell
    /// command rather than one value: `form` is a command (`env …`,
    /// `export …`, `curl …`, `sh -c …`, `tool …`), and `value` has
    /// whitespace outside quotes and an escape without being a scheme and
    /// its credentials (`Bearer x`). Main read the rest of such a command as
    /// the value; the new rule reads a command's words as a shell does, so
    /// the two are not compared there.
    fn spaced_in_a_command(form: &str, value: &str) -> bool {
        let command = ["env ", "export ", "curl ", "sh -c", "tool "]
            .iter()
            .any(|c| form.contains(c));
        let first = value.split_whitespace().next().unwrap_or_default();
        command
            && command_words(value).len() > 1
            && !AUTH_SCHEMES.iter().any(|s| s.eq_ignore_ascii_case(first))
    }

    /// A seeded differential fuzz of main's shown rule against the new
    /// one: names built from every secret and ordinary word in every
    /// spelling, in every form ([`FORMS`]), with values of many shapes,
    /// each holding the marker `qz`. Sampled with a fixed seed, so it is
    /// the same every run. In each argument the new rule leaves no more of
    /// the marker than main did, so a value main hid in part or whole is
    /// hidden at least as much, but for what is shown on purpose
    /// ([`shown_on_purpose`]).
    #[test]
    fn main_and_the_new_rule_agree_under_fuzz() {
        let bases = [
            "TOKEN",
            "PASSWORD",
            "PASSWD",
            "PASSPHRASE",
            "PASSCODE",
            "PWD",
            "SECRET",
            "CREDENTIAL",
            "CREDS",
            "AUTH",
            "AUTHORIZATION",
            "KEY",
            "APIKEY",
            "COOKIE",
            "SESSION",
            "HEADER",
            "PASS",
            "PAT",
            "JWT",
            "KEYSTORE",
            "PRIVATEKEY",
            "AUTHOR",
            "KEYWORD",
            "MONKEY",
            "MODE",
        ];
        let templates = [
            "{}",
            "API_{}",
            "{}_FILE",
            "X_{}",
            "{}2",
            "MY_{}_VALUE",
            "{}ID",
            "{}_PATH",
            "GH_{}",
            "{}S",
            "{}_TTL",
            "DB{}",
            "{}DATA",
            "COMMIT_{}",
            "{}_V",
        ];
        let mut names: Vec<String> = vec![];
        for base in bases {
            for t in templates {
                let name = t.replace("{}", base);
                names.push(name.to_lowercase());
                let camel: String = name
                    .split('_')
                    .enumerate()
                    .map(|(i, w)| {
                        let w = w.to_lowercase();
                        if i == 0 {
                            w
                        } else {
                            w[..1].to_uppercase() + &w[1..]
                        }
                    })
                    .collect();
                names.push(camel);
                names.push(name);
            }
        }
        names.extend(
            [
                "Proxy-Authorization",
                "X-Api-Key",
                "header-filter",
                "header_out",
            ]
            .map(str::to_owned),
        );
        names.sort();
        names.dedup();
        let values = [
            "qzTok1A",
            "@qzAt1",
            "@repo//qz:t",
            ":qzC1",
            "qz1...x",
            "Bearer qzB1",
            "qzlowerword",
            "\"qz q2\"",
            "'qz q3'",
            "qz\\ q4",
            "-qzDash1",
            "/qz/path",
            "https://u:qzP@h",
            "Authorization: Bearer qzH1",
            "qz:part",
            "a qz b",
            "qz;",
            "qz=inner",
            "1234qz",
            "QZUPPER",
            "x,qz,y",
            "$qz",
            "//qz:lab",
            "QzMix9!x",
            "qz@host",
            "qz/...",
            "Basic qzBa",
            "qz\"x",
        ];
        let total = names.len() * FORMS.len() * values.len();
        assert!(
            names.len() > 500 && total > 500_000,
            "{} {total}",
            names.len()
        );
        let count = |s: &str| s.to_lowercase().matches("qz").count();
        let mut seed: u64 = 0x5eed_1830;
        let mut checked = 0;
        for _ in 0..50_000 {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let pick = (seed >> 33) as usize % total;
            let (name, rest) = (&names[pick % names.len()], pick / names.len());
            let ((form, given), value) = (
                FORMS[rest % FORMS.len()],
                values[rest / FORMS.len() % values.len()],
            );
            if shown_on_purpose(name, given, value) || spaced_in_a_command(form, value) {
                continue;
            }
            let args = fill(form, name, value);
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            let main = main_rule::redact_shown_args(&args);
            let new = redact_shown_args(args.iter().copied());
            for ((arg, main), new) in args.iter().zip(&main).zip(&new) {
                checked += 1;
                assert!(
                    count(new) <= count(main),
                    "{arg:?}: main shows {main:?}, the new rule {new:?} (args {args:?})"
                );
            }
        }
        assert!(checked > 40_000, "{checked}");
    }

    /// Invariant B: scrubbing never rewrites a label, a path segment or a
    /// plain word. With each setting given (whatever place it is given in),
    /// what a copy is scrubbed of ([`values_to_scrub`]) finds nothing in
    /// labels, paths, URLs, numbers, flags and words that hold the same
    /// text: a path, a number, a relative label, a URL or a flag taken as
    /// the value is still hidden where it is shown, but never scrubbed.
    #[test]
    fn scrubbing_never_rewrites_a_label_a_path_or_a_word() {
        let settings = [
            ("AUTH", "internal"),
            ("API_KEY", "production"),
            ("TOKENIZER", "sentencepiece"),
            ("KEYSPACE", "analytics"),
            ("AUTH", "disabled"),
            ("API_TOKEN", "//internal:x"),
            ("SECRET", "pkg/..."),
            ("KEY_PATH", "/home/runner/keys/id_ed25519"),
            ("GOOGLE_CREDENTIALS", "/path/creds.json"),
            ("HEADER_DIR", "include/foo"),
            ("API_KEY_VERSION", "20240101"),
            ("AUTH_IMPL", "pkg:impl_v2xyz"),
            ("AUTH_IMPL", "//pkg:impl_v2xyz"),
            ("TOKEN", "./deploy-prod.sh"),
            ("SESSION_URL", "https://h.example/session"),
        ];
        let texts = [
            "//internal:x",
            "//production:app",
            "@sentencepiece//:x",
            "//analytics/...",
            "//disabled:y",
            "//pkg/...",
            "bazel-out/k8-fastbuild/bin/production/app",
            "/home/runner/work/internal/x.cc",
            "external/sentencepiece/BUILD.bazel",
            "src/analytics/main.go",
            "the build is disabled for internal use",
            "production",
            "sentencepiece",
            "/home/runner/keys/id_ed25519",
            "/path/creds.json",
            "-Iinclude/foo",
            "20240101",
            "//pkg:impl_v2xyz",
            "-Xlint:deprecation",
            "--verbose_failures",
            "./deploy-prod.sh --verbose",
            "https://h.example/session",
        ];
        let mut checked = 0;
        for (name, value) in settings {
            for args in [
                vec![format!("--define={name}={value}")],
                vec![format!(
                    "--default_override=0:build=--define={name}={value}"
                )],
                vec![format!("--copt=-D{name}={value}")],
                vec![format!("{name}={value}")],
                vec![format!("--action_env={name}={value}")],
                vec![format!("--run_under=env {name}={value} sh")],
                vec![format!("--{}", name.to_lowercase()), value.to_owned()],
                vec![
                    format!("--test_arg=--{}", name.to_lowercase()),
                    format!("--test_arg={value}"),
                ],
                vec![format!("--{}={value}", name.to_lowercase())],
                vec![format!(
                    "--run_under=sh -c '{name}={value} ./deploy-prod.sh --verbose'"
                )],
                vec!["--auth-debug".to_owned(), "-Xlint:deprecation".to_owned()],
                vec![format!(
                    "--test_arg=--{} -Xlint:deprecation",
                    name.to_lowercase()
                )],
            ] {
                let values = values_to_scrub(args.iter().map(String::as_str));
                for text in texts {
                    checked += 1;
                    assert!(
                        redaction_ranges(text.as_bytes(), &values).is_empty(),
                        "{args:?} scrubs {values:?} out of {text:?}"
                    );
                }
            }
        }
        assert!(checked > 2500, "{checked}");
    }

    /// An HTTP header given as an argument (`Authorization: Bearer x`), as
    /// curl's `-H`, as a lone `--header`/`--headers` flag's value or in a
    /// command, hides its value; a setting holding one too.
    #[test]
    fn a_secret_headers_value_is_hidden() {
        let r = REDACTED;
        for (args, want) in [
            (
                vec!["--test_arg=Authorization: Bearer abc"],
                vec![format!("--test_arg=Authorization: {r}")],
            ),
            (
                vec!["--test_arg=-H", "--test_arg=Authorization: Bearer abc"],
                vec![
                    "--test_arg=-H".to_string(),
                    format!("--test_arg=Authorization: {r}"),
                ],
            ),
            (
                vec!["--define=X=Authorization: Bearer abc"],
                vec![format!("--define=X=Authorization: {r}")],
            ),
            (
                vec!["--test_arg=X-Api-Key:abc123"],
                vec![format!("--test_arg=X-Api-Key:{r}")],
            ),
            (
                vec!["--test_arg=--header=Authorization: Bearer abc"],
                vec![format!("--test_arg=--header={r}")],
            ),
            (
                vec!["--headers=Authorization:x"],
                vec![format!("--headers={r}")],
            ),
            (
                vec!["--header", "Proxy-Authorization: Basic abc"],
                vec!["--header".to_string(), r.into()],
            ),
            (
                vec!["--run_under=curl --header=Authorization: Bearer abc https://h"],
                vec![format!("--run_under=curl --header=Authorization: {r}")],
            ),
            (
                vec!["--run_under=curl -H 'Cookie: s=abc' https://h"],
                vec![format!("--run_under=curl -H 'Cookie: {r}' https://h")],
            ),
            (
                vec!["--test_arg=Content-Type: text/plain"],
                vec!["--test_arg=Content-Type: text/plain".to_string()],
            ),
        ] {
            assert_eq!(redact_shown_args(args.iter().copied()), want, "{args:?}");
        }
        assert!(!secret_name("--header-filter") && secret_name("--header"));
    }

    /// One argument that is a secret-named flag and its value hides all the
    /// value, a dash-led one too; a shell escape or an escaped quote keeps a
    /// value's word whole.
    #[test]
    fn a_flag_with_its_value_and_escapes_hide_the_whole_value() {
        let r = REDACTED;
        assert_eq!(
            redact_shown_args([
                "--test_arg=--token Bearer abc",
                "--test_arg=--token -abc",
                "--run_under=env TOKEN=abc\\ DEF sh",
                "--run_under=env TOKEN=\"a\\\" DEF\" sh",
            ]),
            [
                format!("--test_arg=--token {r}"),
                format!("--test_arg=--token {r}"),
                format!("--run_under=env TOKEN={r} sh"),
                format!("--run_under=env TOKEN={r} sh"),
            ]
        );
    }

    /// What is scrubbed by value: an `@`-led secret is (it is no label), a
    /// quoted or `;`-ended one without its quotes and `;`, a quoted command's
    /// secret but not its other words.
    #[test]
    fn scrubbed_words_are_the_secret_alone() {
        assert_eq!(
            values_to_scrub(["--define=DB_PASSWORD=@Sup3rSecretPw"]),
            ["@Sup3rSecretPw"]
        );
        assert_eq!(
            values_to_scrub(["--run_under=env TOKEN='abc DEF123456' sh"]),
            ["DEF123456"]
        );
        assert_eq!(
            values_to_scrub(["export TOKEN=abc123456789; ./x"]),
            ["abc123456789"]
        );
        assert_eq!(
            values_to_scrub(["--run_under=sh -c 'TOKEN=Xyz12345678 ./deploy-prod.sh --verbose'"]),
            ["Xyz12345678"]
        );
        assert_eq!(
            values_to_scrub(["--test_arg=Authorization: Bearer AbcDef123456"]),
            ["AbcDef123456"]
        );
        assert!(is_target_label("@repo//pkg:x") && is_target_label("@//pkg"));
        assert!(!is_target_label("@Sup3rSecretPw") && !is_target_label("@Repo//x"));
    }
}
