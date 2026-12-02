use std::cell::RefCell;

use allocative::Allocative;
use derive_more::Display;
use starlark::collections::SmallMap;
use starlark::environment::Methods;
use starlark::environment::MethodsBuilder;
use starlark::environment::MethodsStatic;
use starlark::starlark_module;
use starlark::starlark_simple_value;
use starlark::values;
use starlark::values::Heap;
use starlark::values::NoSerialize;
use starlark::values::ProvidesStaticType;
use starlark::values::StarlarkValue;
use starlark::values::Trace;
use starlark::values::Tracer;
use starlark::values::Value;
use starlark::values::ValueLike;
use starlark::values::list::AllocList;
use starlark::values::starlark_value;

use super::arg::Arg;

/// A typed bag of `name -> Value` pairs, exposed to Starlark with attribute access.
///
/// Used in two roles:
///
/// - **Runtime args** — `ctx.args` inside a task or feature implementation. Built once
///   from CLI parse results + config.axl overrides, then frozen.
/// - **Config-time override store** — `ctx.tasks["k"].args` and `ctx.features[X].args`
///   in `config.axl`. Mutable via `set_attr`; presence of a key marks it as
///   "explicitly set in config.axl" for runtime precedence (CLI > config > default).
///
/// `explicit_cli_keys` is a side-set tracking which keys came from clap's
/// `ValueSource::CommandLine` during the runtime-args merge. Exposed via
/// the `is_explicit(name)` Starlark method so repro/fix command builders
/// can skip echoing flags that match the task's default (including
/// alias-overridden defaults and config.axl overrides). Empty for the
/// config-time override store role — nothing is "explicit on the CLI"
/// there.
///
/// `configured_keys` is the same kind of side-set for the keys a `config.axl`
/// assigned, recorded during the merge whether or not the CLI then beat them,
/// with the value config assigned ([`Arguments::record_configured`]). The
/// runtime reads the keys where a default depends on whether config chose a
/// value, such as the `Console` feature's base preset
/// ([`Arguments::is_configured_key`]); the `configured(name)` Starlark method
/// gives the value, for an arg whose CLI value joins config's rather than
/// replacing it, such as the `Tips` feature's `silence`.
///
/// `claimed_keys` is the parallel side-set for [`Arguments::claim`], recording
/// the args a task took responsibility for. It exists so the runtime can fail an
/// invocation that collected flags into an `args.passthrough()` bucket nobody
/// acted on; it is per-invocation and so is not carried across a freeze.
///
/// `schema` constrains what `set_attr` will accept:
///
/// - `Some(args)` — config-time override store. Assigning `.args.<name> = ...`
///   in config.axl is rejected unless `<name>` is one of the task's / feature's
///   declared args and the value passes that arg's [`Arg::check_value`]. This
///   turns a typo (`warm_not_runnable` for `warn_not_runnable`) or a wrong
///   value (a dict for an `args.custom(list)`) into a script error at the
///   assignment, instead of a junk key the runtime never reads or a value the
///   task trips over later. What is stored is the value `check_value`
///   returns, and [`Arguments::type_mismatches`] re-checks the store once
///   every config has run, for lists mutated in place.
/// - `None` — runtime-args store (`ctx.args`), built by merging CLI + config +
///   defaults. Stays permissive: callers insert resolved values directly and
///   the key set is already known-good, so there's nothing to validate against.
#[derive(Debug, Clone, ProvidesStaticType, Display, NoSerialize, Allocative)]
#[display("<Arguments>")]
pub struct Arguments<'v> {
    #[allocative(skip)]
    args: RefCell<SmallMap<String, Value<'v>>>,
    #[allocative(skip)]
    explicit_cli_keys: RefCell<SmallMap<String, ()>>,
    #[allocative(skip)]
    configured_keys: RefCell<SmallMap<String, Option<Value<'v>>>>,
    #[allocative(skip)]
    claimed_keys: RefCell<SmallMap<String, ()>>,
    #[allocative(skip)]
    schema: Option<SmallMap<String, Arg>>,
}

impl<'v> Arguments<'v> {
    /// Permissive store (runtime-args role) — `set_attr` accepts any name.
    pub fn new() -> Self {
        Self {
            args: RefCell::new(SmallMap::new()),
            explicit_cli_keys: RefCell::new(SmallMap::new()),
            configured_keys: RefCell::new(SmallMap::new()),
            claimed_keys: RefCell::new(SmallMap::new()),
            schema: None,
        }
    }

    /// Schema-checked override store (config-time role). `set_attr` rejects
    /// any attribute name not in `schema`, and any value its arg rejects. Pass
    /// the task's / feature's declared args.
    pub fn with_schema(schema: &SmallMap<String, Arg>) -> Self {
        Self {
            args: RefCell::new(SmallMap::new()),
            explicit_cli_keys: RefCell::new(SmallMap::new()),
            configured_keys: RefCell::new(SmallMap::new()),
            claimed_keys: RefCell::new(SmallMap::new()),
            schema: Some(schema.clone()),
        }
    }

    pub fn insert(&self, key: String, value: Value<'v>) {
        self.args.borrow_mut().insert(key, value);
    }

    pub fn contains_key(&self, key: &str) -> bool {
        self.args.borrow().contains_key(key)
    }

    pub fn get(&self, key: &str) -> Option<Value<'v>> {
        self.args.borrow().get(key).cloned()
    }

    /// Snapshot of the current `(name, value)` pairs.
    pub fn entries(&self) -> Vec<(String, Value<'v>)> {
        self.args
            .borrow()
            .iter()
            .map(|(k, v)| (k.clone(), *v))
            .collect()
    }

    /// Mark `key` as having been supplied on the CLI for the current
    /// invocation. Idempotent. See `is_explicit_key`.
    pub fn mark_explicit(&self, key: String) {
        self.explicit_cli_keys.borrow_mut().insert(key, ());
    }

    /// Return `true` iff `key` was marked explicit during the runtime
    /// merge (i.e. clap saw it as `ValueSource::CommandLine`).
    pub fn is_explicit_key(&self, key: &str) -> bool {
        self.explicit_cli_keys.borrow().contains_key(key)
    }

    /// Mark `key` as assigned by a `config.axl` for the current invocation.
    /// Idempotent. See `is_configured_key`.
    pub fn mark_configured(&self, key: String) {
        self.configured_keys.borrow_mut().entry(key).or_insert(None);
    }

    /// Mark `key` as assigned `value` by a `config.axl`. See
    /// `configured_value`.
    pub fn record_configured(&self, key: String, value: Value<'v>) {
        self.configured_keys.borrow_mut().insert(key, Some(value));
    }

    /// The value a `config.axl` assigned `key`, recorded during the runtime
    /// merge whether or not the CLI then beat it; `None` when config did not.
    pub fn configured_value(&self, key: &str) -> Option<Value<'v>> {
        self.configured_keys.borrow().get(key).cloned().flatten()
    }

    /// Return `true` iff `key` was marked configured during the runtime merge
    /// (a `config.axl` assigned it), whatever the CLI did with it.
    pub fn is_configured_key(&self, key: &str) -> bool {
        self.configured_keys.borrow().contains_key(key)
    }

    /// Take responsibility for `key`, returning its value.
    ///
    /// What is taken is ownership of acting on the value, not the value itself,
    /// which stays in place. Backs the `claim` Starlark method, whose doc
    /// carries the contract; `unclaimed_passthrough` is where it is enforced.
    pub fn claim(&self, key: &str) -> Option<Value<'v>> {
        self.claimed_keys.borrow_mut().insert(key.to_owned(), ());
        self.get(key)
    }

    /// Return `true` iff [`Arguments::claim`] was called for `key`.
    pub fn is_claimed_key(&self, key: &str) -> bool {
        self.claimed_keys.borrow().contains_key(key)
    }

    /// Each value in this config-time store that no longer passes its arg's
    /// [`Arg::check_value`], described for a message. `set_attr` checks every
    /// assignment, but a list mutated in place afterwards
    /// (`ctx.tasks["k"].args.items.append(x)`) is not, so the runtime checks
    /// the stores again once every config has run. Empty for the runtime-args
    /// store, which has no schema.
    pub fn type_mismatches(&self) -> Vec<String> {
        let Some(schema) = &self.schema else {
            return vec![];
        };
        self.args
            .borrow()
            .iter()
            .filter_map(|(name, value)| {
                schema
                    .get(name)
                    .and_then(|arg| arg.check_value(name, *value).err())
                    .map(|e| e.to_string())
            })
            .collect()
    }

    pub fn alloc_list<L>(items: L) -> AllocList<L> {
        AllocList(items)
    }
}

unsafe impl<'v> Trace<'v> for Arguments<'v> {
    fn trace(&mut self, tracer: &Tracer<'v>) {
        for (_, v) in self.args.get_mut().iter_mut() {
            v.trace(tracer);
        }
        for (_, v) in self.configured_keys.get_mut().iter_mut() {
            if let Some(v) = v {
                v.trace(tracer);
            }
        }
    }
}

#[starlark_value(type = "Arguments")]
impl<'v> StarlarkValue<'v> for Arguments<'v> {
    fn get_attr(&self, key: &str, _heap: Heap<'v>) -> Option<Value<'v>> {
        self.args.borrow().get(key).cloned()
    }

    /// The names Starlark suggests from when an attribute read misses: the
    /// args set here and, on the config-time store, every declared one.
    fn dir_attr(&self) -> Vec<String> {
        let mut names: Vec<String> = self.args.borrow().keys().cloned().collect();
        if let Some(valid) = &self.schema {
            names.extend(
                valid
                    .keys()
                    .filter(|k| !self.args.borrow().contains_key(*k))
                    .cloned(),
            );
        }
        names
    }

    fn set_attr(&self, attribute: &str, value: Value<'v>) -> starlark::Result<()> {
        let value = if let Some(valid) = &self.schema {
            let Some(arg) = valid.get(attribute) else {
                let mut names: Vec<&str> = valid.keys().map(String::as_str).collect();
                names.sort_unstable();
                let known = if names.is_empty() {
                    "(none)".to_owned()
                } else {
                    names.join(", ")
                };
                return Err(starlark::Error::new_other(anyhow::anyhow!(
                    "no such arg `{attribute}`{}",
                    crate::suggest::did_you_mean_then(
                        attribute,
                        names,
                        "; ",
                        &format!("valid args are: {known}")
                    )
                )));
            };
            arg.check_value(attribute, value)
                .map_err(starlark::Error::new_other)?
        } else {
            value
        };
        self.insert(attribute.to_owned(), value);
        Ok(())
    }

    fn get_methods() -> Option<&'static Methods> {
        static RES: MethodsStatic = MethodsStatic::new("arguments_methods", arguments_methods);
        Some(RES.methods())
    }
}

impl<'v> values::AllocValue<'v> for Arguments<'v> {
    fn alloc_value(self, heap: Heap<'v>) -> Value<'v> {
        heap.alloc_complex(self)
    }
}

impl<'v> values::Freeze for Arguments<'v> {
    type Frozen = FrozenArguments;
    fn freeze(self, freezer: &values::Freezer) -> values::FreezeResult<Self::Frozen> {
        let inner = self.args.into_inner();
        let mut frozen = SmallMap::with_capacity(inner.len());
        for (k, v) in inner.into_iter() {
            frozen.insert(k, v.freeze(freezer)?);
        }
        Ok(FrozenArguments {
            args: frozen,
            explicit_cli_keys: self.explicit_cli_keys.into_inner(),
        })
        // `claimed_keys` and `configured_keys` are deliberately not carried
        // over: both are per-invocation records the runtime reads back off the
        // live store before it freezes anything.
    }
}

#[derive(Debug, Display, ProvidesStaticType, NoSerialize, Allocative)]
#[display("<Arguments {args:?}>")]
pub struct FrozenArguments {
    #[allocative(skip)]
    args: SmallMap<String, values::FrozenValue>,
    #[allocative(skip)]
    explicit_cli_keys: SmallMap<String, ()>,
}

starlark_simple_value!(FrozenArguments);

impl FrozenArguments {
    pub fn get(&self, key: &str) -> Option<values::FrozenValue> {
        self.args.get(key).copied()
    }

    pub fn contains_key(&self, key: &str) -> bool {
        self.args.contains_key(key)
    }

    pub fn is_explicit_key(&self, key: &str) -> bool {
        self.explicit_cli_keys.contains_key(key)
    }
}

#[starlark_value(type = "Arguments")]
impl<'v> StarlarkValue<'v> for FrozenArguments {
    type Canonical = Arguments<'v>;

    fn get_attr(&self, key: &str, _heap: Heap<'v>) -> Option<Value<'v>> {
        self.args.get(key).map(|v| v.to_value())
    }

    fn dir_attr(&self) -> Vec<String> {
        self.args.keys().cloned().collect()
    }

    fn get_methods() -> Option<&'static Methods> {
        static RES: MethodsStatic = MethodsStatic::new("arguments_methods", arguments_methods);
        Some(RES.methods())
    }
}

#[starlark_module]
fn arguments_methods(builder: &mut MethodsBuilder) {
    /// Return `True` iff the user passed `--<name>=...` (or its short
    /// form) on the CLI for the current invocation.
    ///
    /// Returns `False` for args that were resolved from the task's
    /// default, an alias's overridden default, or a `config.axl`
    /// override — anything that wasn't typed at the command line.
    ///
    /// Used by repro / fix command builders to skip echoing flags
    /// whose values would just reproduce the task's default. The
    /// developer copying the rendered repro gets back exactly what
    /// they (or CI) typed.
    fn is_explicit<'v>(
        this: Value<'v>,
        #[starlark(require = pos)] name: &str,
    ) -> anyhow::Result<bool> {
        if let Some(a) = this.downcast_ref::<Arguments>() {
            return Ok(a.is_explicit_key(name));
        }
        if let Some(a) = this.downcast_ref::<FrozenArguments>() {
            return Ok(a.is_explicit_key(name));
        }
        Err(anyhow::anyhow!(
            "is_explicit: expected an Arguments value, got '{}'",
            this.get_type(),
        ))
    }

    /// The value a `config.axl` assigned the arg `name` for this invocation,
    /// even when the command line then replaced it, or `None` when no
    /// `config.axl` assigned it. For an arg whose command-line value should
    /// join the config's instead of replacing it. Always `None` on a frozen
    /// store.
    fn configured<'v>(
        this: Value<'v>,
        #[starlark(require = pos)] name: &str,
    ) -> anyhow::Result<Value<'v>> {
        if let Some(a) = this.downcast_ref::<Arguments>() {
            return Ok(a.configured_value(name).unwrap_or_else(Value::new_none));
        }
        if this.downcast_ref::<FrozenArguments>().is_some() {
            return Ok(Value::new_none());
        }
        Err(anyhow::anyhow!(
            "configured: expected an Arguments value, got '{}'",
            this.get_type(),
        ))
    }

    /// Take responsibility for the arg `name` and return its value, or `[]`
    /// when the task declares no such arg.
    ///
    /// This is how a task reads an `args.passthrough()` bucket. Claiming says
    /// "these flags are mine to act on": after the task returns, the runtime
    /// fails the invocation if any bucket that received routed flags was never
    /// claimed, so an unrecognized flag can never be quietly dropped. Reading
    /// the bucket as a plain attribute (`ctx.args.<name>`) does *not* claim it —
    /// inspecting is not the same as forwarding, and a task is free to look
    /// before deciding.
    ///
    /// Claiming an arg that is not a passthrough is harmless and does nothing.
    fn claim<'v>(
        this: Value<'v>,
        #[starlark(require = pos)] name: &str,
        heap: Heap<'v>,
    ) -> anyhow::Result<Value<'v>> {
        let empty = || heap.alloc(AllocList(Vec::<Value<'v>>::new()));
        if let Some(a) = this.downcast_ref::<Arguments>() {
            return Ok(a.claim(name).unwrap_or_else(empty));
        }
        // The frozen store is the config-time role, which has no routed flags to
        // claim; answer consistently rather than erroring on a shared helper.
        if let Some(a) = this.downcast_ref::<FrozenArguments>() {
            return Ok(a.get(name).map(|v| v.to_value()).unwrap_or_else(empty));
        }
        Err(anyhow::anyhow!(
            "claim: expected an Arguments value, got '{}'",
            this.get_type(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use starlark::environment::Module;

    #[test]
    fn explicit_keys_default_to_unset() {
        let args = Arguments::new();
        assert!(!args.is_explicit_key("anything"));
        assert!(!args.is_explicit_key(""));
    }

    #[test]
    fn marked_keys_report_explicit() {
        let args = Arguments::new();
        args.mark_explicit("scope".to_string());
        args.mark_explicit("formatter_target".to_string());
        assert!(args.is_explicit_key("scope"));
        assert!(args.is_explicit_key("formatter_target"));
        assert!(!args.is_explicit_key("ignore_patterns"));
    }

    #[test]
    fn configured_keys_are_apart_from_explicit_ones() {
        let args = Arguments::new();
        args.mark_configured("template_preset".to_string());
        assert!(args.is_configured_key("template_preset"));
        assert!(!args.is_explicit_key("template_preset"));
        args.mark_explicit("templates".to_string());
        assert!(!args.is_configured_key("templates"));
    }

    #[test]
    fn a_configured_value_is_kept_beside_the_merged_one() {
        Module::with_temp_heap(|module| {
            let heap = module.heap();
            let args = Arguments::new();
            args.insert("silence".into(), heap.alloc("from-flag"));
            args.record_configured("silence".into(), heap.alloc("from-config"));
            args.mark_configured("silence".into());
            assert!(args.is_configured_key("silence"));
            assert_eq!(
                args.configured_value("silence")
                    .and_then(|v| v.unpack_str()),
                Some("from-config")
            );
            assert_eq!(
                args.get("silence").and_then(|v| v.unpack_str()),
                Some("from-flag")
            );
            args.mark_configured("other".into());
            assert!(args.configured_value("other").is_none());
            assert!(args.configured_value("unset").is_none());
        });
    }

    #[test]
    fn mark_explicit_is_idempotent() {
        let args = Arguments::new();
        args.mark_explicit("scope".to_string());
        args.mark_explicit("scope".to_string());
        assert!(args.is_explicit_key("scope"));
    }

    /// A permissive (runtime-args) store accepts any attribute name — this is
    /// how `merge_args` populates `ctx.args` with resolved values.
    #[test]
    fn set_attr_permissive_accepts_unknown() {
        Module::with_temp_heap(|module| {
            let v = module.heap().alloc(true);
            let args = Arguments::new();
            args.set_attr("anything_at_all", v)
                .expect("permissive store should accept any name");
            assert!(args.contains_key("anything_at_all"));
        });
    }

    fn bool_schema(names: &[&str]) -> SmallMap<String, Arg> {
        names
            .iter()
            .map(|n| {
                (
                    (*n).to_owned(),
                    Arg::Boolean {
                        required: false,
                        default: false,
                        short: None,
                        long: None,
                        description: None,
                        config_only: false,
                    },
                )
            })
            .collect()
    }

    /// A schema-checked (config-time override) store accepts a declared arg…
    #[test]
    fn set_attr_schema_accepts_known() {
        Module::with_temp_heap(|module| {
            let v = module.heap().alloc(true);
            let args = Arguments::with_schema(&bool_schema(&["warn_not_runnable", "query"]));
            args.set_attr("warn_not_runnable", v)
                .expect("declared arg should be accepted");
            assert!(args.contains_key("warn_not_runnable"));
        });
    }

    /// …and rejects a typo, naming the valid args. This is the regression test
    /// for the silent `ctx.tasks["delivery"].args.warm_not_runnable = True`
    /// no-op: an undeclared arg name must error rather than write a junk key.
    #[test]
    fn set_attr_schema_rejects_unknown() {
        Module::with_temp_heap(|module| {
            let v = module.heap().alloc(true);
            let args = Arguments::with_schema(&bool_schema(&["warn_not_runnable", "query"]));
            let err = args
                .set_attr("warm_not_runnable", v)
                .expect_err("typo'd arg name must be rejected");
            let msg = err.to_string();
            assert!(
                msg.contains("warm_not_runnable"),
                "names the bad key: {msg}"
            );
            assert!(msg.contains("warn_not_runnable"), "lists valid args: {msg}");
            assert!(
                msg.contains(r#"; did you mean "warn_not_runnable"? Valid args are: "#),
                "suggests the near miss: {msg}"
            );
            let far = args.set_attr("verbose", v).unwrap_err().to_string();
            assert!(!far.contains("did you mean"), "{far}");
            assert!(
                !args.contains_key("warm_not_runnable"),
                "junk key not written"
            );
        });
    }

    /// …and rejects a value of the wrong type, leaving nothing written.
    #[test]
    fn set_attr_schema_rejects_wrong_type() {
        Module::with_temp_heap(|module| {
            let v = module.heap().alloc("yes");
            let args = Arguments::with_schema(&bool_schema(&["warn_not_runnable"]));
            let msg = args
                .set_attr("warn_not_runnable", v)
                .expect_err("a string for a boolean arg must be rejected")
                .to_string();
            assert!(
                msg.contains(r#"arg "warn_not_runnable": expected boolean, got 'string'"#),
                "{msg}"
            );
            assert!(!args.contains_key("warn_not_runnable"));
        });
    }
}
