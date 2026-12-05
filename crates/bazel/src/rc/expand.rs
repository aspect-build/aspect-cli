use std::cell::{Cell, RefCell};

use super::{Bazelrc, BazelrcError, ConfigRequest, RcOption};
use crate::command::flags::bool_setting;

/// The option that adds the host OS's config, as `--config=<os>` would.
const PLATFORM_CONFIG_OPTION: &str = "enable_platform_specific_config";

/// The host OS's config name. Rust's names for the OSes Bazel names (`linux`,
/// `macos`, `windows`, `freebsd`, `openbsd`) are Bazel's own.
const PLATFORM_CONFIG: &str = std::env::consts::OS;

/// Expand all `--config=` flags for the given command, returning a flat ordered list.
///
/// Caller flags, passed to `Bazelrc::new`, are already among `options_for`'s options, under
/// the section each names (`always` when none).
///
/// Each `RcOption` in the result preserves its `version_condition`. When a version-gated
/// `--config=` flag triggers expansion, its condition is inherited by expanded entries that
/// have no condition of their own.
///
/// An expanded entry also takes the `command` and `source_index` of the `--config=` request
/// that pulled it in, not of the `{section}:{config}` line that defined it: Bazel expands a
/// config in place, so its options rank where the request sits. `partition_expand_all`
/// renders by section and source, so without this a caller's `--config=ci` would demote
/// `build:ci` options to rc priority, and an rc `test --config=ci` would file them under
/// `build`, where the `test` section's own entries beat them. Entries defined under
/// `common:{config}` keep `common`, because `common` is what lets them reach commands that
/// reject them.
///
/// The platform config applies when the last `--enable_platform_specific_config` setting,
/// in any boolean spelling and wherever it came from (a config included), turns it on and
/// some section the command reads defines `<os>`, as in Bazel's `ConfigExpander`. A
/// version-gated setting counts only where its condition holds at the configured Bazel
/// version, as when the options are rendered. Also as in Bazel, the platform config expands
/// in place of that setting: right after it, with its section, source and version
/// condition, as if it were `--config=<os>`.
///
/// `on_missing` says what a `--config` the command cannot expand does: no section defines it
/// (`UndefinedConfig`), or only sections the command does not read do (`ConfigNotForCommand`).
/// Either error names the chain of requests that reached the config, each with its
/// [`Origin`](super::Origin).
///
/// Also returns, in [`Expansion`]:
///
/// - `expanded`: the name of every config expanded, once per expansion, ordered by where its
///   options land. The platform config sits at its enabler, ahead of a config requested after
///   it, and so do the configs it requests.
/// - `counted`: the same without the platform config itself, which Bazel's "expanded more than
///   once" warning does not count: that warning's list, in its order.
/// - `problems`: under [`OnMissing::Collect`], each config skipped, as the error it would have
///   raised.
///
/// A request the platform config makes names the chain that turned it on: the requests that
/// produced the `--enable_platform_specific_config` setting, when a config did.
pub(crate) fn expand_configs(
    rc: &Bazelrc,
    command: &str,
    on_missing: OnMissing<'_>,
) -> Result<Expansion, BazelrcError> {
    let base: Vec<RcOption> = rc.options_for(command).into_iter().cloned().collect();
    let expander = Expander {
        rc,
        command,
        on_missing,
        expanded: RefCell::new(Vec::new()),
        platform_position: Cell::new(None),
        requests: RefCell::new(Vec::new()),
        problems: RefCell::new(Vec::new()),
        enabler_chains: RefCell::new(Vec::new()),
    };
    let mut result = Vec::new();
    expander.expand(&base, &mut Vec::new(), &mut result)?;

    if let Some(enabler) = platform_config_enabler(rc, &result)
        && !expander.config_options(PLATFORM_CONFIG).is_empty()
    {
        let requester = result[enabler].clone();
        let mut platform = Vec::new();
        expander.platform_position.set(Some(enabler + 1));
        let chain = expander
            .enabler_chains
            .borrow()
            .iter()
            .find(|(at, _)| *at == enabler)
            .map(|(_, chain)| chain.clone())
            .unwrap_or_default();
        *expander.requests.borrow_mut() = chain;
        expander.expand_config(
            PLATFORM_CONFIG,
            &requester,
            true,
            &mut Vec::new(),
            &mut platform,
        )?;
        result.splice(enabler + 1..enabler + 1, platform);
    }
    let mut expanded = expander.expanded.into_inner();
    expanded.sort_by_key(|(position, _, _)| *position);
    Ok(Expansion {
        options: result,
        counted: expanded
            .iter()
            .filter(|(_, _, platform)| !*platform)
            .map(|(_, name, _)| name.clone())
            .collect(),
        expanded: expanded.into_iter().map(|(_, name, _)| name).collect(),
        problems: expander.problems.into_inner(),
    })
}

/// What a `--config` the command cannot expand does in [`expand_configs`].
pub(crate) enum OnMissing<'a> {
    /// Drop one `policy` skips; fail on any other.
    Skip(SkipPolicy<'a>),
    /// Fail on every one.
    Strict,
    /// Drop every one, recording its error in [`Expansion::problems`]; with a
    /// `policy`, only those it does not skip are recorded.
    Collect(Option<SkipPolicy<'a>>),
}

/// The configs a command's expansion drops instead of failing on: one of
/// `names` (defined elsewhere or not at all), and, when `other_commands`, a
/// config only other commands define, unless the request chain starts in the
/// command's own section (`query --config=…`, or an entry scoped to it),
/// which stays strict as in Bazel.
#[derive(Clone, Copy)]
pub(crate) struct SkipPolicy<'a> {
    pub(crate) names: &'a [&'a str],
    pub(crate) other_commands: bool,
}

/// What [`expand_configs`] gives back.
pub(crate) struct Expansion {
    pub(crate) options: Vec<RcOption>,
    /// Every config expanded, the platform config included.
    pub(crate) expanded: Vec<String>,
    /// Those Bazel's repeat warning counts: all but the platform config.
    pub(crate) counted: Vec<String>,
    pub(crate) problems: Vec<BazelrcError>,
}

/// The index of the last `--enable_platform_specific_config` setting among
/// `opts` that applies at `rc`'s Bazel version, when that setting turns it on.
/// Bazel's default is off.
fn platform_config_enabler(rc: &Bazelrc, opts: &[RcOption]) -> Option<usize> {
    let (index, enabled) = opts
        .iter()
        .enumerate()
        .rev()
        .filter(|(_, opt)| rc.version_condition_holds(&opt.version_condition))
        .find_map(|(i, opt)| Some((i, bool_setting(&opt.value, PLATFORM_CONFIG_OPTION)?)))?;
    enabled.then_some(index)
}

/// The config name the option at `index` requests, and how many options the
/// request spans: 1 for `--config=NAME`, 2 for the `--config NAME` form Bazel
/// equally accepts.
///
/// `None` when this is not a config request at all, which includes a trailing
/// `--config` with no value and a `--config -flag`: Bazel reports the missing
/// value better than we could, so those pass through untouched.
fn config_request(args: &[RcOption], index: usize) -> Option<(&str, usize)> {
    let value = args[index].value.as_str();
    if let Some(name) = value.strip_prefix("--config=") {
        return Some((name, 1));
    }
    if value != "--config" {
        return None;
    }
    let next = args.get(index + 1)?.value.as_str();
    (!next.starts_with('-')).then_some((next, 2))
}

/// Walk `args`, emitting non-config options in place and expanding config
/// requests recursively where they appear — Bazel's in-place expansion
/// semantics. See <https://bazel.build/versions/9.0.0/run/bazelrc#option-defaults>.
///
/// The invariants of one expansion pass live on [`Expander`]; only the ancestor
/// chain and the output accumulate as it recurses.
struct Expander<'a> {
    rc: &'a Bazelrc,
    command: &'a str,
    on_missing: OnMissing<'a>,
    /// Every config name expanded so far, once per expansion, keyed by where
    /// its options land: `(index into the result, 0 inside the platform
    /// config's block else 1)`, so the platform block sorts at its enabler,
    /// ahead of a config requested after it; and whether it is the platform
    /// config, which Bazel's repeat warning does not count.
    expanded: RefCell<Vec<((usize, u8), String, bool)>>,
    /// The result index the platform config's block is spliced in at, while
    /// it expands.
    platform_position: Cell<Option<usize>>,
    /// The requests being expanded, outermost first: the chain an error
    /// names, each with the section of the option that made it.
    requests: RefCell<Vec<(ConfigRequest, String)>>,
    /// The configs skipped under [`OnMissing::Collect`], as their errors.
    problems: RefCell<Vec<BazelrcError>>,
    /// For each `--enable_platform_specific_config` setting a config made,
    /// its result index and the requests that made it.
    enabler_chains: RefCell<Vec<(usize, Vec<(ConfigRequest, String)>)>>,
}

impl Expander<'_> {
    fn expand(
        &self,
        args: &[RcOption],
        ancestor_chain: &mut Vec<String>,
        result: &mut Vec<RcOption>,
    ) -> Result<(), BazelrcError> {
        let mut index = 0;
        while index < args.len() {
            let Some((config_name, span)) = config_request(args, index) else {
                if !self.requests.borrow().is_empty()
                    && bool_setting(&args[index].value, PLATFORM_CONFIG_OPTION).is_some()
                {
                    self.enabler_chains
                        .borrow_mut()
                        .push((result.len(), self.requests.borrow().clone()));
                }
                result.push(args[index].clone());
                index += 1;
                continue;
            };
            self.expand_config(config_name, &args[index], false, ancestor_chain, result)?;
            index += span;
        }
        Ok(())
    }

    /// Expand one `--config=NAME` request in place, or, when the command
    /// cannot expand it, fail or skip it as `on_missing` says.
    ///
    /// `platform` is set for the platform config `requester`, an
    /// `--enable_platform_specific_config` setting, turns on: the one
    /// expansion Bazel's repeat warning does not count. Configs it requests
    /// in turn are counted.
    ///
    /// Expanded options inherit `requester`'s `version_condition` when they carry
    /// none of their own, so version-gated config sections propagate correctly,
    /// and its section and source unless defined under `common` (see
    /// [`expand_configs`]). Each keeps its own `origin`, the rc line that
    /// defined it, and takes the chain of requests that expanded it as its
    /// `requested_by`, innermost first.
    fn expand_config(
        &self,
        config_name: &str,
        requester: &RcOption,
        platform: bool,
        ancestor_chain: &mut Vec<String>,
        result: &mut Vec<RcOption>,
    ) -> Result<(), BazelrcError> {
        if ancestor_chain.iter().any(|seen| seen == config_name) {
            return Err(BazelrcError::ConfigCycle {
                name: config_name.to_owned(),
                chain: ancestor_chain.clone(),
            });
        }

        let request = ConfigRequest {
            flag: if platform {
                requester.value.clone()
            } else {
                format!("--config={config_name}")
            },
            config: config_name.to_owned(),
            origin: requester.origin.clone(),
        };
        let section = requester.section().to_owned();
        let mut config_opts = self.config_options(config_name);
        if config_opts.is_empty() {
            let outermost = self
                .requests
                .borrow()
                .first()
                .map(|(_, section)| section.clone())
                .unwrap_or_else(|| section.clone());
            let requested_by = self.chain(request);
            let defined_elsewhere = self.rc.defines_config(config_name);
            let skips = |policy: &SkipPolicy| {
                policy.names.contains(&config_name)
                    || (policy.other_commands && defined_elsewhere && outermost != self.command)
            };
            let error = if defined_elsewhere {
                BazelrcError::ConfigNotForCommand {
                    command: self.command.to_owned(),
                    name: config_name.to_owned(),
                    defined_for: self
                        .rc
                        .config_sections(config_name)
                        .into_iter()
                        .map(str::to_owned)
                        .collect(),
                    requested_by,
                }
            } else {
                BazelrcError::UndefinedConfig {
                    name: config_name.to_owned(),
                    requested_by,
                }
            };
            return match &self.on_missing {
                OnMissing::Skip(policy) if skips(policy) => Ok(()),
                OnMissing::Skip(_) | OnMissing::Strict => Err(error),
                OnMissing::Collect(Some(policy)) if skips(policy) => Ok(()),
                OnMissing::Collect(_) => {
                    self.problems.borrow_mut().push(error);
                    Ok(())
                }
            };
        }
        let position = match self.platform_position.get() {
            Some(at) => (at, 0),
            None => (result.len(), 1),
        };
        self.expanded
            .borrow_mut()
            .push((position, config_name.to_owned(), platform));

        let requested_by = self.chain(request.clone());
        for opt in &mut config_opts {
            opt.requested_by = requested_by.clone();
            if opt.version_condition.is_none() {
                opt.version_condition = requester.version_condition.clone();
            }
            if opt.section() != "common" {
                opt.command = requester.command.clone();
                opt.source_index = requester.source_index;
            }
        }

        ancestor_chain.push(config_name.to_owned());
        self.requests.borrow_mut().push((request, section));
        let expanded = self.expand(&config_opts, ancestor_chain, result);
        self.requests.borrow_mut().pop();
        ancestor_chain.pop();
        expanded
    }

    /// `request` and the requests being expanded that led to it, innermost
    /// first: the chain an error names, and an expanded option's
    /// `requested_by`.
    fn chain(&self, request: ConfigRequest) -> Vec<ConfigRequest> {
        let mut chain = vec![request];
        chain.extend(
            self.requests
                .borrow()
                .iter()
                .rev()
                .map(|(request, _)| request.clone()),
        );
        chain
    }

    /// The options `config_name` defines for the command, as written: every
    /// section the command reads contributes its `{section}:{config}` block, so
    /// `build:opt` and `test:opt` both apply to `bazel test --config=opt`.
    fn config_options(&self, config_name: &str) -> Vec<RcOption> {
        super::sections_for(self.command)
            .into_iter()
            .flat_map(|prefix| self.rc.raw_options(&format!("{prefix}:{config_name}")))
            .cloned()
            .collect()
    }
}
