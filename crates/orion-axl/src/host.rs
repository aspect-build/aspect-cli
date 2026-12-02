//! What a callback may ask the core while it runs: the questions whose
//! answers depend on the whole run rather than on the callback's own input.
//!
//! The core implements [`Host`] for each call and passes it in the request
//! as a [`HostRef`]. Each ctx method forwards to it:
//!
//! | ctx method | callbacks | answer |
//! | --- | --- | --- |
//! | `ctx.apparent_name(module)` | all | the apparent name `MODULE.bazel` gives a module, or `""` |
//! | `ctx.match(kind, name, attrs)` | `generate` | the rule of `ctx.build_file` a generated rule would merge into |
//! | `ctx.override(lang, imp)` | `imports`, `resolve` | the label a `resolve` or `resolve_regexp` directive gives an import |
//! | `ctx.find(lang, imp)` | `resolve` | the indexed rules of the calling language that provide an import |
//! | `ctx.relative(label)` | `imports`, `resolve` | a label as written in the rule's package |
//!
//! A method a host does not answer fails the callback with a message naming
//! the callbacks that may call it.

use std::sync::Arc;

use crate::generate::AttrValue;

/// A rule the index found for an import: `orion.FindResult`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    /// The rule's label, absolute.
    pub label: String,
    /// The labels of the rules it embeds, absolute.
    pub embeds: Vec<String>,
    /// Whether the rule is the one being resolved, or embeds it.
    pub self_import: bool,
}

/// The core's answers to a callback; see the module docs. Every method has a
/// default that refuses, so a host answers only what its callback may ask.
pub trait Host: Send + Sync {
    fn apparent_name(&self, _module: &str) -> String {
        String::new()
    }

    /// The index in the directory's BUILD file rules of the rule a generated
    /// rule of `kind` named `name` with `attrs` would merge into, or `None`
    /// when it would merge into none or the match is ambiguous.
    fn match_rule(&self, _kind: &str, _name: &str, _attrs: &[(String, AttrValue)]) -> Result<Option<usize>, String> {
        Err("ctx.match is available only in generate".to_owned())
    }

    fn override_label(&self, _lang: &str, _imp: &str) -> Result<Option<String>, String> {
        Err("ctx.override is available only in imports and resolve".to_owned())
    }

    fn find(&self, _lang: &str, _imp: &str) -> Result<Vec<Found>, String> {
        Err("ctx.find is available only in resolve".to_owned())
    }

    fn relative(&self, _label: &str) -> Result<String, String> {
        Err("ctx.relative is available only in imports and resolve".to_owned())
    }
}

/// A host that answers nothing but `apparent_name`, with `""`.
pub struct NoHost;

impl Host for NoHost {}

/// The host of a request. Requests compare equal whatever their hosts.
#[derive(Clone)]
pub struct HostRef(pub Arc<dyn Host>);

impl HostRef {
    pub fn new(host: impl Host + 'static) -> HostRef {
        HostRef(Arc::new(host))
    }
}

impl Default for HostRef {
    fn default() -> Self {
        HostRef(Arc::new(NoHost))
    }
}

impl std::fmt::Debug for HostRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("HostRef")
    }
}

impl PartialEq for HostRef {
    fn eq(&self, _other: &Self) -> bool {
        true
    }
}

impl Eq for HostRef {}
