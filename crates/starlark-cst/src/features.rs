//! The mechanism features of the parser, walker and printer.
//!
//! buildtools' `build` package changes behaviour from commit to commit. Each
//! behaviour that some supported commit has and another lacks is a [`Feature`],
//! and a [`Features`] set selects them independently. A formatting profile (see
//! `bazel-starlark`) names the features of the buildtools commit it reproduces;
//! [`Buildtools`] maps the two original commits onto their sets.
//!
//! Grammar features change which programs parse, so they also select the
//! parser tables: every combination of grammar features that some buildtools
//! commit's `build/parse.y` implements has generated tables (see
//! `tools/gentables.sh`), and parsing with any other combination fails. Every
//! other feature combines freely.

use crate::syntax::Buildtools;

/// One behaviour of buildtools' parser, walker or printer that the supported
/// commits disagree on. Without a feature, the behaviour is buildtools
/// 2eb4fccefb52's.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Feature {
    /// Grammar: annotated assignments (`x: int = 1`), `type` aliases (top-level
    /// only), generic `def`s (`def f[T](x: T)`), type applications
    /// (`dict[str, int]`, printed like calls with `[]`) and `...` as a type
    /// argument; `...` lexes as a token.
    TypeAnnotations,
    /// Grammar: `...` as a value expression, not only as a type argument.
    EllipsisValues,
    /// Grammar: `cast` and `isinstance` are keywords, and `cast(type, value)` and
    /// `isinstance(value, type)` read their type argument as a type expression.
    CastIsInstance,
    /// The walk and comment attachment visit type annotations: a typed
    /// identifier's name and type, and a `def`'s type parameters and return type.
    WalkTypeAnnotations,
    /// A `def` header keeps its `)` and `:` as nodes that comments attach to:
    /// whole-line comments before `)` keep it on a line of its own, end-of-line
    /// comments after `:` print there, and the walk visits both.
    DefHeaderComments,
    /// Whole-line comments right after a block statement (`def`, `if`, `for`)
    /// written on one line start a comment block of their own rather than
    /// attaching to the next statement.
    BlockTrailingComments,
    /// The printer pads a negative width with nothing, where 2eb4fccefb52 pads it
    /// with its absolute value in spaces.
    ClampNegativePadding,
    /// An end-of-line comment after a line holding only `):` stays a suffix
    /// comment of the header rather than moving into the body.
    HeaderSuffixComments,
    /// A `def` whose parameters carry end-of-line comments prints one parameter
    /// per line, and its `)` goes on a line of its own when such a comment is
    /// still pending.
    FinalParamComments,
    /// A sequence prints the end-of-line comments of its last element before it
    /// dedents for the closing bracket, so further comments line up with the
    /// element.
    FlushCommentsBeforeDedent,
}

impl Feature {
    /// Every feature, in declaration order.
    pub const ALL: [Feature; 10] = [
        Feature::TypeAnnotations,
        Feature::EllipsisValues,
        Feature::CastIsInstance,
        Feature::WalkTypeAnnotations,
        Feature::DefHeaderComments,
        Feature::BlockTrailingComments,
        Feature::ClampNegativePadding,
        Feature::HeaderSuffixComments,
        Feature::FinalParamComments,
        Feature::FlushCommentsBeforeDedent,
    ];

    /// The feature's name in profiles.
    pub fn name(self) -> &'static str {
        match self {
            Feature::TypeAnnotations => "type_annotations",
            Feature::EllipsisValues => "ellipsis_values",
            Feature::CastIsInstance => "cast_isinstance",
            Feature::WalkTypeAnnotations => "walk_type_annotations",
            Feature::DefHeaderComments => "def_header_comments",
            Feature::BlockTrailingComments => "block_trailing_comments",
            Feature::ClampNegativePadding => "clamp_negative_padding",
            Feature::HeaderSuffixComments => "header_suffix_comments",
            Feature::FinalParamComments => "final_param_comments",
            Feature::FlushCommentsBeforeDedent => "flush_comments_before_dedent",
        }
    }

    /// The feature a profile names `name`.
    pub fn from_name(name: &str) -> Option<Feature> {
        Feature::ALL.into_iter().find(|f| f.name() == name)
    }

    /// Whether the feature changes the grammar, and so the parser tables.
    pub fn is_grammar(self) -> bool {
        matches!(
            self,
            Feature::TypeAnnotations | Feature::EllipsisValues | Feature::CastIsInstance
        )
    }
}

/// A set of [`Feature`]s. The empty set is buildtools 2eb4fccefb52.
#[derive(Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct Features(u32);

impl Features {
    /// No features: buildtools 2eb4fccefb52.
    pub const NONE: Features = Features(0);

    pub fn has(self, f: Feature) -> bool {
        self.0 & (1 << f as u32) != 0
    }

    /// The set with `f` added.
    pub fn with(self, f: Feature) -> Features {
        Features(self.0 | (1 << f as u32))
    }

    /// The set with `f` removed.
    pub fn without(self, f: Feature) -> Features {
        Features(self.0 & !(1 << f as u32))
    }

    /// The features in the set, in declaration order.
    pub fn iter(self) -> impl Iterator<Item = Feature> {
        Feature::ALL.into_iter().filter(move |f| self.has(*f))
    }

    /// The grammar features of the set, which select the parser tables.
    pub fn grammar(self) -> Features {
        self.iter().filter(|f| f.is_grammar()).collect()
    }

    /// Fails when no parser tables implement the set's grammar features.
    pub fn check(self) -> Result<(), String> {
        if crate::parse::has_grammar(self.grammar()) {
            return Ok(());
        }
        let names: Vec<&str> = self.grammar().iter().map(Feature::name).collect();
        Err(format!(
            "no parser tables implement the grammar features [{}]; the supported \
             combinations are those of a synced buildtools commit",
            names.join(", ")
        ))
    }
}

impl FromIterator<Feature> for Features {
    fn from_iter<I: IntoIterator<Item = Feature>>(iter: I) -> Features {
        iter.into_iter().fold(Features::NONE, Features::with)
    }
}

impl From<Feature> for Features {
    fn from(f: Feature) -> Features {
        Features::NONE.with(f)
    }
}

impl std::fmt::Debug for Features {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_set()
            .entries(self.iter().map(Feature::name))
            .finish()
    }
}

impl Buildtools {
    /// The features of the commit.
    pub fn features(self) -> Features {
        match self {
            Buildtools::At2eb4fcc => Features::NONE,
            Buildtools::AtEaa4d125 => [
                Feature::TypeAnnotations,
                Feature::WalkTypeAnnotations,
                Feature::DefHeaderComments,
                Feature::BlockTrailingComments,
                Feature::ClampNegativePadding,
            ]
            .into_iter()
            .collect(),
        }
    }
}

impl From<Buildtools> for Features {
    fn from(b: Buildtools) -> Features {
        b.features()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_round_trip() {
        for f in Feature::ALL {
            assert_eq!(Feature::from_name(f.name()), Some(f));
        }
        assert_eq!(Feature::from_name("nope"), None);
    }

    #[test]
    fn grammar_combinations() {
        assert!(Features::NONE.check().is_ok());
        assert!(Buildtools::AtEaa4d125.features().check().is_ok());
        assert!(Features::from(Feature::CastIsInstance).check().is_err());
    }
}
