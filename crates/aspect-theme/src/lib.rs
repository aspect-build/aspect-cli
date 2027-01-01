//! The Aspect CLI's colour themes: every colour the CLI draws is a role
//! (`error`, `muted`, `label.warning`, `bazel.progress`, …), and a theme
//! says what each role looks like.
//!
//! * [`Theme`]: a theme file with its inheritance flattened and every role
//!   checked. Found by name through a [`Library`]: the user's
//!   `config.json`'s `themes`, the user's `~/.aspect/themes/<name>.json`,
//!   the repository's `config.json`'s `themes`, the themes a `config.axl`
//!   defines, then the built-ins ([`BUILTIN`], embedded from `themes/*.json`).
//! * [`Palette`]: a theme rendered at one [`Depth`], each role's SGR
//!   parameters computed once. What the console and the runtime write with.
//! * [`select`]: which theme a process uses, from [`Layer`]s of settings
//!   (the user's and the repository's `config.json`, then the user's and
//!   the repository's `config.axl`), each able to pick a theme, override its
//!   roles and define themes of its own. A repository's come with a clone,
//!   so every warning quotes a value escaped ([`quoted`]).
//!
//! # Families and the background
//!
//! A name is a theme file when one has that name (`ansi`, `mono`,
//! `aspect-dark`), and otherwise a family, meaning `<name>-dark` and
//! `<name>-light`. A family's variant is the forced appearance when there is
//! one, else what the appearance probe sees ([`Seen`]). Only a known
//! background gives the fixed colours: with a system appearance or nothing
//! to go on, the theme's `follow_terminal` roles take the terminal's own
//! colours at every depth ([`Theme::following_terminal`]). Naming a variant,
//! or forcing an appearance, counts as knowing it.
//!
//! # Theme format
//!
//! A theme is `{name, family, description, appearance, extends,
//! syntax_theme, bazel_colors, follow_terminal, roles, icons, marks,
//! show_icons, show_logo, logo}`. A theme without `extends` extends the hidden
//! `_base`. A role in a child replaces the parent's whole role; `bazel_colors`,
//! `follow_terminal`, `syntax_theme`, `show_icons`, `show_logo` and `logo` inherit unless
//! the child sets them, and `icons` and `marks` inherit name by name. A role
//! value is a colour (the foreground), a style
//! object (`fg`, `bg`, `bold`, `dim`, `italic`, `underline`, `reverse`, each
//! true, false or `"hyperlinks"`; `sgr`; and `16`, the style used at 16
//! colours and when following the terminal), `"@role"` for another role's
//! style, or `"none"`. A colour is `#rrggbb`, a 256 index, an ANSI name,
//! `"default"`, `"@role"` (that role's colour), or `{"rgb", "256", "16",
//! "ansi"}` by depth, `ansi` being the value when following the terminal.
//! `icons` and `marks` map names to the text the console draws for them
//! ([`Theme::icons`], [`Theme::marks`]); which names mean something is the
//! console's to say. `logo` is art for the full-screen console's welcome
//! card ([`Logo`]), which `show_logo` also prints as the console's banner.
//!
//! Nothing here fails over a theme: a value that does not parse, refers to a
//! role that does not exist or ends in a reference cycle is reported in
//! [`Theme::warnings`] and replaced by the parent's value. As a repository's
//! theme comes with a clone, its size is bounded too: a role past
//! [`MAX_ROLES`] and a theme past [`MAX_EXTENDS`] deep are warnings, and
//! resolving a palette follows each reference once, without recursing.
//! Reading files and the environment is the caller's, except for the theme
//! files a [`Library`] is pointed at.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::PathBuf;

use serde_json::Value;

mod colour;
mod logo;
mod spec;

pub use colour::{ANSI_NAMES, Colour, Depth, nearest16, nearest256, rgb256};
pub use logo::Logo;
use spec::{Attr, ColourSpec, RoleSpec, StyleSpec};

/// The most characters of a value a warning quotes.
const QUOTED_CHARS: usize = 40;

/// `value` as a warning quotes it: compact JSON, each control or format
/// character (C0, C1, bidirectional and zero-width ones) written as
/// `\u{…}` so none reaches the terminal, cut to [`QUOTED_CHARS`] with `…`.
/// Every warning that echoes a value from a theme or a `config.json` quotes
/// it so: a repository's file comes with a clone, and a warning must not
/// carry its escape sequences to a teammate's terminal.
pub fn quoted(value: &Value) -> String {
    let format = |c: char| {
        matches!(
            c,
            '\u{00ad}'
                | '\u{0600}'..='\u{0605}'
                | '\u{061c}'
                | '\u{06dd}'
                | '\u{070f}'
                | '\u{180e}'
                | '\u{200b}'..='\u{200f}'
                | '\u{2028}'..='\u{202e}'
                | '\u{2060}'..='\u{206f}'
                | '\u{feff}'
                | '\u{fff9}'..='\u{fffb}'
                | '\u{e0001}'
                | '\u{e0020}'..='\u{e007f}'
        )
    };
    let mut out = String::new();
    for (n, c) in value.to_string().chars().enumerate() {
        if n == QUOTED_CHARS {
            out.push('…');
            break;
        }
        if c.is_control() || format(c) {
            out.push_str(&format!("\\u{{{:x}}}", c as u32));
        } else {
            out.push(c);
        }
    }
    out
}

/// The built-in themes, `_base` first, as `(name, JSON)`.
pub const BUILTIN: [(&str, &str); 11] = [
    ("_base", include_str!("../themes/_base.json")),
    ("aspect-dark", include_str!("../themes/aspect-dark.json")),
    ("aspect-light", include_str!("../themes/aspect-light.json")),
    (
        "high-contrast-dark",
        include_str!("../themes/high-contrast-dark.json"),
    ),
    (
        "high-contrast-light",
        include_str!("../themes/high-contrast-light.json"),
    ),
    (
        "colorblind-dark",
        include_str!("../themes/colorblind-dark.json"),
    ),
    (
        "colorblind-light",
        include_str!("../themes/colorblind-light.json"),
    ),
    ("ansi", include_str!("../themes/ansi.json")),
    ("mono", include_str!("../themes/mono.json")),
    (
        "christmas-dark",
        include_str!("../themes/christmas-dark.json"),
    ),
    (
        "christmas-light",
        include_str!("../themes/christmas-light.json"),
    ),
];

/// The built-in families, the default first.
pub const FAMILIES: [&str; 6] = [
    "aspect",
    "high-contrast",
    "colorblind",
    "ansi",
    "mono",
    "christmas",
];

/// The default family.
pub const DEFAULT_FAMILY: &str = FAMILIES[0];

/// The hidden root every theme extends.
const BASE: &str = "_base";

/// The most roles a theme has, the CLI's included. A role past it that the
/// theme does not have yet is ignored, with a warning. Far above any real
/// theme's, it bounds the work of settling a level ([`settle`]), each of
/// whose rounds walks the theme's roles.
const MAX_ROLES: usize = 1000;

/// The most themes in an `extends` chain, `_base` aside. A theme deeper
/// than that extends `_base` instead, with a warning. Far above any real
/// chain, it bounds the levels a theme settles and how deep building it
/// recurses.
const MAX_EXTENDS: usize = 16;

/// The selectable built-in theme files.
pub fn builtin_names() -> impl Iterator<Item = &'static str> {
    BUILTIN.iter().map(|(n, _)| *n).filter(|n| *n != BASE)
}

/// The role families a theme may set roles in. A name outside them
/// (`go.command`) is a plugin's own role and is accepted as is.
const ROLE_FAMILIES: [&str; 6] = ["label", "tip", "bazel", "syntax", "link", "search"];

/// `bazel.*` names that are not roles, each with the hint naming the role
/// that colours that output; a theme that sets one gets a warning.
const REPLACED_ROLES: [(&str, &str); 2] = [
    (
        "bazel.status.success",
        "Bazel's closing `INFO:` takes \"bazel.info\" as its other `INFO:` lines do",
    ),
    (
        "bazel.status.failed",
        "Bazel's closing `ERROR:` takes \"bazel.error\", and its curses status row's `FAILED:` too",
    ),
];

/// Every role the CLI defines, the ones `_base` sets.
pub fn role_names() -> Vec<String> {
    let base = parse_json(BASE, BUILTIN[0].1).expect("_base parses");
    match base.get("roles") {
        Some(Value::Object(roles)) => roles.keys().cloned().collect(),
        _ => unreachable!("_base has roles"),
    }
}

/// Whether a theme reads best on a dark or a light background.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Appearance {
    Dark,
    Light,
    Any,
}

impl Appearance {
    pub fn name(self) -> &'static str {
        match self {
            Appearance::Dark => "dark",
            Appearance::Light => "light",
            Appearance::Any => "any",
        }
    }

    /// The `theme.appearance` setting: `"auto"` (None), `"light"` or
    /// `"dark"`; else why not, without the key, which the caller names.
    pub fn parse_setting(value: &Value) -> Result<Option<Appearance>, String> {
        match value.as_str() {
            Some("auto") => Ok(None),
            Some("dark") => Ok(Some(Appearance::Dark)),
            Some("light") => Ok(Some(Appearance::Light)),
            _ => Err(format!("{} is not auto, light or dark", quoted(value))),
        }
    }
}

/// What the appearance probe found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Seen {
    /// The background itself: a CI log viewer known to be dark, `COLORFGBG`,
    /// or the terminal's answer. Fixed colours apply.
    Known(Appearance),
    /// The system's light or dark preference: it picks the variant, but the
    /// terminal may differ, so the `follow_terminal` roles stay ANSI.
    System(Appearance),
    /// Nothing: the dark variant, the `follow_terminal` roles ANSI.
    Unknown,
}

/// Whether Bazel's own colours (its labels, status line, test headers and
/// test summary words) take the theme's `bazel.*` roles. A theme sets it with
/// `"bazel_colors"`, and the `theme.bazel_colors` setting in `config.json`
/// overrides the theme.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BazelColors {
    /// `"theme"`: Bazel's colours take the theme's `bazel.*` roles.
    Theme,
    /// `"bazel"`: Bazel's own colours, its bytes untouched.
    Bazel,
}

/// What a theme that does not say gets.
pub const DEFAULT_BAZEL_COLORS: BazelColors = BazelColors::Theme;

impl BazelColors {
    /// The setting's value as written: `theme` or `bazel`.
    pub fn name(self) -> &'static str {
        match self {
            BazelColors::Theme => "theme",
            BazelColors::Bazel => "bazel",
        }
    }

    pub fn parse(value: &Value) -> Result<BazelColors, String> {
        match value.as_str() {
            Some("theme") => Ok(BazelColors::Theme),
            Some("bazel") => Ok(BazelColors::Bazel),
            _ => Err(format!("{} is neither theme nor bazel", quoted(value))),
        }
    }
}

/// A role's style at one depth, references followed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Style {
    pub fg: Option<Colour>,
    pub bg: Option<Colour>,
    pub bold: bool,
    pub dim: bool,
    pub italic: bool,
    pub underline: bool,
    pub reverse: bool,
    /// Raw SGR parameters, written as they are instead of the rest.
    pub raw: Option<String>,
}

impl Style {
    /// The SGR parameters, attributes then foreground then background
    /// (`1;4;38;5;75`), or empty for no styling.
    pub fn params(&self) -> String {
        if let Some(raw) = &self.raw {
            return raw.clone();
        }
        let attrs = [
            (self.bold, "1"),
            (self.dim, "2"),
            (self.italic, "3"),
            (self.underline, "4"),
            (self.reverse, "7"),
        ];
        let mut parts: Vec<String> = attrs
            .iter()
            .filter(|(on, _)| *on)
            .map(|(_, p)| p.to_string())
            .collect();
        parts.extend(self.fg.map(|c| c.params(false)));
        parts.extend(self.bg.map(|c| c.params(true)));
        parts.join(";")
    }
}

/// What a resolution depends on besides the theme.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Target {
    /// None: no colour; every role resolves, unstyled.
    depth: Option<Depth>,
    /// Whether the terminal opens OSC 8 links ([`hyperlinks`]).
    hyperlinks: bool,
}

/// A theme, its inheritance flattened.
#[derive(Debug, Clone)]
pub struct Theme {
    pub name: String,
    /// The family it is a variant of, as its file says.
    pub family: Option<String>,
    pub description: String,
    pub appearance: Appearance,
    /// A syntect built-in the peek uses instead of the `syntax.*` roles.
    pub syntax_theme: Option<String>,
    /// None: [`DEFAULT_BAZEL_COLORS`].
    pub bazel_colors: Option<BazelColors>,
    /// The roles that take the terminal's own colours when the background is
    /// unknown.
    pub follow_terminal: Vec<String>,
    /// Whether they do here ([`Theme::following_terminal`]).
    pub follows_terminal: bool,
    /// The terminal's background, when the probe knew it ([`Seen::Known`]);
    /// None when it is unknown, a guess, or never asked.
    pub background: Option<Appearance>,
    /// The console's icons by name (`lint`, `phase.build`) as this theme
    /// draws them, over the console's own; `""` hides one.
    pub icons: BTreeMap<String, String>,
    /// The console's verdict marks by verdict (`passed`, `flagged`,
    /// `failed`, `cancelled`) as this theme draws them, over its `✓`, `✗`
    /// and `■`; each one word, never empty.
    pub marks: BTreeMap<String, String>,
    /// Whether the console shows [`Theme::icons`] under its layouts without
    /// emoji too, not only under `emoji`.
    pub show_icons: bool,
    /// Whether the console prints the welcome card ([`Theme::logo`], else
    /// the Aspect mark) as its banner, in place of the one-line banner.
    pub show_logo: bool,
    /// The full-screen console's welcome card's art, None for the Aspect
    /// mark.
    pub logo: Option<Logo>,
    roles: BTreeMap<String, RoleSpec>,
    /// What was wrong with the theme and its parents, each fixed by falling
    /// back to the parent's value.
    pub warnings: Vec<String>,
}

/// Where themes are found by name, first match: `config`, then the theme
/// files in `dir`, then each of `extra` in turn, then the built-ins. One
/// namespace: a name in an earlier source hides it in a later one.
#[derive(Debug, Clone, Default)]
pub struct Library {
    /// The user's `config.json`'s `themes`.
    pub config: BTreeMap<String, Value>,
    /// The directory of the user's theme files.
    pub dir: Option<PathBuf>,
    /// Themes defined further down, by precedence: the repository's
    /// `config.json`'s, the user's `config.axl`'s, then the repository's.
    pub extra: Vec<BTreeMap<String, Value>>,
}

impl Library {
    /// The theme file `name` as written, `None` when there is none.
    fn find(&self, name: &str) -> Option<Result<Value, String>> {
        if name == BASE {
            return Some(parse_json(BASE, BUILTIN[0].1));
        }
        if let Some(v) = self.config.get(name) {
            return Some(Ok(v.clone()));
        }
        if let Some(dir) = &self.dir {
            let path = dir.join(format!("{name}.json"));
            match std::fs::read_to_string(&path) {
                Ok(text) => return Some(parse_json(&path.display().to_string(), &text)),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Some(Err(format!("failed to read {}: {e}", path.display()))),
            }
        }
        if let Some(v) = self.extra.iter().find_map(|m| m.get(name)) {
            return Some(Ok(v.clone()));
        }
        BUILTIN
            .iter()
            .find(|(n, _)| *n == name)
            .map(|(n, text)| parse_json(n, text))
    }

    /// Every theme and family name this library knows, for a did-you-mean.
    fn names(&self) -> Vec<String> {
        let mut names: Vec<String> = builtin_names().map(String::from).collect();
        names.extend(self.config.keys().cloned());
        names.extend(self.extra.iter().flat_map(|m| m.keys().cloned()));
        if let Some(entries) = self.dir.as_ref().and_then(|d| std::fs::read_dir(d).ok()) {
            names.extend(entries.flatten().filter_map(|e| {
                let name = e.file_name().into_string().ok()?;
                name.strip_suffix(".json").map(String::from)
            }));
        }
        let families: Vec<String> = names
            .iter()
            .filter_map(|n| n.strip_suffix("-dark").or_else(|| n.strip_suffix("-light")))
            .map(String::from)
            .collect();
        names.extend(families);
        names
    }

    /// The theme file `name`, its parents followed.
    pub fn load(&self, name: &str) -> Result<Theme, String> {
        if name == BASE {
            return Err(format!("{BASE:?} is not a theme of its own"));
        }
        let Some(found) = self.find(name) else {
            return Err(self.no_theme(name));
        };
        let def = found?;
        let mut warnings = Vec::new();
        let theme = self.build(name, &def, &mut vec![], &mut warnings);
        Ok(Theme { warnings, ..theme })
    }

    fn no_theme(&self, name: &str) -> String {
        format!(
            "no theme or family named {name:?}{}",
            did_you_mean(name, self.names().iter().map(String::as_str))
        )
    }

    /// A theme written in place (`config.json`'s `theme` as an object).
    pub fn inline(&self, def: &Value) -> Theme {
        let mut warnings = Vec::new();
        let theme = self.build("(config.json)", def, &mut vec![], &mut warnings);
        Theme { warnings, ..theme }
    }

    /// What `name` names: the theme file of that name, else the family's
    /// variant for `appearance` when it is forced, else for what `probe`
    /// sees. `probe` is called only for a family with no forced appearance.
    pub fn choose(
        &self,
        name: &str,
        appearance: Option<Appearance>,
        probe: &mut dyn FnMut() -> Seen,
    ) -> Result<Theme, String> {
        let (theme, follow) = self.choose_variant(name, appearance, probe)?;
        Ok(if follow {
            theme.following_terminal()
        } else {
            theme
        })
    }

    /// [`Library::choose`]'s theme before [`Theme::following_terminal`], and
    /// whether the background is unknown so it should follow the terminal.
    fn choose_variant(
        &self,
        name: &str,
        appearance: Option<Appearance>,
        probe: &mut dyn FnMut() -> Seen,
    ) -> Result<(Theme, bool), String> {
        if self.find(name).is_some() {
            return Ok((self.load(name)?, false));
        }
        let mut known = None;
        let (variant, follow) = match appearance {
            Some(a) => (a, false),
            None => match probe() {
                Seen::Known(a) => {
                    known = Some(a);
                    (a, false)
                }
                Seen::System(a) => (a, true),
                Seen::Unknown => (Appearance::Dark, true),
            },
        };
        let suffix = if variant == Appearance::Light {
            "light"
        } else {
            "dark"
        };
        let file = format!("{name}-{suffix}");
        let other = format!(
            "{name}-{}",
            if suffix == "light" { "dark" } else { "light" }
        );
        if self.find(&file).is_none() {
            if self.find(&other).is_some() {
                return Err(format!(
                    "family {name:?} has no {suffix} variant ({file:?} is not defined), only \
                     {other:?}; define {file:?}, or name {other:?} itself"
                ));
            }
            return Err(self.no_theme(name));
        }
        let mut theme = self.load(&file)?;
        theme.background = known;
        if let Some(warning) = self.variants_differ(name, &file, &theme, &other) {
            theme.warnings.push(warning);
        }
        Ok((theme, follow))
    }

    /// Why the family `name`'s variant `other` would draw other icons or
    /// marks than `chosen`, its variant `file`, or show its icons or its
    /// logo where `chosen` would not, if it would. A family's variants must
    /// share them: the console takes its icons, marks, `show_icons` and
    /// `show_logo` once, and a run can
    /// switch variant later, when the terminal reports its background. Only a
    /// family of the user's own is checked; the built-in ones are tested.
    fn variants_differ(
        &self,
        name: &str,
        file: &str,
        chosen: &Theme,
        other: &str,
    ) -> Option<String> {
        let own = |n: &str| {
            self.config.contains_key(n)
                || self.extra.iter().any(|m| m.contains_key(n))
                || self
                    .dir
                    .as_ref()
                    .is_some_and(|d| d.join(format!("{n}.json")).is_file())
        };
        if !own(file) && !own(other) {
            return None;
        }
        let other_theme = self.load(other).ok()?;
        (other_theme.icons != chosen.icons
            || other_theme.marks != chosen.marks
            || other_theme.show_icons != chosen.show_icons
            || other_theme.show_logo != chosen.show_logo)
            .then(|| {
                format!(
                    "theme family {name:?}: {file:?} and {other:?} set different icons, marks, \
                     show_icons or show_logo; give a family's variants the same ones, or the run \
                     may draw either"
                )
            })
    }

    fn build(
        &self,
        name: &str,
        def: &Value,
        chain: &mut Vec<String>,
        warnings: &mut Vec<String>,
    ) -> Theme {
        let Value::Object(def) = def else {
            warnings.push(format!(
                "theme {name:?} is not an object; using {:?}",
                "aspect-dark"
            ));
            return self.builtin("aspect-dark", chain, warnings);
        };
        for key in def.keys() {
            if !matches!(
                key.as_str(),
                "name"
                    | "family"
                    | "description"
                    | "appearance"
                    | "extends"
                    | "syntax_theme"
                    | "bazel_colors"
                    | "follow_terminal"
                    | "roles"
                    | "icons"
                    | "marks"
                    | "show_icons"
                    | "show_logo"
                    | "logo"
            ) {
                warnings.push(format!("theme {name:?}: unknown key {key:?}"));
            }
        }
        chain.push(name.to_string());
        let parent = if name == BASE {
            None
        } else {
            let wanted = match def.get("extends") {
                None => BASE.to_string(),
                Some(Value::String(p)) => p.clone(),
                Some(other) => {
                    warnings.push(format!(
                        "theme {name:?}: \"extends\" must be a theme name, got {}",
                        quoted(other)
                    ));
                    BASE.to_string()
                }
            };
            Some(self.parent(name, &wanted, chain, warnings))
        };
        chain.pop();
        let text = |key: &str| def.get(key).and_then(Value::as_str).map(String::from);
        let appearance = match text("appearance").as_deref() {
            Some("dark") => Appearance::Dark,
            Some("light") => Appearance::Light,
            Some("any") => Appearance::Any,
            None => parent.as_ref().map_or(Appearance::Any, |p| p.appearance),
            Some(other) => {
                warnings.push(format!(
                    "theme {name:?}: \"appearance\" is dark, light or any, got {other:?}"
                ));
                Appearance::Any
            }
        };
        let bazel_colors = match def.get("bazel_colors").map(BazelColors::parse) {
            None => parent.as_ref().and_then(|p| p.bazel_colors),
            Some(Ok(b)) => Some(b),
            Some(Err(e)) => {
                warnings.push(format!("theme {name:?}: \"bazel_colors\": {e}"));
                parent.as_ref().and_then(|p| p.bazel_colors)
            }
        };
        let follow_terminal = match def.get("follow_terminal") {
            None => parent
                .as_ref()
                .map(|p| p.follow_terminal.clone())
                .unwrap_or_default(),
            Some(Value::Array(roles)) if roles.iter().all(Value::is_string) => roles
                .iter()
                .filter_map(Value::as_str)
                .map(String::from)
                .collect(),
            Some(other) => {
                warnings.push(format!(
                    "theme {name:?}: \"follow_terminal\" must be a list of role names, got {}",
                    quoted(other)
                ));
                parent
                    .as_ref()
                    .map(|p| p.follow_terminal.clone())
                    .unwrap_or_default()
            }
        };
        let inherited = parent.as_ref().map(|p| p.roles.clone()).unwrap_or_default();
        let roles = match def.get("roles") {
            None => inherited,
            Some(Value::Object(roles)) => {
                overlay(&format!("theme {name:?}"), inherited, roles, warnings)
            }
            Some(other) => {
                warnings.push(format!(
                    "theme {name:?}: \"roles\" must be an object, got {}",
                    quoted(other)
                ));
                inherited
            }
        };
        for role in &follow_terminal {
            if !roles.contains_key(role) {
                warnings.push(format!(
                    "theme {name:?}: \"follow_terminal\" names {role:?}, which is not a role"
                ));
            }
        }
        let glyphs = |key: &str, mark: bool, warnings: &mut Vec<String>| {
            let inherited = parent.as_ref().map(|p| match key {
                "icons" => p.icons.clone(),
                _ => p.marks.clone(),
            });
            let mut out = inherited.unwrap_or_default();
            match def.get(key) {
                None => {}
                Some(Value::Object(map)) => {
                    for (k, v) in map {
                        match glyph(v, mark) {
                            Ok(text) => {
                                out.insert(k.clone(), text);
                            }
                            Err(e) => warnings.push(format!(
                                "theme {name:?}: {:?} {e}; ignoring it",
                                format!("{key}.{k}")
                            )),
                        }
                    }
                }
                Some(other) => warnings.push(format!(
                    "theme {name:?}: \"{key}\" must be an object of names to text, got {}; ignoring it",
                    quoted(other)
                )),
            }
            out
        };
        let icons = glyphs("icons", false, warnings);
        let marks = glyphs("marks", true, warnings);
        let mut flag = |key: &str, inherited: bool| match def.get(key) {
            None => inherited,
            Some(Value::Bool(b)) => *b,
            Some(other) => {
                warnings.push(format!(
                    "theme {name:?}: \"{key}\" must be true or false, got {}; ignoring it",
                    quoted(other)
                ));
                inherited
            }
        };
        let show_icons = flag("show_icons", parent.as_ref().is_some_and(|p| p.show_icons));
        let show_logo = flag("show_logo", parent.as_ref().is_some_and(|p| p.show_logo));
        let inherited_logo = parent.as_ref().and_then(|p| p.logo.clone());
        let logo = match def.get("logo") {
            None => inherited_logo,
            Some(Value::Null) => None,
            Some(value) => {
                let parsed = Logo::parse(value, &roles);
                for warning in parsed.warnings {
                    warnings.push(format!("theme {name:?}: \"logo\" {warning}"));
                }
                parsed.logo.map(Some).unwrap_or_else(|faults| {
                    let kept = match inherited_logo {
                        Some(_) => "its parent's",
                        None => "the Aspect mark",
                    };
                    for fault in faults {
                        warnings.push(format!("theme {name:?}: \"logo\" {fault}; it draws {kept}"));
                    }
                    inherited_logo
                })
            }
        };
        Theme {
            name: text("name").unwrap_or_else(|| name.to_string()),
            family: text("family"),
            description: text("description").unwrap_or_default(),
            appearance,
            syntax_theme: text("syntax_theme")
                .or_else(|| parent.as_ref().and_then(|p| p.syntax_theme.clone())),
            bazel_colors,
            follow_terminal,
            follows_terminal: false,
            background: None,
            icons,
            marks,
            show_icons,
            show_logo,
            logo,
            roles,
            warnings: Vec::new(),
        }
    }

    /// The parent `wanted` of `child`, `_base` when it cannot be had.
    fn parent(
        &self,
        child: &str,
        wanted: &str,
        chain: &mut Vec<String>,
        warnings: &mut Vec<String>,
    ) -> Theme {
        if chain.iter().any(|n| n == wanted) {
            let cycle: Vec<&str> = chain.iter().map(String::as_str).chain([wanted]).collect();
            warnings.push(format!(
                "theme {child:?}: \"extends\" makes a cycle ({}); it extends {BASE:?} instead",
                cycle.join(" -> ")
            ));
            return self.builtin(BASE, chain, warnings);
        }
        if wanted != BASE && chain.len() >= MAX_EXTENDS {
            warnings.push(format!(
                "theme {child:?}: \"extends\" goes more than {MAX_EXTENDS} themes deep; \
                 it extends {BASE:?} instead of {wanted:?}"
            ));
            return self.builtin(BASE, chain, warnings);
        }
        match self.find(wanted) {
            Some(Ok(def)) => self.build(wanted, &def, chain, warnings),
            found => {
                // A family is no theme to extend: name its variants instead
                // of a "did you mean" that names the family itself.
                let variants: Vec<String> = ["dark", "light"]
                    .iter()
                    .map(|v| format!("{wanted}-{v}"))
                    .filter(|v| matches!(self.find(v), Some(Ok(_))))
                    .collect();
                let why = match found {
                    Some(Err(e)) => e,
                    _ if !variants.is_empty() => format!(
                        "{wanted:?} is a family; extend one of its themes: {}",
                        variants.join(" or ")
                    ),
                    _ => format!(
                        "no theme named {wanted:?}{}",
                        did_you_mean(wanted, self.names().iter().map(String::as_str))
                    ),
                };
                warnings.push(format!(
                    "theme {child:?} extends {wanted:?}: {why}; it extends {BASE:?} instead"
                ));
                self.builtin(BASE, chain, warnings)
            }
        }
    }

    fn builtin(&self, name: &str, chain: &mut Vec<String>, warnings: &mut Vec<String>) -> Theme {
        let (_, text) = BUILTIN
            .iter()
            .find(|(n, _)| *n == name)
            .expect("a built-in");
        let def = parse_json(name, text).expect("built-in themes parse");
        Library::default().build(name, &def, chain, warnings)
    }
}

/// An icon's text (a logo's row and tagline too), or with `mark` a mark's,
/// `value`: a string with no control character, which would break the
/// console's line or a log group's title, nor a bidirectional formatting
/// character, which would reorder the text after it unseen. A mark is one word besides, never empty or holding
/// a space: it leads a line as `<mark> <words>`, which readers split at the
/// first space, and has a visible character: not only zero-width ones,
/// joiners, selectors, combining marks or blank-looking fillers (`U+2800`).
fn glyph(value: &Value, mark: bool) -> Result<String, String> {
    let blank = |c: char| {
        matches!(
            c,
            '\u{0300}'..='\u{036f}'
                | '\u{115f}'
                | '\u{1160}'
                | '\u{180e}'
                | '\u{200b}'..='\u{200d}'
                | '\u{2060}'..='\u{2064}'
                | '\u{2800}'
                | '\u{3164}'
                | '\u{fe00}'..='\u{fe0f}'
                | '\u{feff}'
                | '\u{ffa0}'
                | '\u{e0100}'..='\u{e01ef}'
        )
    };
    let hidden = |c: char| {
        matches!(
            c,
            '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
        )
    };
    match value {
        Value::String(s) if s.chars().any(char::is_control) => {
            Err("must not hold a control character".to_string())
        }
        Value::String(s) if s.chars().any(hidden) => {
            Err("must not hold a bidirectional formatting character".to_string())
        }
        Value::String(s) if mark && s.is_empty() => Err("must not be empty".to_string()),
        Value::String(s) if mark && s.chars().any(char::is_whitespace) => {
            Err("must not hold a space".to_string())
        }
        Value::String(s) if mark && s.chars().all(blank) => {
            Err("must have a visible character".to_string())
        }
        Value::String(s) => Ok(s.clone()),
        other => Err(format!("must be a string, got {}", quoted(other))),
    }
}

/// `roles` laid over `inherited`: parsed, then settled ([`settle`]). A value
/// that does not parse is a warning, and the role keeps its inherited value, if
/// any; a key that is no role is a warning and is ignored, and so are the roles
/// `inherited` does not have past [`MAX_ROLES`] in all, by name, with one
/// warning. Each warning starts with `label` (the theme, or the source of an
/// override).
fn overlay(
    label: &str,
    inherited: BTreeMap<String, RoleSpec>,
    roles: &serde_json::Map<String, Value>,
    warnings: &mut Vec<String>,
) -> BTreeMap<String, RoleSpec> {
    let known = role_names();
    let mut own = BTreeMap::new();
    let fallback = |role: &str| match inherited.contains_key(role) {
        true => "the inherited value",
        false => "no styling",
    };
    let mut by_name: Vec<(&String, &Value)> = roles.iter().collect();
    by_name.sort_by(|a, b| a.0.cmp(b.0));
    let mut room = MAX_ROLES.saturating_sub(inherited.len());
    let mut past_max = Vec::new();
    for (role, value) in by_name {
        if !known.contains(role) && is_reserved(role) {
            let hint = match REPLACED_ROLES.iter().find(|(name, _)| name == role) {
                Some((_, instead)) => format!("; {instead}"),
                None => did_you_mean(role, known.iter().map(String::as_str)),
            };
            warnings.push(format!("{label}: {role:?} is not a role{hint}"));
            continue;
        }
        let new = !inherited.contains_key(role);
        if new && room == 0 {
            past_max.push(role);
            continue;
        }
        match RoleSpec::parse(value) {
            Ok(spec) => {
                room -= usize::from(new);
                own.insert(role.clone(), spec);
            }
            Err(e) => warnings.push(format!(
                "{label}: role {role:?}: {e}; using {}",
                fallback(role)
            )),
        }
    }
    if let Some(first) = past_max.first() {
        warnings.push(format!(
            "{label}: a theme has at most {MAX_ROLES} roles; ignoring the {} past that, \
             from {first:?} by name",
            past_max.len()
        ));
    }
    let past_max = past_max.into_iter().cloned().collect();
    settle(
        &|_| label.to_owned(),
        inherited,
        own,
        &past_max,
        "the inherited value",
        warnings,
    )
}

/// `own` laid over `inherited`, a settled level. A value that does not
/// resolve once the whole level is laid gives way: it takes its inherited
/// value, or, with none, is not there at all, as if never set, so a
/// reference to it breaks too. Each warning starts with `label_of` the role
/// (the theme, or the source of an override, and for the roles following
/// the terminal, that followed by `, following the terminal`) and calls a
/// role's inherited value `inherited_as`, and a role in `past_max` (ignored
/// past [`MAX_ROLES`]) one that is past the most roles.
///
/// The level settles the same whatever the order of its keys, its roles taken
/// by name. Round by round, the culprits give way first, all at once: a role
/// whose own value names a role that is not there (`"@nope"`, or a `fg` or `bg`
/// colour, its `16` style's included, that refers to none). A culprit that is
/// not there once it gives way makes culprits of the roles that name it, in the
/// same round, and their warnings say it gave way. Then, with no culprit left,
/// any role that still fails is in a cycle or refers into one. A cycle is one
/// at some depth (through the roles its roles' values name there, a style's
/// `16` one at the 16-colour depth: [`RoleSpec::referenced_roles`]). Of the
/// roles the level laid that are in a cycle, one gives way, the first by name
/// of the first of these to have one: a role with an inherited value whose
/// giving way leaves it in no cycle at any depth; a role with no inherited
/// value; a role whose giving way leaves it in none at the depth of a cycle it
/// is in; a role whose inherited value names none of a cycle's roles at its
/// depth, which one does, as the inherited roles make no cycle. Given its
/// inherited value, a role is still in a cycle at a depth where a role that
/// value names there reaches it ([`OutOfCycles`]). Once nothing fails, each
/// role that gave way takes its own value back if it now resolves, the last to
/// give way first, until none does, so none is lost that could keep its own
/// value alone; the roles lost are not always the fewest that would do (finding
/// those is a minimum feedback vertex set, which is NP-hard). A role that only
/// refers into the cycle follows what it settles to. So a reference to a role
/// the level broke follows that role's inherited value (`{"go.a": "@go.b",
/// "go.b": "@nope"}` over `{"go.b": 46}` is 46 for both), and breaks where
/// there is none. Each role that loses its own value has one warning, those of
/// a round in order by name.
fn settle(
    label_of: &dyn Fn(&str) -> String,
    inherited: BTreeMap<String, RoleSpec>,
    own: BTreeMap<String, RoleSpec>,
    past_max: &BTreeSet<String>,
    inherited_as: &str,
    warnings: &mut Vec<String>,
) -> BTreeMap<String, RoleSpec> {
    let mut out = inherited.clone();
    let mut laid = std::collections::BTreeSet::new();
    for (role, spec) in &own {
        out.insert(role.clone(), spec.clone());
        laid.insert(role.clone());
    }
    let fallback = |role: &str| match inherited.contains_key(role) {
        true => inherited_as,
        false => "no styling",
    };
    // Who names whom among the roles laid: a role that gives way with
    // nothing below it makes culprits of those that name it.
    let mut named_by: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for role in &laid {
        for target in out[role].referenced_roles_at_any_depth() {
            named_by
                .entry(target.to_owned())
                .or_default()
                .push(role.clone());
        }
    }
    // The culprits: a role whose own value names a role that is not there.
    // Later ones come of a removal alone, in its cascade: a role given back
    // its inherited value names only roles that were there below it.
    let mut giving_way: std::collections::BTreeSet<String> = laid
        .iter()
        .filter(|role| {
            out[*role]
                .referenced_roles_at_any_depth()
                .iter()
                .any(|t| !out.contains_key(*t))
        })
        .cloned()
        .collect();
    // The cycles found, at the 16-colour depth or the richer ones (a role
    // can be in one of each), and each role's: kept from round to round,
    // and walked again only where a role gave way.
    let mut cycles: Vec<Vec<(String, bool)>> = Vec::new();
    let mut cycle_of: BTreeMap<String, [Option<usize>; 2]> = BTreeMap::new();
    let record_cycles = |cycles: &mut Vec<Vec<(String, bool)>>,
                         cycle_of: &mut BTreeMap<String, [Option<usize>; 2]>,
                         new: Vec<Vec<(&str, bool)>>| {
        for cycle in new {
            for (role, at16) in &cycle {
                cycle_of.entry((*role).to_owned()).or_default()[usize::from(*at16)] =
                    Some(cycles.len());
            }
            cycles.push(cycle.into_iter().map(|(r, b)| (r.to_owned(), b)).collect());
        }
    };
    // The roles that gave way, each with its round, in the order they did.
    let mut lost: Vec<(usize, String)> = Vec::new();
    let mut round = 0;
    let mut walked = false;
    loop {
        if giving_way.is_empty() {
            // No culprit left: a role that still fails is in a cycle, or
            // refers into one and follows what it settles to.
            if !walked {
                record_cycles(&mut cycles, &mut cycle_of, cycles_from(&out, &laid));
                walked = true;
            }
            let in_cycles: Vec<&String> = laid
                .iter()
                .filter(|role| cycle_of.contains_key(*role))
                .collect();
            if in_cycles.is_empty() {
                break;
            }
            let mut out_of = OutOfCycles::new(&out, &inherited, &cycles, &cycle_of);
            let in_a_cycle_at = |role: &String, at16: usize| cycle_of[role][at16].is_some();
            // First, a role with an inherited value whose giving way leaves
            // it in no cycle at any depth; then one with no inherited value,
            // which giving way leaves in none; then one whose giving way
            // leaves it in none at the depth of a cycle it is in; then one
            // whose inherited value names none of a cycle's roles at its
            // depth, which some role does, as the inherited roles make no
            // cycle. Each tier is asked in order by name, as far as its first.
            let names_none_of_it = |role: &String| {
                (0..2).any(|at16| {
                    cycle_of[role][at16].is_some_and(|id| {
                        inherited.get(role).is_none_or(|spec| {
                            !spec
                                .referenced_roles(at16 == 1)
                                .iter()
                                .any(|t| cycles[id].iter().any(|(m, _)| m == t))
                        })
                    })
                })
            };
            let first = in_cycles
                .iter()
                .find(|role| {
                    inherited.contains_key(**role) && out_of.after_giving_way(role) == [true; 2]
                })
                .or_else(|| {
                    in_cycles
                        .iter()
                        .find(|role| !inherited.contains_key(**role))
                })
                .or_else(|| {
                    in_cycles.iter().find(|role| {
                        let out_after = out_of.after_giving_way(role);
                        (0..2).any(|at16| in_a_cycle_at(role, at16) && out_after[at16])
                    })
                })
                .or_else(|| in_cycles.iter().find(|role| names_none_of_it(role)))
                .map(|role| (*role).clone())
                .unwrap_or_else(|| {
                    // `inherited` is a settled level, so it makes no cycle,
                    // and some role in each cycle here has an inherited
                    // value outside it, or none.
                    debug_assert!(false, "no role breaks a cycle over a settled level");
                    in_cycles[0].clone()
                });
            giving_way.insert(first);
        }
        let mut gave_way = Vec::new();
        while let Some(role) = giving_way.pop_first() {
            if !laid.remove(&role) {
                continue;
            }
            gave_way.push(role.clone());
            lost.push((round, role.clone()));
            match inherited.get(&role) {
                Some(spec) => {
                    out.insert(role, spec.clone());
                }
                None => {
                    out.remove(&role);
                    if let Some(by) = named_by.get(&role) {
                        giving_way.extend(by.iter().filter(|r| laid.contains(*r)).cloned());
                    }
                }
            }
        }
        round += 1;
        if walked {
            // A cycle through a role that gave way may be gone, or a new one
            // through it come: walk those roles again.
            let mut rewalk = Vec::new();
            for role in gave_way {
                for id in cycle_of.remove(&role).into_iter().flatten().flatten() {
                    for (member, at16) in std::mem::take(&mut cycles[id]) {
                        if let Some(of) = cycle_of.get_mut(&member) {
                            of[usize::from(at16)] = None;
                            if *of == [None, None] {
                                cycle_of.remove(&member);
                            }
                        }
                        rewalk.push(member);
                    }
                }
                rewalk.push(role);
            }
            let rewalk: Vec<String> = rewalk.into_iter().filter(|r| out.contains_key(r)).collect();
            record_cycles(&mut cycles, &mut cycle_of, cycles_from(&out, &rewalk));
        }
    }
    // A role whose own value now resolves takes it back, the last to give
    // way first, until none does: as no other role changes with it, the
    // level then resolves as a whole, so none is lost that could keep its
    // own value alone.
    let mut kept_back = std::collections::BTreeSet::new();
    loop {
        let mut any = false;
        for (_, role) in lost.iter().rev() {
            if kept_back.contains(role) {
                continue;
            }
            let before = out.insert(role.clone(), own[role].clone());
            if check(&out, role).is_ok() {
                kept_back.insert(role.clone());
                any = true;
                continue;
            }
            match before {
                Some(before) => out.insert(role.clone(), before),
                None => out.remove(role),
            };
        }
        if !any {
            break;
        }
    }
    // Each role still lost has one warning, why its own value does not
    // resolve over the settled level, those of a round in order by name.
    let mut still_lost: Vec<&(usize, String)> = lost
        .iter()
        .filter(|(_, role)| !kept_back.contains(role))
        .collect();
    still_lost.sort();
    for (_, role) in still_lost {
        let before = out.insert(role.clone(), own[role].clone());
        let err = check(&out, role);
        match before {
            Some(before) => out.insert(role.clone(), before),
            None => out.remove(role),
        };
        let err = match err {
            Err(Unresolved::NotARole(target)) if own.contains_key(&target) => {
                format!("refers to {target:?}, which gave way with nothing below")
            }
            Err(Unresolved::NotARole(target)) if past_max.contains(&target) => {
                format!("refers to {target:?}, which is past the most roles a theme has")
            }
            Err(err) => err.to_string(),
            Ok(()) => {
                debug_assert!(false, "{role} would resolve with its own value");
                "does not resolve with the rest".to_owned()
            }
        };
        warnings.push(format!(
            "{}: role {role:?}: {err}; using {}",
            label_of(role),
            fallback(role)
        ));
    }
    out
}

/// Whether a role in a cycle giving way would leave it in none, over the
/// level as it stands: given its inherited value, it is still in a cycle at
/// a depth where a role that value names there reaches it: it reaches a
/// role of its own cycle at that depth, or, in none there, the role itself.
/// A role whose inherited value names a role of its own cycle at that
/// depth stays in it, unwalked; else what reaches the cycle is walked once
/// per round, backwards along the roles that name each other.
struct OutOfCycles<'a> {
    out: &'a BTreeMap<String, RoleSpec>,
    inherited: &'a BTreeMap<String, RoleSpec>,
    cycles: &'a [Vec<(String, bool)>],
    cycle_of: &'a BTreeMap<String, [Option<usize>; 2]>,
    /// Who names each role at each depth (`[richer, 16-colour]`), indexed
    /// when first asked.
    named_by_at_depth: Option<[std::collections::HashMap<&'a str, Vec<&'a str>>; 2]>,
    /// The roles that reach each cycle, by its index.
    reaching_cycle: std::collections::HashMap<usize, std::collections::HashSet<&'a str>>,
    /// What [`OutOfCycles::after_giving_way`] found, by role.
    found: std::collections::HashMap<&'a str, [bool; 2]>,
}

impl<'a> OutOfCycles<'a> {
    fn new(
        out: &'a BTreeMap<String, RoleSpec>,
        inherited: &'a BTreeMap<String, RoleSpec>,
        cycles: &'a [Vec<(String, bool)>],
        cycle_of: &'a BTreeMap<String, [Option<usize>; 2]>,
    ) -> Self {
        OutOfCycles {
            out,
            inherited,
            cycles,
            cycle_of,
            named_by_at_depth: None,
            reaching_cycle: Default::default(),
            found: Default::default(),
        }
    }

    /// The roles that reach any of `to` at a depth, `to` included.
    fn reaching(
        named_by_at_depth: &std::collections::HashMap<&'a str, Vec<&'a str>>,
        to: impl IntoIterator<Item = &'a str>,
    ) -> std::collections::HashSet<&'a str> {
        let mut seen: std::collections::HashSet<&str> = to.into_iter().collect();
        let mut next: Vec<&str> = seen.iter().copied().collect();
        while let Some(role) = next.pop() {
            for by in named_by_at_depth.get(role).into_iter().flatten() {
                if seen.insert(by) {
                    next.push(by);
                }
            }
        }
        seen
    }

    /// Whether `role` giving way leaves it in no cycle, at the richer
    /// depths and at the 16-colour one.
    fn after_giving_way(&mut self, role: &'a String) -> [bool; 2] {
        if let Some(found) = self.found.get(role.as_str()) {
            return *found;
        }
        let Some(spec) = self.inherited.get(role) else {
            return [true; 2];
        };
        let mut out_of = [true; 2];
        for at16 in [false, true] {
            let targets = spec.referenced_roles(at16);
            if targets.is_empty() {
                continue;
            }
            let d = usize::from(at16);
            let cycle = self.cycle_of.get(role).and_then(|ids| ids[d]);
            if let Some(id) = cycle
                && targets
                    .iter()
                    .any(|t| self.cycles[id].iter().any(|(m, _)| m == t))
            {
                out_of[d] = false;
                continue;
            }
            let out = self.out;
            let named_by_at_depth = &self.named_by_at_depth.get_or_insert_with(|| {
                let mut named_by_at_depth: [std::collections::HashMap<&str, Vec<&str>>; 2] =
                    Default::default();
                for (role, spec) in out {
                    for at16 in [false, true] {
                        for target in spec.referenced_roles(at16) {
                            named_by_at_depth[usize::from(at16)]
                                .entry(target)
                                .or_default()
                                .push(role.as_str());
                        }
                    }
                }
                named_by_at_depth
            })[d];
            let reaches = match cycle {
                Some(id) => {
                    let cycles = self.cycles;
                    self.reaching_cycle.entry(id).or_insert_with(|| {
                        Self::reaching(
                            named_by_at_depth,
                            cycles[id].iter().map(|(m, _)| m.as_str()),
                        )
                    })
                }
                None => &Self::reaching(named_by_at_depth, [role.as_str()]),
            };
            out_of[d] = !targets.iter().any(|t| reaches.contains(t));
        }
        self.found.insert(role.as_str(), out_of);
        out_of
    }
}

/// The cycles among the roles reached from `from` in `roles`, each at the
/// 16-colour depth (`true`) or at the richer ones: each one's roles, which
/// come back to themselves at that depth through the roles their values
/// name there ([`RoleSpec::referenced_roles`]). Tarjan's strongly connected
/// components of more than one role, or of a role naming itself, over each
/// role at each depth, walking only what `from` reaches.
fn cycles_from<'a, 'f>(
    roles: &'a BTreeMap<String, RoleSpec>,
    from: impl IntoIterator<Item = &'f String>,
) -> Vec<Vec<(&'a str, bool)>> {
    type Node<'a> = (&'a str, bool);
    struct Walk<'a> {
        roles: &'a BTreeMap<String, RoleSpec>,
        nodes: Vec<Node<'a>>,
        index_of: std::collections::HashMap<Node<'a>, usize>,
        edges: Vec<Vec<&'a str>>,
        low: Vec<usize>,
        on_stack: Vec<bool>,
        stack: Vec<usize>,
    }
    impl<'a> Walk<'a> {
        /// Number `node` and put it on the stack.
        fn visit(&mut self, node: Node<'a>) -> usize {
            let at = self.nodes.len();
            self.index_of.insert(node, at);
            self.nodes.push(node);
            let roles = self.roles;
            self.edges.push(
                roles[node.0]
                    .referenced_roles(node.1)
                    .into_iter()
                    .filter_map(|t| roles.get_key_value(t).map(|(k, _)| k.as_str()))
                    .collect(),
            );
            self.low.push(at);
            self.on_stack.push(true);
            self.stack.push(at);
            at
        }
    }
    let mut w = Walk {
        roles,
        nodes: Vec::new(),
        index_of: Default::default(),
        edges: Vec::new(),
        low: Vec::new(),
        on_stack: Vec::new(),
        stack: Vec::new(),
    };
    let mut out = Vec::new();
    for start in from {
        let Some((start, _)) = roles.get_key_value(start.as_str()) else {
            continue;
        };
        for at16 in [false, true] {
            let start = (start.as_str(), at16);
            if w.index_of.contains_key(&start) {
                continue;
            }
            let first = w.visit(start);
            // (node, next of its targets to look at)
            let mut walk = vec![(first, 0)];
            while let Some(&(v, edge)) = walk.last() {
                if let Some(&target) = w.edges[v].get(edge) {
                    walk.last_mut().expect("walking").1 += 1;
                    match w.index_of.get(&(target, at16)).copied() {
                        None => {
                            let next = w.visit((target, at16));
                            walk.push((next, 0));
                        }
                        Some(t) if w.on_stack[t] => w.low[v] = w.low[v].min(t),
                        Some(_) => {}
                    }
                    continue;
                }
                walk.pop();
                if let Some(&(parent, _)) = walk.last() {
                    w.low[parent] = w.low[parent].min(w.low[v]);
                }
                if w.low[v] == v {
                    let mut component = Vec::new();
                    while let Some(t) = w.stack.pop() {
                        w.on_stack[t] = false;
                        component.push(t);
                        if t == v {
                            break;
                        }
                    }
                    if component.len() > 1 || w.edges[v].contains(&w.nodes[v].0) {
                        out.push(component.into_iter().map(|t| w.nodes[t]).collect());
                    }
                }
            }
        }
    }
    out
}

/// Whether `role` resolves at every depth.
fn check(roles: &BTreeMap<String, RoleSpec>, role: &str) -> Result<(), Unresolved> {
    for depth in Depth::ALL {
        let target = Target {
            depth: Some(depth),
            hyperlinks: true,
        };
        Resolver::new(roles, target).role(role)?;
    }
    Ok(())
}

/// Whether a role name not among the CLI's is in a family the CLI owns, or
/// has no family at all, and so is a typo rather than a plugin's role.
fn is_reserved(role: &str) -> bool {
    match role.split_once('.') {
        None => true,
        Some((family, _)) => ROLE_FAMILIES.contains(&family),
    }
}

/// Roles resolved over `roles` at one [`Target`], each followed once.
///
/// Resolving a role follows the roles its value names there
/// ([`RoleSpec::referenced_roles`]), depth first, `fg` before `bg`, and
/// stops at the first that is not a role ([`Unresolved::NotARole`]) or is
/// already on the way to it ([`Unresolved::Cycle`]). The walk keeps its own
/// stack, so a long chain of references takes no call depth. A role that
/// resolves is kept, and a walk that reaches it again takes its style
/// rather than following it: that it resolves does not hang on the way to
/// it, as a role on that way that it reached would make a cycle through
/// both. An error does hang on the way (a cycle's roles are that way), so
/// it is not kept. So until a walk fails, each role and reference is
/// followed at most once, however many roles are asked about.
pub(crate) struct Resolver<'a> {
    roles: &'a BTreeMap<String, RoleSpec>,
    target: Target,
    resolved: BTreeMap<&'a str, Style>,
}

/// A role a [`Resolver`]'s walk is on: its name (`key` when it is one of
/// the resolver's roles), its value, the roles that value names, and the
/// next of them to follow.
struct Step<'a, 's> {
    name: &'s str,
    key: Option<&'a str>,
    spec: &'s RoleSpec,
    named: Vec<&'s str>,
    next: usize,
}

impl<'a> Resolver<'a> {
    pub(crate) fn new(roles: &'a BTreeMap<String, RoleSpec>, target: Target) -> Self {
        Resolver {
            roles,
            target,
            resolved: BTreeMap::new(),
        }
    }

    pub(crate) fn target(&self) -> Target {
        self.target
    }

    /// `role`'s style.
    fn role(&mut self, role: &str) -> Result<Style, Unresolved> {
        let (name, spec) = self
            .roles
            .get_key_value(role)
            .ok_or_else(|| Unresolved::NotARole(role.to_owned()))?;
        self.role_as(name, spec)
    }

    /// The style of `name`, one of the roles, whose value is `spec`.
    fn role_as(&mut self, name: &'a str, spec: &'a RoleSpec) -> Result<Style, Unresolved> {
        match self.resolved.get(name) {
            Some(style) => Ok(style.clone()),
            None => self.walk(name, Some(name), spec),
        }
    }

    /// `spec`'s style as the value of a role named `name`, which need not
    /// be one of the roles: a logo's colour, or a role's default. When
    /// `name` is one of them, `spec` is walked by a resolver of its own,
    /// with nothing kept: a role this one kept may reach `name`, a cycle
    /// with `spec` in its place that taking it as resolved would hide.
    pub(crate) fn spec(&mut self, name: &str, spec: &RoleSpec) -> Result<Style, Unresolved> {
        if self.roles.contains_key(name) {
            return Resolver::new(self.roles, self.target).walk(name, None, spec);
        }
        self.walk(name, None, spec)
    }

    /// `spec`'s style as `name`'s value, every role it reaches resolved
    /// first and kept, and `key` too when given. Each role named is checked
    /// in turn for being no role, then for being on the way, and only then
    /// taken as resolved, so a value given under a role's own name that
    /// names that role is a cycle. A role taken as resolved must not reach
    /// `name` unless `spec` is `name`'s own value: [`Resolver::spec`] makes
    /// sure of it.
    fn walk<'s>(
        &mut self,
        name: &'s str,
        key: Option<&'a str>,
        spec: &'s RoleSpec,
    ) -> Result<Style, Unresolved>
    where
        'a: 's,
    {
        let at16 = self.target.depth == Some(Depth::Ansi16);
        let step = |name, key, spec: &'s RoleSpec| Step {
            name,
            key,
            spec,
            named: spec.referenced_roles(at16),
            next: 0,
        };
        let first = step(name, key, spec);
        if !first.named.contains(&name)
            && let Some(style) = self.style(spec)
        {
            return Ok(self.keep(key, style));
        }
        let mut on_the_way: BTreeSet<&'s str> = BTreeSet::from([name]);
        let mut way = vec![first];
        loop {
            let top = way.last_mut().expect("a walk is on a role");
            if let Some(&named) = top.named.get(top.next) {
                top.next += 1;
                let Some((named, spec)) = self.roles.get_key_value(named) else {
                    return Err(Unresolved::NotARole(named.to_owned()));
                };
                if on_the_way.contains(named.as_str()) {
                    let cycle = way.iter().map(|s| s.name).chain([named.as_str()]);
                    return Err(Unresolved::Cycle(cycle.map(str::to_owned).collect()));
                }
                if !self.resolved.contains_key(named.as_str()) {
                    on_the_way.insert(named);
                    way.push(step(named, Some(named), spec));
                }
                continue;
            }
            let done = way.pop().expect("a walk is on a role");
            on_the_way.remove(done.name);
            let style = self
                .style(done.spec)
                .expect("a role named is resolved first");
            let style = self.keep(done.key, style);
            if way.is_empty() {
                return Ok(style);
            }
        }
    }

    /// `style`, kept as `key`'s when given.
    fn keep(&mut self, key: Option<&'a str>, style: Style) -> Style {
        if let Some(key) = key {
            self.resolved.insert(key, style.clone());
        }
        style
    }

    /// `spec`'s style from the roles it names, None while one of them is
    /// not resolved.
    fn style(&self, spec: &RoleSpec) -> Option<Style> {
        match spec {
            RoleSpec::Ref(role) => self.resolved.get(role.as_str()).cloned(),
            RoleSpec::None => Some(Style::default()),
            RoleSpec::Style(style) => {
                let unresolved = std::cell::Cell::new(false);
                let style = resolve_style(style, self.target, &|role| {
                    let Some(s) = self.resolved.get(role) else {
                        unresolved.set(true);
                        return None;
                    };
                    s.fg.or(s.bg)
                });
                (!unresolved.get()).then_some(style)
            }
        }
    }
}

/// Why a role does not resolve.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Unresolved {
    /// It refers, maybe through others, to this role, which is not there.
    NotARole(String),
    /// Its references come back to a role: the roles in turn, that one
    /// last.
    Cycle(Vec<String>),
}

impl std::fmt::Display for Unresolved {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Unresolved::NotARole(role) => write!(f, "refers to {role:?}, which is not a role"),
            Unresolved::Cycle(roles) => {
                write!(f, "its references make a cycle ({})", roles.join(" -> "))
            }
        }
    }
}

/// `spec` at `target`, `colour_of` giving the colour a `"@role"` colour
/// takes.
fn resolve_style(
    spec: &StyleSpec,
    target: Target,
    colour_of: &dyn Fn(&str) -> Option<Colour>,
) -> Style {
    let spec = match (&spec.sixteen, target.depth) {
        (Some(sixteen), Some(Depth::Ansi16)) => sixteen,
        _ => spec,
    };
    let colour = |c: &Option<ColourSpec>| {
        c.as_ref()
            .and_then(|c| resolve_colour(c, target.depth, colour_of))
    };
    let fg = colour(&spec.fg);
    let bg = colour(&spec.bg);
    let on = |a: Attr| match a {
        Attr::Off => false,
        Attr::On => true,
        Attr::Hyperlinks => target.hyperlinks,
    };
    Style {
        fg,
        bg,
        bold: on(spec.bold),
        dim: on(spec.dim),
        italic: on(spec.italic),
        underline: on(spec.underline),
        reverse: on(spec.reverse),
        raw: spec.sgr.clone(),
    }
}

/// `spec` at `depth`, `colour_of` giving the colour a `"@role"` takes.
fn resolve_colour(
    spec: &ColourSpec,
    depth: Option<Depth>,
    colour_of: &dyn Fn(&str) -> Option<Colour>,
) -> Option<Colour> {
    let at = |rgb: [u8; 3]| match depth {
        Some(Depth::TrueColor) | None => Colour::Rgb(rgb[0], rgb[1], rgb[2]),
        Some(Depth::Ansi256) => Colour::Index(nearest256(rgb)),
        Some(Depth::Ansi16) => Colour::Ansi(nearest16(rgb)),
    };
    let index = |i: u8| match depth {
        Some(Depth::Ansi16) => Colour::Ansi(nearest16(rgb256(i))),
        _ => Colour::Index(i),
    };
    let sixteen = Some(Depth::Ansi16);
    match spec {
        ColourSpec::Ref(role) => colour_of(role),
        ColourSpec::Default => None,
        ColourSpec::Ansi(n) => Some(Colour::Ansi(*n)),
        ColourSpec::Index(i) => Some(index(*i)),
        ColourSpec::Rgb(rgb) => Some(at(*rgb)),
        ColourSpec::Tiers { i16: Some(n), .. } if depth == sixteen => n.map(Colour::Ansi),
        ColourSpec::Tiers { rgb: Some(rgb), .. }
            if depth != Some(Depth::Ansi256) && depth != sixteen =>
        {
            Some(at(*rgb))
        }
        ColourSpec::Tiers { i256: Some(i), .. } if depth != sixteen => Some(Colour::Index(*i)),
        ColourSpec::Tiers { rgb: Some(rgb), .. } => Some(at(*rgb)),
        ColourSpec::Tiers { i256: Some(i), .. } => Some(index(*i)),
        ColourSpec::Tiers {
            i16: Some(n), ansi, ..
        } => n.or(ansi.flatten()).map(Colour::Ansi),
        ColourSpec::Tiers { ansi, .. } => ansi.flatten().map(Colour::Ansi),
    }
}

impl Theme {
    /// The built-in theme file `name`.
    pub fn builtin(name: &str) -> Option<Theme> {
        builtin_names().any(|n| n == name).then(|| {
            Library::default()
                .load(name)
                .expect("a built-in theme loads")
        })
    }

    /// The default family's dark variant with its background known.
    pub fn aspect_dark() -> Theme {
        Theme::builtin("aspect-dark").expect("aspect-dark is built in")
    }

    /// This theme for a background nobody could tell: every role in
    /// [`Theme::follow_terminal`] takes its `ansi` colour (else its `16` one)
    /// or its `16` style, at every depth. They settle as a level over the
    /// theme (`settle`): one whose terminal colours do not resolve among
    /// the others' (a cycle that only following the terminal makes) keeps
    /// its colours for a known background, with a warning.
    pub fn following_terminal(self) -> Theme {
        self.following_terminal_with_sources(&BTreeMap::new())
    }

    /// [`Theme::following_terminal`], `sources` naming the override that
    /// set a role, for its warning.
    fn following_terminal_with_sources(mut self, sources: &BTreeMap<String, String>) -> Theme {
        let swapped: BTreeMap<String, RoleSpec> = self
            .follow_terminal
            .iter()
            .filter_map(|role| {
                let spec = self.roles.get(role)?;
                Some((role.clone(), spec.following_terminal()))
            })
            .collect();
        let theme = format!("theme {:?}", self.name);
        let label_of = |role: &str| {
            let source = sources.get(role).unwrap_or(&theme);
            format!("{source}, following the terminal")
        };
        self.roles = settle(
            &label_of,
            std::mem::take(&mut self.roles),
            swapped,
            &BTreeSet::new(),
            "its colours for a known background",
            &mut self.warnings,
        );
        self.follows_terminal = true;
        self
    }

    /// The names of the roles this theme sets, the CLI's and any plugin's.
    pub fn roles(&self) -> impl Iterator<Item = &str> {
        self.roles.keys().map(String::as_str)
    }
}

/// A role at a palette's depth: its style and SGR parameters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub style: Style,
    /// The SGR parameters (`1;38;5;203`), empty for no styling.
    pub params: String,
}

impl Entry {
    fn of(style: Style, depth: Option<Depth>) -> Entry {
        let params = match depth {
            Some(_) => style.params(),
            None => String::new(),
        };
        Entry { style, params }
    }

    /// The opening escape, `ESC[…m`, or empty.
    pub fn sgr(&self) -> String {
        sgr(&self.params)
    }

    /// Only the foreground, or with `background` the background, as an
    /// escape; empty when it has none.
    pub fn colour_sgr(&self, background: bool) -> String {
        if self.params.is_empty() {
            return String::new();
        }
        let c = if background {
            self.style.bg
        } else {
            self.style.fg
        };
        c.map(|c| sgr(&c.params(background))).unwrap_or_default()
    }
}

/// `ESC[<params>m`, or empty for no parameters.
pub fn sgr(params: &str) -> String {
    if params.is_empty() {
        String::new()
    } else {
        format!("\x1b[{params}m")
    }
}

/// The SGR reset.
pub const RESET: &str = "\x1b[0m";

/// One of the CLI's own severity lines, `LABEL:rest`: `label` in `sgr` (a
/// role's, as [`Palette::sgr`] gives it; empty leaves it plain), the colon
/// and `rest` outside it. The one definition of how an `INFO:` line the CLI
/// writes looks, wherever it is written.
pub fn label_line(sgr: &str, label: &str, rest: &str) -> String {
    if sgr.is_empty() {
        format!("{label}:{rest}")
    } else {
        format!("{sgr}{label}{RESET}:{rest}")
    }
}

/// A theme rendered at one depth, or at none (no SGR at all). Ungated: a
/// caller still asks whether its stream takes colour.
#[derive(Debug, Clone)]
pub struct Palette {
    theme: Theme,
    target: Target,
    entries: BTreeMap<String, Entry>,
    /// The theme's logo's rows drawn at this depth ([`Palette::logo`]).
    logo: Option<Vec<String>>,
}

impl Palette {
    /// `theme` at `depth`, a `"hyperlinks"` attribute on when `hyperlinks`.
    pub fn new(theme: Theme, depth: Option<Depth>, hyperlinks: bool) -> Palette {
        let target = Target { depth, hyperlinks };
        let mut resolver = Resolver::new(&theme.roles, target);
        let entries = theme
            .roles
            .iter()
            .map(|(role, spec)| {
                let style = resolver.role_as(role, spec).unwrap_or_default();
                (role.clone(), Entry::of(style, depth))
            })
            .collect();
        let logo = theme.logo.as_ref().map(|l| l.styled(&mut resolver));
        Palette {
            theme,
            target,
            entries,
            logo,
        }
    }

    /// `aspect-dark` at `depth`, background known: for a caller with no
    /// process theme, such as a test.
    pub fn aspect_dark(depth: Depth) -> Palette {
        Palette::new(Theme::aspect_dark(), Some(depth), false)
    }

    /// No SGR at all.
    pub fn plain() -> Palette {
        Palette::new(Theme::aspect_dark(), None, false)
    }

    pub fn theme(&self) -> &Theme {
        &self.theme
    }

    /// The depth, None when the palette writes no SGR.
    pub fn depth(&self) -> Option<Depth> {
        self.target.depth
    }

    /// Whether a `"hyperlinks"` attribute is on.
    pub fn hyperlinks(&self) -> bool {
        self.target.hyperlinks
    }

    /// Whether Bazel's own colours take the `bazel.*` roles.
    pub fn bazel_colors(&self) -> BazelColors {
        self.theme.bazel_colors.unwrap_or(DEFAULT_BAZEL_COLORS)
    }

    /// `role`, None for a role the theme does not have.
    pub fn entry(&self, role: &str) -> Option<&Entry> {
        self.entries.get(role)
    }

    /// `role`, or for one the theme does not have, `default` (a role value
    /// such as `"@highlight"`) resolved against the theme.
    pub fn entry_or(&self, role: &str, default: Option<&Value>) -> Result<Entry, String> {
        if let Some(e) = self.entries.get(role) {
            return Ok(e.clone());
        }
        match default {
            Some(v) => {
                let spec = RoleSpec::parse(v)?;
                let style = Resolver::new(&self.theme.roles, self.target)
                    .spec(role, &spec)
                    .map_err(|e| e.to_string())?;
                Ok(Entry::of(style, self.target.depth))
            }
            None => Err(format!(
                "{role:?} is not a role of theme {:?}{}",
                self.theme.name,
                did_you_mean(role, self.entries.keys().map(String::as_str))
            )),
        }
    }

    /// `role`'s SGR parameters, empty for no styling or a role the theme does
    /// not have.
    pub fn params(&self, role: &str) -> &str {
        self.entries.get(role).map_or("", |e| &e.params)
    }

    /// `role`'s opening escape, or empty.
    pub fn sgr(&self, role: &str) -> String {
        sgr(self.params(role))
    }

    /// `text` in `role`, then a reset; `text` alone when the role has no
    /// styling.
    pub fn paint(&self, role: &str, text: &str) -> String {
        match self.params(role) {
            "" => text.to_string(),
            p => format!("\x1b[{p}m{text}{RESET}"),
        }
    }

    /// `role`'s style, None for a role the theme does not have.
    pub fn style(&self, role: &str) -> Option<&Style> {
        self.entries.get(role).map(|e| &e.style)
    }

    /// The theme's logo's rows drawn at this depth ([`Logo::styled`]),
    /// plain where the palette writes no SGR; None for a theme with none.
    pub fn logo(&self) -> Option<&[String]> {
        self.logo.as_deref()
    }
}

/// One source of theme settings: the user's or the repository's
/// `config.json`, or the user's or the repository's `config.axl`. Every
/// field is optional.
#[derive(Debug, Clone, Default)]
pub struct Layer {
    /// Named in warnings: a file, and the key or call.
    pub source: String,
    /// Whether `source` is a `config.json`, whose keys a warning spells
    /// under `"settings"."theme"` ([`Layer::spelled`]).
    pub in_settings: bool,
    /// A theme or family name, or a theme object written in place.
    pub theme: Option<Value>,
    /// The family's variant: `Some(None)` is an explicit `auto`.
    pub appearance: Option<Option<Appearance>>,
    pub bazel_colors: Option<BazelColors>,
    /// Whether the console shows the theme's icons under its layouts
    /// ([`Theme::show_icons`]), over the theme's own.
    pub show_icons: Option<bool>,
    /// Whether the console prints the theme's logo card as its banner
    /// ([`Theme::show_logo`]), over the theme's own.
    pub show_logo: Option<bool>,
    /// Role overrides for whichever theme is selected: role names to values,
    /// and `dark` and `light` to overrides for that appearance only.
    pub roles: serde_json::Map<String, Value>,
    /// Themes this source defines, by name.
    pub themes: BTreeMap<String, Value>,
}

impl Layer {
    /// `key` of this layer as a warning names it: `"roles"` in a
    /// `config.axl`'s `ctx.theme`, `"settings"."theme"."roles"` in a
    /// `config.json` (a key of the theme's own, `theme.roles`, as it is).
    pub fn spelled(&self, key: &str) -> String {
        if !self.in_settings {
            return format!("{} \"{key}\"", self.source);
        }
        let key = if key == "theme" || key.starts_with("theme.") {
            key.to_owned()
        } else {
            format!("theme.{key}")
        };
        format!("{} {}", self.source, spelled_setting(&key))
    }

    /// The theme settings of `config.json` as a layer. `theme` is a name, a
    /// selection (`{"name", "appearance", "bazel_colors", "show_icons",
    /// "show_logo", "roles"}`, any of
    /// them; `color_depth` is the caller's), or a theme written in place (an object with `extends` or
    /// `family`). A value of the wrong shape is a warning in `warnings` and
    /// left out.
    pub fn from_config_json(
        source: &str,
        theme: Option<&Value>,
        themes: BTreeMap<String, Value>,
        warnings: &mut Vec<String>,
    ) -> Layer {
        let mut layer = Layer {
            source: source.to_string(),
            in_settings: true,
            themes,
            ..Layer::default()
        };
        fn setting(
            key: &str,
            value: Option<&Value>,
            layer: &mut Layer,
            warnings: &mut Vec<String>,
        ) {
            let Some(v) = value else { return };
            let warned = |e: String| format!("{}: {e}; ignoring it", layer.spelled(key));
            if key.ends_with("appearance") {
                match Appearance::parse_setting(v) {
                    Ok(a) => layer.appearance = Some(a),
                    Err(e) => warnings.push(warned(e)),
                }
            } else {
                match BazelColors::parse(v) {
                    Ok(b) => layer.bazel_colors = Some(b),
                    Err(e) => warnings.push(warned(e)),
                }
            }
        }
        match theme {
            None => {}
            Some(Value::String(name)) => layer.theme = Some(Value::String(name.clone())),
            Some(def @ Value::Object(map))
                if map.contains_key("extends") || map.contains_key("family") =>
            {
                layer.theme = Some(def.clone())
            }
            Some(Value::Object(map)) => {
                for (key, v) in map {
                    match key.as_str() {
                        "name" => match v {
                            Value::String(_) => layer.theme = Some(v.clone()),
                            _ => warnings.push(format!(
                                "{}: {} is not a theme or family name; ignoring it",
                                layer.spelled("theme.name"),
                                quoted(v)
                            )),
                        },
                        "appearance" => setting("theme.appearance", Some(v), &mut layer, warnings),
                        "bazel_colors" => {
                            setting("theme.bazel_colors", Some(v), &mut layer, warnings)
                        }
                        "show_icons" | "show_logo" => match v {
                            Value::Bool(b) => {
                                let slot = match key.as_str() {
                                    "show_icons" => &mut layer.show_icons,
                                    _ => &mut layer.show_logo,
                                };
                                *slot = Some(*b);
                            }
                            _ => warnings.push(format!(
                                "{}: {} is not true or false; ignoring it",
                                layer.spelled(&format!("theme.{key}")),
                                quoted(v)
                            )),
                        },
                        "roles" => match v {
                            Value::Object(roles) => layer.roles = roles.clone(),
                            _ => warnings.push(format!(
                                "{}: {} is not an object of roles; ignoring it",
                                layer.spelled("theme.roles"),
                                quoted(v)
                            )),
                        },
                        // `config.json`'s reader names a key it does not read,
                        // with a "did you mean" (`crate::config_json`).
                        _ => {}
                    }
                }
            }
            Some(other) => warnings.push(format!(
                "{}: {} is not a theme name, a family name or an object; ignoring it",
                layer.spelled("theme"),
                quoted(other)
            )),
        }
        layer
    }
}

/// The theme a process uses, from `layers` in precedence order (the user's
/// `config.json`, the repository's, the user's `config.axl`, the
/// repository's):
///
/// * The theme: `aspect_theme` (`ASPECT_THEME`), else the first layer that
///   names one, else the built-in family `default_family` gives, asked only
///   then. A family's variant is the `appearance` of the first layer that
///   sets one, an explicit `auto` included; with `auto`, or none set, it is
///   what `probe` sees ([`Library::choose`]). `probe` is called at most once,
///   and only then.
/// * `bazel_colors`, `show_icons` and `show_logo`: the first layer's that
///   sets each, else the theme's.
/// * Role overrides: every layer's, the last first, so a higher layer's
///   override wins and a lower one's applies to whatever theme is selected.
///   Each layer's overrides for every appearance come before those for the
///   theme's own (`dark` or `light`). A bad override is a warning naming its
///   source, and the role keeps the value below it; a layer settles the same
///   whatever the order of its keys (see `overlay`).
///
/// With the background unknown, the theme's `follow_terminal` roles then
/// take the terminal's own colours, overrides included. A name that cannot
/// be had is reported in the theme's warnings and [`DEFAULT_FAMILY`] is used
/// instead; a default family whose theme file of the user's own does not
/// load, the built-in one. Whether a stream takes colour at all is the caller's to decide
/// first.
pub fn select(
    aspect_theme: Option<&str>,
    layers: &[Layer],
    library: &Library,
    default_family: &dyn Fn() -> &'static str,
    probe: &mut dyn FnMut() -> Seen,
) -> Theme {
    let mut once = None;
    let mut probe = move || *once.get_or_insert_with(&mut *probe);
    let probe: &mut dyn FnMut() -> Seen = &mut probe;
    let appearance = layers.iter().find_map(|l| l.appearance).flatten();
    // A theme file of the user's own may shadow a built-in family's and not
    // load: the built-in is used then.
    let family = |name: &str, probe: &mut dyn FnMut() -> Seen| {
        library
            .choose_variant(name, appearance, probe)
            .unwrap_or_else(|e| {
                let (mut theme, follow) = Library::default()
                    .choose_variant(name, appearance, probe)
                    .expect("the built-in families load");
                theme
                    .warnings
                    .insert(0, format!("{e}; using the built-in {name:?}"));
                (theme, follow)
            })
    };
    let fallback = |probe: &mut dyn FnMut() -> Seen, warning: String| {
        let (mut theme, follow) = family(DEFAULT_FAMILY, probe);
        theme
            .warnings
            .insert(0, format!("{warning}; using {DEFAULT_FAMILY:?}"));
        (theme, follow)
    };
    let named = match aspect_theme {
        Some(name) => Some(("ASPECT_THEME".to_string(), Value::String(name.to_string()))),
        None => layers
            .iter()
            .find_map(|l| l.theme.clone().map(|t| (l.spelled("theme"), t))),
    };
    let (mut theme, follow) = match named {
        None => family(default_family(), probe),
        Some((_, def @ Value::Object(_))) => (library.inline(&def), false),
        Some((source, Value::String(name))) => {
            match library.choose_variant(&name, appearance, probe) {
                Ok(chosen) => chosen,
                Err(e) => fallback(probe, format!("{source}: {e}")),
            }
        }
        Some((source, other)) => fallback(
            probe,
            format!("{source}: {} is not a theme", quoted(&other)),
        ),
    };
    if let Some(bazel_colors) = layers.iter().find_map(|l| l.bazel_colors) {
        theme.bazel_colors = Some(bazel_colors);
    }
    if let Some(show_icons) = layers.iter().find_map(|l| l.show_icons) {
        theme.show_icons = show_icons;
    }
    if let Some(show_logo) = layers.iter().find_map(|l| l.show_logo) {
        theme.show_logo = show_logo;
    }
    // The override that set each role it set, for a warning when it then
    // follows the terminal.
    let mut sources: BTreeMap<String, String> = BTreeMap::new();
    for layer in layers.iter().rev() {
        let appearance_key = |k: &str| k == "dark" || k == "light";
        let every: serde_json::Map<String, Value> = layer
            .roles
            .iter()
            .filter(|(k, _)| !appearance_key(k))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        let own = match layer.roles.get(theme.appearance.name()) {
            Some(Value::Object(roles)) => roles.clone(),
            Some(other) => {
                theme.warnings.push(format!(
                    "{}: {} is not an object of roles; ignoring it",
                    layer.spelled(&format!("roles.{}", theme.appearance.name())),
                    quoted(other)
                ));
                Default::default()
            }
            None => Default::default(),
        };
        for (label, roles) in [
            (layer.spelled("roles"), every),
            (
                layer.spelled(&format!("roles.{}", theme.appearance.name())),
                own,
            ),
        ] {
            if !roles.is_empty() {
                let mut warnings = Vec::new();
                theme.roles = overlay(&label, theme.roles.clone(), &roles, &mut warnings);
                theme.warnings.append(&mut warnings);
                for (role, value) in &roles {
                    let spec = RoleSpec::parse(value).ok();
                    if spec.is_some() && theme.roles.get(role) == spec.as_ref() {
                        sources.insert(role.clone(), label.clone());
                    }
                }
            }
        }
    }
    if follow {
        theme.following_terminal_with_sources(&sources)
    } else {
        theme
    }
}

/// The background `COLORFGBG` reports (`fg;bg` or `fg;default;bg`): of the
/// 16, light for 7 and 9 to 15; of the 256-colour palette beyond them, light
/// when its relative luminance is above a mid grey's; None when unknown.
pub fn background(colorfgbg: Option<&str>) -> Option<Appearance> {
    let bg: u8 = colorfgbg?.rsplit(';').next()?.trim().parse().ok()?;
    let light = if bg < 16 {
        bg >= 7 && bg != 8
    } else {
        let lin = |v: u8| {
            let v = f64::from(v) / 255.0;
            if v <= 0.04045 {
                v / 12.92
            } else {
                ((v + 0.055) / 1.055).powf(2.4)
            }
        };
        let [r, g, b] = rgb256(bg);
        0.2126 * lin(r) + 0.7152 * lin(g) + 0.0722 * lin(b) > 0.18
    };
    Some(if light {
        Appearance::Light
    } else {
        Appearance::Dark
    })
}

/// Whether the terminal is known to open OSC 8 links, from its environment:
/// iTerm2, WezTerm, VS Code, Ghostty, kitty, Windows Terminal, and VTE 0.50
/// and later; not Terminal.app, tmux, a CI log, or anything unknown.
pub fn hyperlinks(var: impl Fn(&str) -> Option<String>, ci: bool) -> bool {
    if ci || var("TMUX").is_some() {
        return false;
    }
    let program = var("TERM_PROGRAM");
    if matches!(
        program.as_deref(),
        Some("iTerm.app" | "WezTerm" | "vscode" | "ghostty")
    ) {
        return true;
    }
    if program.as_deref() == Some("Apple_Terminal") {
        return false;
    }
    var("KITTY_WINDOW_ID").is_some()
        || var("WT_SESSION").is_some()
        || var("VTE_VERSION")
            .and_then(|v| v.parse::<u32>().ok())
            .is_some_and(|v| v >= 5000)
}

/// The `theme.color_depth` setting: `"auto"` (None), 24, 256, 16 or 0
/// (Some(None): no colour), a number or the same written as a string; else
/// why not, without the key, which the caller names.
pub fn parse_depth(value: &Value) -> Result<Option<Option<Depth>>, String> {
    let err = || format!("{} is not auto, 24, 256, 16 or 0", quoted(value));
    let number = match value {
        Value::String(s) if s == "auto" => return Ok(None),
        Value::String(s) => s.parse::<u64>().ok(),
        Value::Number(n) => n.as_u64(),
        _ => None,
    };
    match number {
        Some(24) => Ok(Some(Some(Depth::TrueColor))),
        Some(256) => Ok(Some(Some(Depth::Ansi256))),
        Some(16) => Ok(Some(Some(Depth::Ansi16))),
        Some(0) => Ok(Some(None)),
        _ => Err(err()),
    }
}

/// The role overrides of `layers`, the lowest first, as one layer that
/// [`select`] lays as it lays them all: each layer's on top of those below
/// it, role by role; `dark` and `light` each merged role by role on their
/// own, a layer's own bucket over its flat roles; a layer's flat role
/// removing a lower layer's bucket value of it, as it lays over that; and a
/// value `select` would not take left out, so the one below stands: no
/// role, a bad value, or one that names a role (a reference, or a `fg` or
/// `bg` colour, its `16` style's included) that is none of the theme's and
/// that no layer so far (this one's flat roles included) sets to a value it
/// takes, counting one that reaches such a role. A role a layer sets to a
/// value that does not reach keeps the value below it, or is none at all,
/// so a reference to it reaches it only when there is one below, and a
/// style with one such colour gives way whole (`overlay`'s settling). Three
/// corners may settle differently laid at once than in turn, and this
/// follows neither: a reference to a role a bucket sets, roles that name
/// each other in a cycle, and new roles past [`MAX_ROLES`]. Linear in the
/// roles and the references among them.
pub fn merged_roles<'a>(
    layers: impl IntoIterator<Item = &'a serde_json::Map<String, Value>>,
) -> serde_json::Map<String, Value> {
    let known_names = role_names();
    let known: HashSet<&str> = known_names.iter().map(String::as_str).collect();
    let is_bucket = |key: &str| key == "dark" || key == "light";
    let named = |role: &str| known.contains(role) || !is_reserved(role);
    // The roles set flat so far to a value `select` takes: one whose every
    // named role (a reference's, or a `fg` or `bg` colour's, its `16`
    // style's included) is a theme's or one of these.
    let mut set: HashSet<String> = HashSet::new();
    let mut out = serde_json::Map::new();
    for roles in layers {
        let flat = || roles.iter().filter(|(k, _)| !is_bucket(k));
        let reaches = |set: &HashSet<String>, value: &Value| match RoleSpec::parse(value) {
            Ok(spec) => spec
                .referenced_roles_at_any_depth()
                .iter()
                .all(|t| known.contains(*t) || set.contains(*t)),
            Err(_) => false,
        };
        // This layer's flat roles join `set` once every role they name is
        // a theme's or in it: each waits on a count of the others, and the
        // last of those to join makes it ready.
        let mut waiting: HashMap<&str, usize> = HashMap::new();
        let mut awaited_by: HashMap<String, Vec<&str>> = HashMap::new();
        let mut ready: Vec<&str> = Vec::new();
        for (role, value) in flat() {
            if !named(role) || set.contains(role) {
                continue;
            }
            let Ok(spec) = RoleSpec::parse(value) else {
                continue;
            };
            let awaits: HashSet<&str> = spec
                .referenced_roles_at_any_depth()
                .into_iter()
                .filter(|t| !known.contains(*t) && !set.contains(*t))
                .collect();
            if awaits.is_empty() {
                ready.push(role);
                continue;
            }
            waiting.insert(role, awaits.len());
            for t in awaits {
                awaited_by.entry(t.to_owned()).or_default().push(role);
            }
        }
        while let Some(role) = ready.pop() {
            set.insert(role.to_owned());
            for by in awaited_by.remove(role).into_iter().flatten() {
                let count = waiting.get_mut(by).expect("a role awaiting another waits");
                *count -= 1;
                if *count == 0 {
                    ready.push(by);
                }
            }
        }
        let taken = |role: &str, value: &Value| named(role) && reaches(&set, value);
        for (role, value) in flat() {
            if !taken(role, value) {
                continue;
            }
            out.insert(role.clone(), value.clone());
            for bucket in ["dark", "light"] {
                if let Some(Value::Object(lower)) = out.get_mut(bucket) {
                    lower.remove(role);
                }
            }
        }
        for bucket in ["dark", "light"] {
            let Some(Value::Object(own)) = roles.get(bucket) else {
                continue;
            };
            let merged = out
                .entry(bucket)
                .or_insert_with(|| Value::Object(serde_json::Map::new()));
            if let Value::Object(merged) = merged {
                for (role, value) in own.iter().filter(|(r, v)| taken(r, v)) {
                    merged.insert(role.clone(), value.clone());
                }
            }
        }
    }
    out.retain(|k, v| {
        !(matches!(k.as_str(), "dark" | "light") && v == &Value::Object(Default::default()))
    });
    out
}

/// `key`, dotted, as `config.json` holds it under `"settings"`:
/// `"settings"."theme"."roles"`.
pub fn spelled_setting(key: &str) -> String {
    std::iter::once("settings")
        .chain(key.split('.'))
        .map(|part| format!("{part:?}"))
        .collect::<Vec<_>>()
        .join(".")
}

fn parse_json(source: &str, text: &str) -> Result<Value, String> {
    serde_json::from_str(text).map_err(|e| format!("failed to parse {source}: {e}"))
}

/// `"; did you mean \"x\"?"` for the closest of `candidates`, or empty.
fn did_you_mean<'a>(name: &str, candidates: impl Iterator<Item = &'a str>) -> String {
    candidates
        .map(|c| (edit_distance(name, c), c))
        .filter(|(d, c)| *d <= (name.len().max(c.len()) / 3).max(2))
        .min()
        .map(|(_, c)| format!("; did you mean {c:?}?"))
        .unwrap_or_default()
}

fn edit_distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut prev = row[0];
        row[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let next = (prev + usize::from(ca != *cb))
                .min(row[j] + 1)
                .min(row[j + 1] + 1);
            prev = row[j + 1];
            row[j + 1] = next;
        }
    }
    row[b.len()]
}

#[cfg(test)]
mod tests;
