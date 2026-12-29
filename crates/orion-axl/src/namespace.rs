//! The `generate` namespace a language loads with
//! `load("@aspect//generate/api.axl", "generate")`: the language and kind constructors,
//! directive schemas, source matchers, extractor records, `generate.glob`, the
//! placeholder and index record types, the expression values `generate.Select`
//! and `generate.Glob`, `generate.has`, and the callback ctx, view
//! and driver types for annotations (`generate.ConfigureContext`,
//! `generate.GenerateRulesContext`, `generate.FixContext`, `generate.RuleContext`,
//! `generate.LifecycleContext`, `generate.Source`, `generate.Targets`,
//! `generate.BuildFile`, `generate.Rule`, `generate.Load`, `generate.Expr`, `generate.Run`,
//! `generate.Dir`), `generate.data_file` with its type `generate.DataFile`, and
//! `generate.go_quote`. The record constructors (`generate.Import`, `generate.ImportSpec`,
//! `generate.FindResult`, ...) are types too.
//!
//! Every constructor validates its arguments, so a mistake fails at the
//! extension's own line when its module loads rather than later in a run.

use starlark::environment::GlobalsBuilder;
use starlark::eval::Evaluator;
use starlark::starlark_module;
use starlark::values::dict::UnpackDictEntries;
use starlark::values::list::UnpackList;
use starlark::values::list_or_tuple::UnpackListOrTuple;
use starlark::values::none::NoneOr;
use starlark::values::starlark_value_as_type::StarlarkValueAsType;
use starlark::values::typing::StarlarkCallable;
use starlark::values::{Value, ValueLike};

use crate::data_file::DataFile;
use crate::driver::{Dir, Run};
use crate::generate::{AttrValue, GenerateRulesContext, GlobAttr, Source, Targets, attr_value};
use crate::hooks::{ConfigureContext, FixContext, LifecycleContext, RuleContext};
use crate::language::{Hook, Language, LanguageData, new_language};
use crate::select::{GlobValue, SelectValue};
use crate::values::{
    DirectiveSpec, DirectiveType, ExtractSpec, FindResult, Import, ImportSpec, Indexed, KindSpec,
    SelectMerge, SourceMatcher, Symbol, lang_name,
};
use crate::view::{BuildFile, ExprValue, Load, Rule};

/// Add the `generate` namespace to `globals`.
pub fn register(globals: &mut GlobalsBuilder) {
    globals.namespace("generate", |g| {
        generate_members(g);
        g.namespace("directive", directive_members);
        g.namespace("match", match_members);
        g.namespace("extract", extract_members);
        g.namespace("glob", glob_members);
    });
}

fn strings(list: UnpackList<String>) -> Vec<String> {
    list.items
}

fn non_empty_args(what: &str, args: UnpackListOrTuple<String>) -> anyhow::Result<Vec<String>> {
    if args.items.is_empty() {
        anyhow::bail!("{what} takes at least one argument");
    }
    if let Some(empty) = args.items.iter().find(|a| a.is_empty()) {
        anyhow::bail!("{what}: {empty:?} is empty");
    }
    Ok(args.items)
}

/// The matcher of source group `group`: one `generate.match.*` value, or a
/// non-empty list of them, which claims the files any of them claims.
fn source_matcher(group: &str, v: Value) -> anyhow::Result<SourceMatcher> {
    if let Some(m) = v.downcast_ref::<SourceMatcher>() {
        return Ok(m.clone());
    }
    let not_matcher = |v: Value| {
        anyhow::anyhow!(
            "generate.language: sources[{group:?}] must be a generate.match value or a list of them, not {}",
            v.get_type()
        )
    };
    let items = starlark::values::list::ListRef::from_value(v).ok_or_else(|| not_matcher(v))?;
    if items.is_empty() {
        anyhow::bail!("generate.language: sources[{group:?}] is an empty list");
    }
    let matchers = items
        .iter()
        .map(|i| {
            i.downcast_ref::<SourceMatcher>()
                .cloned()
                .ok_or_else(|| not_matcher(i))
        })
        .collect::<anyhow::Result<_>>()?;
    Ok(SourceMatcher::Any(matchers))
}

#[starlark_module]
fn generate_members(builder: &mut GlobalsBuilder) {
    const GenerateRulesContext: StarlarkValueAsType<GenerateRulesContext> =
        StarlarkValueAsType::new();
    const Source: StarlarkValueAsType<Source> = StarlarkValueAsType::new();
    const Targets: StarlarkValueAsType<Targets> = StarlarkValueAsType::new();
    const ConfigureContext: StarlarkValueAsType<ConfigureContext> = StarlarkValueAsType::new();
    const RuleContext: StarlarkValueAsType<RuleContext> = StarlarkValueAsType::new();
    const FixContext: StarlarkValueAsType<FixContext> = StarlarkValueAsType::new();
    const LifecycleContext: StarlarkValueAsType<LifecycleContext> = StarlarkValueAsType::new();
    const BuildFile: StarlarkValueAsType<BuildFile> = StarlarkValueAsType::new();
    const Rule: StarlarkValueAsType<Rule> = StarlarkValueAsType::new();
    const Load: StarlarkValueAsType<Load> = StarlarkValueAsType::new();
    const Expr: StarlarkValueAsType<ExprValue> = StarlarkValueAsType::new();
    const Run: StarlarkValueAsType<Run> = StarlarkValueAsType::new();
    const Dir: StarlarkValueAsType<Dir> = StarlarkValueAsType::new();
    const DataFile: StarlarkValueAsType<DataFile> = StarlarkValueAsType::new();

    /// Declare a language extension. `api` is the extension API version the
    /// extension is written against; every callback is optional:
    /// `configure(ctx)`, `fix(ctx)`, `generate_rules(ctx)`, `imports(ctx, rule)`,
    /// `resolve(ctx, rule)`, `skip(ctx, imp)`, `find(ctx, lang, imp)`,
    /// `fallback(ctx, imp)`, `on_start(ctx)`, `on_resolve(ctx)` and
    /// `on_finish(ctx)`. `generates_globs` declares that `generate_rules` sets
    /// attributes the language's kinds merge to `generate.Glob` values, which
    /// it may do only then; the first run over the whole repository with
    /// such a language switches the repository to generator-owned globs.
    /// `gazelle_resolution` declares a language that mirrors a Gazelle
    /// language: a `resolve` or `resolve_regexp` directive answers its
    /// imports only when it names the language as the resolving one, where
    /// by default it also answers when it names `orion` or the import's own
    /// language, as aspect-gazelle's orion host matched them; and another
    /// language's `ctx.find` reads the rules it indexes only when it names
    /// it as `provider`, where by default every lookup reads them; and a rule
    /// it generates over an existing rule of its name and of a kind no
    /// language without the flag declares is dropped by the merge, where by
    /// default it fails the run with `<lang>/name-clash`, as aspect-gazelle's
    /// host refused it; and its `# aspect:<name>` switch takes no
    /// `# gazelle:` spelling, which Gazelle's languages do not define.
    /// `index_with_generate_rules` indexes each package the run indexes but
    /// does not update, whose BUILD file has a rule of a kind a language
    /// without `gazelle_resolution` indexes, by calling `generate_rules`
    /// there and keeping only what it provides; it needs `generate_rules`.
    #[allow(clippy::too_many_arguments)]
    fn language<'v>(
        #[starlark(require = named)] name: String,
        #[starlark(require = named)] api: i32,
        #[starlark(require = named, default = UnpackList::default())] kinds: UnpackList<
            &'v KindSpec,
        >,
        #[starlark(require = named, default = UnpackDictEntries::default())]
        directives: UnpackDictEntries<String, &'v DirectiveSpec>,
        #[starlark(require = named, default = UnpackDictEntries::default())]
        sources: UnpackDictEntries<String, Value<'v>>,
        #[starlark(require = named, default = UnpackDictEntries::default())]
        extract: UnpackDictEntries<String, &'v ExtractSpec>,
        #[starlark(require = named, default = NoneOr::None)] configure: NoneOr<
            StarlarkCallable<'v>,
        >,
        #[starlark(require = named, default = NoneOr::None)] fix: NoneOr<StarlarkCallable<'v>>,
        #[starlark(require = named, default = NoneOr::None)] generate_rules: NoneOr<
            StarlarkCallable<'v>,
        >,
        #[starlark(require = named, default = NoneOr::None)] imports: NoneOr<StarlarkCallable<'v>>,
        #[starlark(require = named, default = NoneOr::None)] resolve: NoneOr<StarlarkCallable<'v>>,
        #[starlark(require = named, default = NoneOr::None)] skip: NoneOr<StarlarkCallable<'v>>,
        #[starlark(require = named, default = NoneOr::None)] find: NoneOr<StarlarkCallable<'v>>,
        #[starlark(require = named, default = NoneOr::None)] fallback: NoneOr<StarlarkCallable<'v>>,
        #[starlark(require = named, default = NoneOr::None)] on_start: NoneOr<StarlarkCallable<'v>>,
        #[starlark(require = named, default = NoneOr::None)] on_resolve: NoneOr<
            StarlarkCallable<'v>,
        >,
        #[starlark(require = named, default = NoneOr::None)] on_finish: NoneOr<
            StarlarkCallable<'v>,
        >,
        #[starlark(require = named, default = false)] generates_globs: bool,
        #[starlark(require = named, default = false)] gazelle_resolution: bool,
        #[starlark(require = named, default = false)] index_with_generate_rules: bool,
    ) -> anyhow::Result<Language<'v>> {
        if index_with_generate_rules && generate_rules.is_none() {
            anyhow::bail!(
                "language {name:?}: index_with_generate_rules = True needs a generate_rules callback"
            );
        }
        let data = LanguageData {
            name,
            api,
            kinds: kinds.items.into_iter().cloned().collect(),
            directives: directives
                .entries
                .into_iter()
                .map(|(k, v)| (k, v.clone()))
                .collect(),
            sources: sources
                .entries
                .into_iter()
                .map(|(k, v)| source_matcher(&k, v).map(|m| (k, m)))
                .collect::<anyhow::Result<_>>()?,
            extract: extract
                .entries
                .into_iter()
                .map(|(k, v)| (k, v.clone()))
                .collect(),
            generates_globs,
            gazelle_resolution,
            index_with_generate_rules,
        };
        let hooks = [
            configure,
            fix,
            generate_rules,
            imports,
            resolve,
            skip,
            find,
            fallback,
            on_start,
            on_resolve,
            on_finish,
        ]
        .into_iter()
        .zip(Hook::ALL)
        .filter_map(|(callback, hook)| callback.into_option().map(|c| (hook, c.0)))
        .collect();
        new_language(data, hooks)
    }

    /// Declare how merging treats a generated rule kind, as Gazelle's
    /// `KindInfo` does. `workspace_repo` names the repository the module of
    /// `loaded_from` is loaded from when `MODULE.bazel` gives it no apparent
    /// name, as a language's `ApparentLoads` falls back to a WORKSPACE name.
    /// `non_empty` names the attributes that keep a rule the merge empties from
    /// being deleted: with None (the default) such a rule is never deleted, as
    /// with a Gazelle kind whose `NonEmptyAttrs` is nil, and with `[]` it always
    /// is, as with aspect-gazelle's orion kinds declared without them.
    /// `select_merge` says how the resolved value of a `resolve` attribute
    /// merges into the existing one: `"platforms"` (the default) as Gazelle
    /// merges platform strings, selects keyed by OS and architecture;
    /// `"any"` as gazelle_cc merges a list plus one select with keys of any
    /// kind. `qualified_map_kind` lets a `map_kind` key qualify the kind,
    /// `<kind>:<qualifier>`: such a key renames only the rules the language
    /// emits with it as `map_kind_key` (`ctx.targets.add`), and the
    /// meta-resolver reads its replacement's rules as the kind. Gazelle reads
    /// every key as a kind, so a key that qualifies a kind declared without
    /// it maps from a kind no rule has and renames nothing.
    #[allow(clippy::too_many_arguments)]
    fn kind(
        #[starlark(require = named)] name: String,
        #[starlark(require = named, default = NoneOr::None)] loaded_from: NoneOr<String>,
        #[starlark(require = named, default = NoneOr::None)] workspace_repo: NoneOr<String>,
        #[starlark(require = named, default = false)] match_any: bool,
        #[starlark(require = named, default = UnpackList::default())] match_attrs: UnpackList<
            String,
        >,
        #[starlark(require = named, default = NoneOr::None)] non_empty: NoneOr<UnpackList<String>>,
        #[starlark(require = named, default = UnpackList::default())] mergeable: UnpackList<String>,
        #[starlark(require = named, default = UnpackList::default())] resolve: UnpackList<String>,
        #[starlark(require = named, default = UnpackList::default())] substitute: UnpackList<
            String,
        >,
        #[starlark(require = named, default = "platforms")] select_merge: &str,
        #[starlark(require = named, default = false)] qualified_map_kind: bool,
    ) -> anyhow::Result<KindSpec> {
        if name.is_empty() {
            anyhow::bail!("generate.kind: name is empty");
        }
        let loaded_from = loaded_from.into_option();
        if let Some(label) = &loaded_from
            && (!(label.starts_with('@') || label.starts_with("//")) || !label.ends_with(".bzl"))
        {
            anyhow::bail!(
                "generate.kind `{name}`: loaded_from {label:?} must be a label of a .bzl file, \
                 such as \"@rules_go//go:def.bzl\""
            );
        }
        let workspace_repo = workspace_repo.into_option();
        if let Some(repo) = &workspace_repo {
            if loaded_from.is_none() {
                anyhow::bail!("generate.kind `{name}`: workspace_repo needs loaded_from");
            }
            let repo_char = |c: char| c.is_ascii_alphanumeric() || "_.-".contains(c);
            if repo.is_empty() || !repo.chars().all(repo_char) {
                anyhow::bail!(
                    "generate.kind `{name}`: workspace_repo {repo:?} is not a repository name"
                );
            }
        }
        let select_merge = SelectMerge::parse(select_merge).ok_or_else(|| {
            anyhow::anyhow!("generate.kind `{name}`: select_merge {select_merge:?} is neither \"platforms\" nor \"any\"")
        })?;
        Ok(KindSpec {
            name,
            loaded_from,
            workspace_repo,
            match_any,
            match_attrs: strings(match_attrs),
            non_empty: non_empty.into_option().map(strings),
            mergeable: strings(mergeable),
            resolve: strings(resolve),
            substitute: strings(substitute),
            select_merge,
            qualified_map_kind,
        })
    }

    /// A placeholder for the labels that provide `imp` in language `lang`.
    /// `multiple` takes every rule that provides it; `ancestor` the nearest of
    /// `imp` below the rule's package and each of its ancestors, then `imp`
    /// alone, so the two exclude each other.
    #[allow(non_snake_case)]
    #[starlark(as_type = Import)]
    fn Import(
        #[starlark(require = pos)] lang: String,
        #[starlark(require = pos)] imp: String,
        #[starlark(require = named, default = false)] optional: bool,
        #[starlark(require = named, default = false)] multiple: bool,
        #[starlark(require = named, default = false)] ancestor: bool,
        #[starlark(require = named, default = NoneOr::None)] src: NoneOr<String>,
    ) -> anyhow::Result<Import> {
        if multiple && ancestor {
            anyhow::bail!(
                "generate.Import({lang:?}, {imp:?}): multiple and ancestor exclude each other"
            );
        }
        Ok(Import {
            lang,
            imp,
            optional,
            multiple,
            ancestor,
            src: src.into_option(),
        })
    }

    /// Something a generated rule provides to the index. `file`, a path
    /// relative to the rule's package, is the file `imp` names the rule by:
    /// the rule then provides `imp` only while it holds the file after the
    /// merge, as read from the attributes the rule lists the file in (a
    /// pinned `srcs` may not hold every file the generator chose). A symbol
    /// of no file, such as a Go import path, is always provided.
    /// `ctx.targets.provide` takes no `file`, as no rule holds its files.
    #[allow(non_snake_case)]
    #[starlark(as_type = Symbol)]
    fn Symbol(
        #[starlark(require = pos)] lang: &str,
        #[starlark(require = pos)] imp: String,
        #[starlark(require = named, default = NoneOr::None)] file: NoneOr<String>,
    ) -> anyhow::Result<Symbol> {
        Ok(Symbol {
            lang: lang_name(lang),
            imp,
            file: file.into_option(),
        })
    }

    /// An import of `imp` in language `lang`, as an index key.
    #[allow(non_snake_case)]
    #[starlark(as_type = ImportSpec)]
    fn ImportSpec(
        #[starlark(require = pos)] lang: &str,
        #[starlark(require = pos)] imp: String,
    ) -> anyhow::Result<ImportSpec> {
        Ok(ImportSpec {
            lang: lang_name(lang),
            imp,
        })
    }

    /// What an `imports` callback reports for an existing rule.
    #[allow(non_snake_case)]
    #[starlark(as_type = Indexed)]
    fn Indexed<'v>(
        #[starlark(require = named, default = UnpackList::default())] imports: UnpackList<
            &'v ImportSpec,
        >,
        #[starlark(require = named, default = UnpackList::default())] embeds: UnpackList<String>,
        #[starlark(require = named, default = true)] importable: bool,
    ) -> anyhow::Result<Indexed> {
        Ok(Indexed {
            imports: imports.items.into_iter().cloned().collect(),
            embeds: strings(embeds),
            importable,
        })
    }

    /// One provider a `find` callback reports: the rule's `label`, absolute,
    /// and the labels of the rules it embeds.
    #[allow(non_snake_case)]
    #[starlark(as_type = FindResult)]
    fn FindResult(
        #[starlark(require = pos)] label: String,
        #[starlark(require = named, default = UnpackList::default())] embeds: UnpackList<String>,
    ) -> anyhow::Result<FindResult> {
        Ok(FindResult {
            label,
            embeds: strings(embeds),
            self_import: false,
            lacks: None,
            lacks_in: Vec::new(),
        })
    }

    /// `select(branches)` as an attribute value, a `generate.Select`: each key
    /// a condition label, each value what the attribute takes under it.
    /// Concatenate it with lists and other selects with `+`.
    #[allow(non_snake_case)]
    fn Select<'v>(
        #[starlark(require = pos)] branches: UnpackDictEntries<String, Value<'v>>,
    ) -> anyhow::Result<SelectValue> {
        let entries = branches
            .entries
            .into_iter()
            .map(|(k, v)| {
                Ok((
                    k.clone(),
                    attr_value(v)
                        .map_err(|e| anyhow::anyhow!("generate.Select: key {k:?}: {e}"))?,
                ))
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        Ok(SelectValue(AttrValue::Select(entries)))
    }

    /// `glob(include, exclude = exclude, allow_empty = allow_empty)` as a
    /// whole attribute value, a `generate.Glob`, written with its patterns
    /// sorted and `allow_empty` only when True. `include` must have a
    /// pattern, and every pattern must be one Bazel accepts. An attribute
    /// the language's kinds merge may be set to one only by a language
    /// declared with `generates_globs = True`; how it merges with an
    /// existing value depends on the repository's `glob_ownership`
    /// directive (docs/orion/plan.md, Glob values).
    #[allow(non_snake_case)]
    fn Glob(
        #[starlark(require = pos)] include: UnpackList<String>,
        #[starlark(require = named, default = UnpackList::default())] exclude: UnpackList<String>,
        #[starlark(require = named, default = false)] allow_empty: bool,
    ) -> anyhow::Result<GlobValue> {
        if include.items.is_empty() {
            anyhow::bail!("generate.Glob: include has no pattern");
        }
        use orion_extract::bazel_glob::{validate_exclude, validate_include};
        let include_errors = include.items.iter().map(|p| (p, validate_include(p)));
        let exclude_errors = exclude.items.iter().map(|p| (p, validate_exclude(p)));
        for (p, checked) in include_errors.chain(exclude_errors) {
            if let Err(e) = checked {
                anyhow::bail!("generate.Glob: pattern {p:?}: {e}");
            }
        }
        Ok(GlobValue(AttrValue::Glob(Box::new(GlobAttr {
            patterns: include.items,
            exclude: exclude.items,
            allow_empty,
        }))))
    }

    /// Whether this CLI provides the optional capability `feature`.
    fn has(#[starlark(require = pos)] feature: &str) -> anyhow::Result<bool> {
        Ok(crate::api::has(feature))
    }

    /// Go's `strconv.Quote(s)`, as a reference generator's `%q` prints `s`:
    /// Starlark's `%r` escapes every character outside ASCII, where Go keeps
    /// the printable ones. Which characters are printable follows the
    /// Unicode version of the Go release the reference is built with:
    /// `"15.0.0"`, the default, for Gazelle v2 and its plugins, `"17.0.0"`
    /// for aspect-gazelle.
    fn go_quote(
        #[starlark(require = pos)] s: &str,
        #[starlark(require = named, default = "15.0.0")] unicode: &str,
    ) -> anyhow::Result<String> {
        let unicode = crate::go_quote::Unicode::parse(unicode).map_err(anyhow::Error::msg)?;
        Ok(crate::go_quote::quote(s, unicode))
    }

    /// A data file of the extension's module, called when the module loads:
    /// `./x` and `../x` from the loading file's directory, other paths from
    /// the module root. The file must exist; it is read only when a callback
    /// first calls the value's `json()`, which decodes it as `json.decode`
    /// does and shares the frozen result with every later call.
    fn data_file<'v>(
        #[starlark(require = pos)] path: &str,
        eval: &mut Evaluator<'v, '_, '_>,
    ) -> anyhow::Result<DataFile> {
        crate::data_file::declare(path, eval)
    }
}

/// Path globs with doublestar semantics (bmatcuk/doublestar v4): `*`, `?`,
/// `**` as a whole segment, classes, `{a,b}` alternatives and `\` escapes.
#[starlark_module]
fn glob_members(builder: &mut GlobalsBuilder) {
    /// Whether `path` matches `pattern`; a malformed pattern matches nothing.
    fn matches(
        #[starlark(require = pos)] pattern: &str,
        #[starlark(require = pos)] path: &str,
    ) -> anyhow::Result<bool> {
        Ok(orion_extract::glob::validate(pattern).is_ok()
            && orion_extract::glob::matches(pattern, path))
    }

    /// Whether `pattern` is well formed.
    fn valid(#[starlark(require = pos)] pattern: &str) -> anyhow::Result<bool> {
        Ok(orion_extract::glob::validate(pattern).is_ok())
    }
}

fn spec(ty: DirectiveType, gazelle_prefix: bool) -> DirectiveSpec {
    DirectiveSpec { ty, gazelle_prefix }
}

/// Each constructor takes `gazelle_prefix`: `True` for a directive a
/// reference generator defines (Gazelle and its languages, rules_python,
/// bazel-skylib, gazelle_cc, aspect-gazelle), with its name and meaning, so a
/// repository's `# gazelle:` directives keep working. Every directive is read
/// under `# aspect:`; one without `gazelle_prefix` under `# aspect:` alone.
#[starlark_module]
fn directive_members(builder: &mut GlobalsBuilder) {
    /// A directive taking the rest of its line as one value.
    fn string(
        #[starlark(require = named, default = NoneOr::None)] default: NoneOr<String>,
        #[starlark(require = named, default = false)] gazelle_prefix: bool,
    ) -> anyhow::Result<DirectiveSpec> {
        Ok(spec(
            DirectiveType::String {
                default: default.into_option(),
            },
            gazelle_prefix,
        ))
    }

    /// A directive taking whitespace-separated values: exactly `args` of them,
    /// or any number when `args` is None. A `repeated` directive accumulates
    /// across lines; otherwise the last line wins.
    fn list(
        #[starlark(require = named, default = NoneOr::None)] args: NoneOr<i32>,
        #[starlark(require = named, default = false)] repeated: bool,
        #[starlark(require = named, default = false)] gazelle_prefix: bool,
    ) -> anyhow::Result<DirectiveSpec> {
        let args = match args.into_option() {
            None => None,
            Some(n) if n >= 1 => Some(n as u32),
            Some(n) => anyhow::bail!("generate.directive.list: args must be at least 1, got {n}"),
        };
        Ok(spec(DirectiveType::List { args, repeated }, gazelle_prefix))
    }

    /// A directive taking one of `values`.
    fn r#enum(
        #[starlark(require = pos)] values: UnpackList<String>,
        #[starlark(require = named, default = NoneOr::None)] default: NoneOr<String>,
        #[starlark(require = named, default = false)] gazelle_prefix: bool,
    ) -> anyhow::Result<DirectiveSpec> {
        let values = values.items;
        if values.is_empty() {
            anyhow::bail!("generate.directive.enum: values is empty");
        }
        let default = default.into_option();
        if let Some(d) = &default
            && !values.contains(d)
        {
            anyhow::bail!("generate.directive.enum: default {d:?} is not one of {values:?}");
        }
        Ok(spec(
            DirectiveType::Enum { values, default },
            gazelle_prefix,
        ))
    }

    /// A directive taking one value per line, each line's whole value: the
    /// lines of the nearest directory that has any, in file order, else
    /// `default`. A directory's own lines replace the list it inherits.
    fn lines(
        #[starlark(require = named, default = UnpackList::default())] default: UnpackList<String>,
        #[starlark(require = named, default = false)] gazelle_prefix: bool,
    ) -> anyhow::Result<DirectiveSpec> {
        Ok(spec(
            DirectiveType::Lines {
                default: default.items,
            },
            gazelle_prefix,
        ))
    }

    /// A directive taking a boolean. By default it takes Go's
    /// `strconv.ParseBool` spellings (`true`, `True`, `TRUE`, `t`, `T`, `1`
    /// and their false counterparts), and any other value is an error. With
    /// `true_values`, exactly those values are true and any other value is
    /// false, with no error: `true_values = ["true"]` reads the directive as
    /// aspect-gazelle read a `bool` property.
    fn bool(
        #[starlark(require = named, default = false)] default: bool,
        #[starlark(require = named, default = false)] gazelle_prefix: bool,
        #[starlark(require = named, default = NoneOr::None)] true_values: NoneOr<
            UnpackList<String>,
        >,
    ) -> anyhow::Result<DirectiveSpec> {
        let true_values = true_values.into_option().map(strings);
        if true_values.as_ref().is_some_and(Vec::is_empty) {
            anyhow::bail!("generate.directive.bool: true_values is empty");
        }
        Ok(spec(
            DirectiveType::Bool {
                default,
                true_values,
            },
            gazelle_prefix,
        ))
    }

    /// A directive taking a base-10 integer that fits in 64 bits, with an
    /// optional sign; any other value is an error.
    fn int(
        #[starlark(require = named, default = NoneOr::None)] default: NoneOr<i64>,
        #[starlark(require = named, default = false)] gazelle_prefix: bool,
    ) -> anyhow::Result<DirectiveSpec> {
        Ok(spec(
            DirectiveType::Int {
                default: default.into_option(),
            },
            gazelle_prefix,
        ))
    }
}

#[starlark_module]
fn match_members(builder: &mut GlobalsBuilder) {
    /// Files whose name ends with one of `extensions`, each written with its
    /// dot, such as `".go"`.
    fn extensions(
        #[starlark(args)] extensions: UnpackListOrTuple<String>,
    ) -> anyhow::Result<SourceMatcher> {
        let extensions = non_empty_args("generate.match.extensions", extensions)?;
        if let Some(bad) = extensions.iter().find(|e| !e.starts_with('.')) {
            anyhow::bail!("generate.match.extensions: {bad:?} must start with `.`");
        }
        Ok(SourceMatcher::Extensions(extensions))
    }

    /// Files with exactly one of these base names.
    fn files(#[starlark(args)] names: UnpackListOrTuple<String>) -> anyhow::Result<SourceMatcher> {
        let names = non_empty_args("generate.match.files", names)?;
        if let Some(bad) = names.iter().find(|n| n.contains('/')) {
            anyhow::bail!("generate.match.files: {bad:?} must be a base name, without `/`");
        }
        Ok(SourceMatcher::Files(names))
    }

    /// Files whose path relative to the directory matches one of `patterns`
    /// and none of `exclude`, doublestar globs as `generate.glob` matches them.
    /// A malformed pattern fails where the extension declares it.
    fn globs(
        #[starlark(args)] patterns: UnpackListOrTuple<String>,
        #[starlark(require = named, default = UnpackList::default())] exclude: UnpackList<String>,
    ) -> anyhow::Result<SourceMatcher> {
        let patterns = non_empty_args("generate.match.globs", patterns)?;
        for p in patterns.iter().chain(&exclude.items) {
            orion_extract::glob::validate(p).map_err(|e| {
                anyhow::anyhow!("generate.match.globs: {p:?} is not a valid glob: {e}")
            })?;
        }
        Ok(SourceMatcher::Globs {
            patterns,
            exclude: exclude.items,
        })
    }

    /// Files at exactly these paths relative to the directory, such as
    /// `"config.json"` or `"sub/config.json"`.
    fn paths(#[starlark(args)] paths: UnpackListOrTuple<String>) -> anyhow::Result<SourceMatcher> {
        let paths = non_empty_args("generate.match.paths", paths)?;
        if let Some(bad) = paths
            .iter()
            .find(|p| p.split('/').any(|s| s.is_empty() || s == "." || s == ".."))
        {
            anyhow::bail!(
                "generate.match.paths: {bad:?} must be a path relative to the directory, without empty, `.` or `..` parts"
            );
        }
        Ok(SourceMatcher::Paths(paths))
    }
}

/// An extraction of `kind` with `args`, checked against the registry so an
/// unknown kind, a bad query or a bad filter fails where the extension
/// declares it.
fn extraction(
    kind: &str,
    args: Vec<String>,
    filter: NoneOr<String>,
    prefilter: NoneOr<String>,
) -> anyhow::Result<ExtractSpec> {
    if args.iter().any(String::is_empty) {
        anyhow::bail!("generate.extract.{kind}: the query is empty");
    }
    let spec = orion_extract::Spec {
        kind: kind.to_owned(),
        args,
        filter: filter.into_option(),
        prefilter: prefilter.into_option(),
    };
    orion_extract::Registry::builtin()
        .compile(&spec)
        .map_err(anyhow::Error::msg)?;
    Ok(ExtractSpec { spec })
}

/// Each constructor takes `filter`, a glob a file's path relative to its
/// package must match (`*.json` matches the package's own files, `**/*.json`
/// those of its subdirectories too), and the query kinds take `prefilter`,
/// text a file must contain. A kind this CLI's extraction registry does not
/// have fails when the extension loads.
#[starlark_module]
fn extract_members(builder: &mut GlobalsBuilder) {
    /// Go's package clause, imports, build constraints, cgo directives and
    /// `go:embed` patterns.
    fn go_file(
        #[starlark(require = named, default = NoneOr::None)] filter: NoneOr<String>,
    ) -> anyhow::Result<ExtractSpec> {
        extraction("go_file", Vec::new(), filter, NoneOr::None)
    }

    /// What gazelle_cc reads from a C or C++ file: a struct with
    /// `includes` (each with `path`, `system` and `line`), `directives` (the
    /// `#include`, `#define`, `#undef` and `#if` tree, conditions as
    /// expression structs), `has_main` and `errors`.
    fn c_preprocess(
        #[starlark(require = named, default = NoneOr::None)] filter: NoneOr<String>,
    ) -> anyhow::Result<ExtractSpec> {
        extraction("c_preprocess", Vec::new(), filter, NoneOr::None)
    }

    /// A JavaScript or TypeScript module's imports, as aspect-gazelle's oxc
    /// extractor reads them, parsed as the type its path names: a struct
    /// with `imports`, `jsx_imports`, `url_imports`, `modules` (`declare
    /// module` names) and `errors` (syntax errors).
    fn js_module(
        #[starlark(require = named, default = NoneOr::None)] filter: NoneOr<String>,
    ) -> anyhow::Result<ExtractSpec> {
        extraction("js_module", Vec::new(), filter, NoneOr::None)
    }

    /// A JSON document that may hold comments and trailing commas, as
    /// aspect-gazelle reads `tsconfig.json`: a struct with `value` (the
    /// document, or None) and `error` (why it does not parse, or `""`).
    fn jsonc(
        #[starlark(require = named, default = NoneOr::None)] filter: NoneOr<String>,
    ) -> anyhow::Result<ExtractSpec> {
        extraction("jsonc", Vec::new(), filter, NoneOr::None)
    }

    /// A strict JSON document, as Go's `encoding/json` accepts one: a struct
    /// with `value` (the document, or None; each object a struct whose
    /// `entries` are its `[key, value]` pairs in file order, a repeated key's
    /// every occurrence included, and each number that is not a 64-bit signed
    /// integer a struct whose `number` is its text) and `error` (why it does
    /// not parse, or `""`).
    fn json_document(
        #[starlark(require = named, default = NoneOr::None)] filter: NoneOr<String>,
    ) -> anyhow::Result<ExtractSpec> {
        extraction("json_document", Vec::new(), filter, NoneOr::None)
    }

    /// A YAML file's first document: a struct with `value` (dicts, lists,
    /// scalars, and None for a null or for a file that does not parse) and
    /// `error` (why it does not parse, or `""`). Scalars are their text, as
    /// Go's `yaml.v2` decodes them into string fields; with `typed = True`
    /// they take YAML 1.2's core types as aspect-gazelle's `YamlQuery` gives
    /// them: None, bools, ints, floats and strings.
    fn yaml_document(
        #[starlark(require = named, default = NoneOr::None)] filter: NoneOr<String>,
        #[starlark(require = named, default = false)] typed: bool,
    ) -> anyhow::Result<ExtractSpec> {
        let mode = if typed { "typed" } else { "strings" };
        extraction("yaml_document", vec![mode.to_owned()], filter, NoneOr::None)
    }

    /// A TOML file, untyped: a struct with `value` (tables as dicts with
    /// their keys sorted, arrays as lists, strings, ints and bools as they
    /// are, floats and dates as their text, and None for a file that does
    /// not parse) and `error` (why it does not parse, or `""`).
    fn toml_document(
        #[starlark(require = named, default = NoneOr::None)] filter: NoneOr<String>,
    ) -> anyhow::Result<ExtractSpec> {
        extraction("toml_document", Vec::new(), filter, NoneOr::None)
    }

    /// A pnpm lockfile's projects: a struct with `projects` (a dict of
    /// project directory to a dict of package name to version) and `error`
    /// (why the lockfile cannot be read, or `""`).
    fn pnpm_lock(
        #[starlark(require = named, default = NoneOr::None)] filter: NoneOr<String>,
    ) -> anyhow::Result<ExtractSpec> {
        extraction("pnpm_lock", Vec::new(), filter, NoneOr::None)
    }

    /// A proto file's package, imports, string options, and the services,
    /// messages and enums it declares, as Gazelle reads them: a struct with
    /// `package`, `imports` (sorted), `options` (each with `key` and
    /// `value`), `has_services`, `services`, `messages` and `enums`.
    fn proto_file(
        #[starlark(require = named, default = NoneOr::None)] filter: NoneOr<String>,
    ) -> anyhow::Result<ExtractSpec> {
        extraction("proto_file", Vec::new(), filter, NoneOr::None)
    }

    /// A Python module's imports, main detection and comments, as
    /// rules_python's Gazelle plugin reads them over the shared `python`
    /// grammar: a struct with `modules` (each with `name`, `lineno`,
    /// `from_module` and `type_checking_only`), `comments`, `has_main` and
    /// `has_error`.
    fn python_module(
        #[starlark(require = named, default = NoneOr::None)] filter: NoneOr<String>,
    ) -> anyhow::Result<ExtractSpec> {
        extraction("python_module", Vec::new(), filter, NoneOr::None)
    }

    /// A Kotlin file's package, imports and main detection, as
    /// aspect-gazelle's Kotlin language reads them over the shared `kotlin`
    /// grammar: a struct with `package` (or `""`), `imports` (each with
    /// `name`, `star` and `alias`), `has_main`, `top_level` (the names of
    /// its top-level declarations) and `errors`.
    fn kotlin_file(
        #[starlark(require = named, default = NoneOr::None)] filter: NoneOr<String>,
    ) -> anyhow::Result<ExtractSpec> {
        extraction("kotlin_file", Vec::new(), filter, NoneOr::None)
    }

    /// A Starlark file's top-level `load` statements, as buildtools parses
    /// them with the run's formatting profile: a struct with `loads` (in file order, each with `module`,
    /// `symbols`, the names loaded from it, and `names`, the names bound)
    /// and `error` (the parse error, with no loads, or `""`).
    fn starlark_loads(
        #[starlark(require = named, default = NoneOr::None)] filter: NoneOr<String>,
    ) -> anyhow::Result<ExtractSpec> {
        extraction("starlark_loads", Vec::new(), filter, NoneOr::None)
    }

    /// Every match of a tree-sitter `query` over the file parsed with
    /// `grammar`, one of the CLI's shared grammars (`go`, `python`, `tsx`,
    /// ...), whose parse every extraction of the file shares. Each match is a
    /// struct with `pattern` (the index of the query pattern) and `captures`,
    /// a dict from capture name to the nodes captured, each a struct with
    /// `kind`, `text`, `line`, `column`, `end_line` and `end_column` (1-based,
    /// columns in bytes). Text predicates (`#eq?`, `#match?`, `#any-of?`)
    /// filter matches.
    fn ast(
        grammar: String,
        query: String,
        #[starlark(require = named, default = NoneOr::None)] filter: NoneOr<String>,
        #[starlark(require = named, default = NoneOr::None)] prefilter: NoneOr<String>,
    ) -> anyhow::Result<ExtractSpec> {
        extraction("ast", vec![grammar, query], filter, prefilter)
    }

    /// Every match of a regular expression (Rust `regex` syntax, `^` and `$`
    /// at line boundaries), each a struct with `text`, `groups` (None for a
    /// group that did not take part) and `named` (a dict of named groups).
    fn regex(
        #[starlark(require = pos)] pattern: String,
        #[starlark(require = named, default = NoneOr::None)] filter: NoneOr<String>,
        #[starlark(require = named, default = NoneOr::None)] prefilter: NoneOr<String>,
    ) -> anyhow::Result<ExtractSpec> {
        extraction("regex", vec![pattern], filter, prefilter)
    }

    /// The results of a jq query over a JSON file.
    fn json(
        #[starlark(require = pos)] query_text: String,
        #[starlark(require = named, default = NoneOr::None)] filter: NoneOr<String>,
        #[starlark(require = named, default = NoneOr::None)] prefilter: NoneOr<String>,
    ) -> anyhow::Result<ExtractSpec> {
        extraction("json", vec![query_text], filter, prefilter)
    }

    /// The results of a yq query over a YAML file.
    fn yaml(
        #[starlark(require = pos)] query_text: String,
        #[starlark(require = named, default = NoneOr::None)] filter: NoneOr<String>,
        #[starlark(require = named, default = NoneOr::None)] prefilter: NoneOr<String>,
    ) -> anyhow::Result<ExtractSpec> {
        extraction("yaml", vec![query_text], filter, prefilter)
    }

    /// The results of a yq query over a TOML file.
    fn toml(
        #[starlark(require = pos)] query_text: String,
        #[starlark(require = named, default = NoneOr::None)] filter: NoneOr<String>,
        #[starlark(require = named, default = NoneOr::None)] prefilter: NoneOr<String>,
    ) -> anyhow::Result<ExtractSpec> {
        extraction("toml", vec![query_text], filter, prefilter)
    }

    /// A file's whole content, as a string.
    fn raw(
        #[starlark(require = named, default = NoneOr::None)] filter: NoneOr<String>,
        #[starlark(require = named, default = NoneOr::None)] prefilter: NoneOr<String>,
    ) -> anyhow::Result<ExtractSpec> {
        extraction("raw", Vec::new(), filter, prefilter)
    }
}
