use serde_json::json;

use super::*;

fn depth(n: u32) -> Depth {
    match n {
        24 => Depth::TrueColor,
        256 => Depth::Ansi256,
        16 => Depth::Ansi16,
        _ => unreachable!(),
    }
}

fn library(config: Value) -> Library {
    Library {
        config: match config {
            Value::Object(m) => m.into_iter().collect(),
            _ => BTreeMap::new(),
        },
        dir: None,
        extra: vec![],
    }
}

/// [`select`] with one layer naming `theme` and `appearance`, as a
/// `config.json` with only those keys does.
fn sel(
    aspect_theme: Option<&str>,
    theme: Option<&Value>,
    appearance: Option<Appearance>,
    lib: &Library,
    probe: &mut dyn FnMut() -> Seen,
) -> Theme {
    let layer = Layer {
        source: "config.json".into(),
        theme: theme.cloned(),
        appearance: appearance.map(Some),
        ..Layer::default()
    };
    select(aspect_theme, &[layer], lib, &|| DEFAULT_FAMILY, probe)
}

fn params(theme: &Theme, role: &str, d: u32) -> String {
    Palette::new(theme.clone(), Some(depth(d)), true)
        .params(role)
        .to_string()
}

/// `name` as `appearance` names it: forced, or for `unknown` with nothing seen.
fn chosen(lib: &Library, name: &str, appearance: &str) -> Theme {
    let forced = match appearance {
        "dark" => Some(Appearance::Dark),
        "light" => Some(Appearance::Light),
        _ => None,
    };
    lib.choose(name, forced, &mut || Seen::Unknown).unwrap()
}

/// `testdata/palette.txt` is every built-in family and single theme, in each
/// appearance, at every depth, with and without hyperlinks, as the design's
/// reference renderer (`palette-v2.sh`) draws it; `christmas`'s rows, which
/// that renderer has no design for, pin this crate's own rendering of it.
#[test]
fn every_builtin_matches_the_design() {
    let lib = Library::default();
    let mut palettes = BTreeMap::new();
    let mut lines = 0;
    for line in include_str!("testdata/palette.txt").lines() {
        let f: Vec<&str> = line.splitn(6, ' ').collect();
        let (name, appearance, d, links, role, want) = (f[0], f[1], f[2], f[3], f[4], f[5]);
        let palette = palettes
            .entry((name, appearance, d, links))
            .or_insert_with(|| {
                Palette::new(
                    chosen(&lib, name, appearance),
                    Some(depth(d.parse().unwrap())),
                    links == "yes",
                )
            });
        let want = if want == "-" { "" } else { want };
        assert_eq!(
            palette.params(role),
            want,
            "{name} {appearance} at {d}, hyperlinks {links}: {role}"
        );
        lines += 1;
    }
    assert_eq!(palettes.len(), 6 * 3 * 3 * 2);
    assert!(lines > 5000);
}

#[test]
fn every_builtin_loads_clean_and_resolves_every_role() {
    let names: Vec<&str> = builtin_names().collect();
    assert_eq!(names.len(), 10);
    let roles = role_names();
    assert!(roles.len() >= 55, "{roles:?}");
    for name in names {
        let theme = Theme::builtin(name).unwrap();
        assert!(theme.warnings.is_empty(), "{name}: {:?}", theme.warnings);
        assert!(!theme.description.is_empty(), "{name}");
        assert!(
            FAMILIES.contains(&theme.family.as_deref().unwrap()),
            "{name}"
        );
        assert!(theme.follow_terminal.len() >= 9, "{name}: inherited");
        for role in &roles {
            for d in Depth::ALL {
                for hyperlinks in [true, false] {
                    let target = Target {
                        depth: Some(d),
                        hyperlinks,
                    };
                    Resolver::new(&theme.roles, target)
                        .role(role)
                        .unwrap_or_else(|e| panic!("{name} {role} at {d:?}: {e}"));
                }
            }
        }
    }
    assert_eq!(Theme::builtin("_base").map(|t| t.name), None);
    assert!(Library::default().load("_base").is_err());
}

/// The console layout's roles and the full-screen console's
/// `prompt.border`, `hint.key` and `pane.border` default by reference, so
/// every built-in theme draws each as the role it names, and `task` and
/// `phase` as a bold accent; christmas, which sets those three,
/// `phase`, `phase.update` and its passed and failed verbs, is tested on
/// its own (`the_christmas_family`).
#[test]
fn the_console_layout_roles_follow_their_defaults_in_every_theme() {
    for name in builtin_names() {
        let theme = Theme::builtin(name).unwrap();
        for d in [24, 256, 16] {
            for (role, like) in [
                ("task.label", "text"),
                ("phase.title", "highlight"),
                ("phase.update", "muted"),
                ("phase.text", "text"),
                ("verdict.success", "success"),
                ("verdict.failure", "error"),
                ("verdict.cancelled", "warning"),
                ("verdict.verb", "highlight"),
                ("verdict.verb.passed", "highlight"),
                ("verdict.verb.flagged", "highlight"),
                ("verdict.verb.failed", "highlight"),
                ("verdict.verb.cancelled", "highlight"),
                ("prompt.border", "muted"),
                ("hint.key", "muted"),
                ("pane.border", "border"),
            ] {
                if theme.family.as_deref() == Some("christmas")
                    && matches!(
                        role,
                        "prompt.border"
                            | "hint.key"
                            | "pane.border"
                            | "phase.update"
                            | "verdict.verb.passed"
                            | "verdict.verb.failed"
                    )
                {
                    continue;
                }
                assert_eq!(
                    params(&theme, role, d),
                    params(&theme, like, d),
                    "{name} at {d}: {role}"
                );
            }
            let accent = params(&theme, "accent", d);
            let bold_accent = if accent.is_empty() {
                "1".to_owned()
            } else {
                format!("1;{accent}")
            };
            for role in ["task", "phase"] {
                if theme.family.as_deref() == Some("christmas") && role == "phase" {
                    continue;
                }
                assert_eq!(
                    params(&theme, role, d),
                    bold_accent,
                    "{name} at {d}: {role}"
                );
            }
        }
    }
}

#[test]
fn a_child_inherits_and_overrides_one_role_whole() {
    let lib = library(json!({
        "mine-dark": {"family": "mine", "appearance": "dark", "extends": "aspect-dark",
                      "roles": {"accent": "#ff8a3d", "label.error": {"fg": "red"}}}
    }));
    let mine = lib.load("mine-dark").unwrap();
    assert!(mine.warnings.is_empty(), "{:?}", mine.warnings);
    assert_eq!(
        mine.syntax_theme.as_deref(),
        Some("base16-ocean.dark"),
        "inherited"
    );
    assert_eq!(params(&mine, "accent", 24), "38;2;255;138;61");
    assert_eq!(params(&mine, "accent", 256), "38;5;209");
    assert_eq!(params(&mine, "heading", 24), "1;38;2;255;138;61", "derived");
    assert_eq!(
        params(&mine, "label.error", 256),
        "31",
        "bold dropped: whole-role"
    );
    assert_eq!(params(&mine, "muted", 256), "38;5;247", "untouched");
    let inline = lib.inline(&json!({"extends": "aspect-dark", "roles": {"muted": 250}}));
    assert_eq!(params(&inline, "muted", 256), "38;5;250");
    assert_eq!(params(&inline, "tip.id", 256), "38;5;250");
}

#[test]
fn settings_inherit_unless_the_child_sets_them() {
    let lib = library(json!({
        "quiet": {"extends": "aspect-dark", "bazel_colors": "bazel", "follow_terminal": ["error"]},
        "child": {"extends": "quiet"},
        "loud": {"extends": "quiet", "bazel_colors": "theme"},
        "bad": {"extends": "aspect-dark", "bazel_colors": "off", "follow_terminal": "error"},
    }));
    let child = lib.load("child").unwrap();
    assert_eq!(child.bazel_colors, Some(BazelColors::Bazel));
    assert_eq!(child.follow_terminal, ["error"]);
    assert_eq!(
        lib.load("loud").unwrap().bazel_colors,
        Some(BazelColors::Theme)
    );
    let bad = lib.load("bad").unwrap();
    assert_eq!(bad.bazel_colors, Some(BazelColors::Theme), "_base's");
    assert_eq!(bad.warnings.len(), 2, "{:?}", bad.warnings);
    assert!(
        bad.warnings[0].contains("\"bazel_colors\": \"off\" is neither theme nor bazel"),
        "{:?}",
        bad.warnings
    );
    let unknown = child.following_terminal();
    assert_eq!(params(&unknown, "error", 256), "31");
    assert_eq!(
        params(&unknown, "warning", 256),
        "38;5;221",
        "not in its list"
    );
}

/// `icons` and `marks` inherit name by name, a child's entry replacing its
/// parent's; `show_icons` and `show_logo` inherit unless the child sets them. An icon may be
/// `""`; a mark is one word, never empty.
#[test]
fn icons_and_marks_inherit_name_by_name() {
    let lib = library(json!({
        "parent": {"extends": "aspect-dark", "show_icons": true,
                   "icons": {"lint": "a", "phase.build": "b"},
                   "marks": {"passed": "+", "failed": "x"}},
        "child": {"extends": "parent", "icons": {"lint": "", "fix": "c"}, "marks": {"failed": "X"}},
        "quiet": {"extends": "parent", "show_icons": false, "show_logo": false},
        "card": {"extends": "aspect-dark", "show_logo": true},
        "card-child": {"extends": "card"},
    }));
    let child = lib.load("child").unwrap();
    assert!(child.warnings.is_empty(), "{:?}", child.warnings);
    fn pairs(m: &BTreeMap<String, String>) -> Vec<(&str, &str)> {
        m.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect()
    }
    assert_eq!(
        pairs(&child.icons),
        [("fix", "c"), ("lint", ""), ("phase.build", "b")]
    );
    assert_eq!(pairs(&child.marks), [("failed", "X"), ("passed", "+")]);
    assert!(child.show_icons, "inherited");
    assert!(!lib.load("quiet").unwrap().show_icons);
    assert!(
        lib.load("card-child").unwrap().show_logo,
        "show_logo inherited"
    );
    assert!(!lib.load("quiet").unwrap().show_logo);
    let plain = Theme::aspect_dark();
    assert!(plain.icons.is_empty() && plain.marks.is_empty() && !plain.show_icons);
    assert!(!plain.show_logo, "_base's is false");
    let inline = lib.inline(&json!({"extends": "parent", "marks": {"cancelled": "-"}}));
    assert_eq!(inline.marks.get("cancelled").map(String::as_str), Some("-"));
    assert_eq!(inline.marks.get("passed").map(String::as_str), Some("+"));
}

/// A bad `icons`, `marks`, `show_icons` or `show_logo` value is a warning, and the
/// entry, or the key, keeps its parent's.
#[test]
fn bad_icons_and_marks_warn_and_keep_the_parents() {
    let parent = json!({
        "extends": "aspect-dark",
        "show_icons": true,
        "icons": {"lint": "📜", "fix": "🎅", "release": "🎁", "reproduce": "🍪"},
        "marks": {"passed": "🎄", "flagged": "🔔", "failed": "🪨", "cancelled": "⛄"},
    });
    let lib = library(json!({"festive": parent, "t": {
        "extends": "festive",
        "icons": {"lint": 3, "fix": "a\u{1b}b", "release": "", "reproduce": "a\u{202e}b"},
        "marks": {"passed": "\u{2800}", "failed": "two words", "flagged": "\n", "cancelled": "ok"},
        "show_icons": "yes",
        "show_logo": "yes",
    }, "u": {"extends": "festive", "icons": ["lint"], "marks": "x"}}));
    let t = lib.load("t").unwrap();
    let joined = t.warnings.join("\n");
    for says in [
        "\"icons.lint\" must be a string, got 3; ignoring it",
        "\"icons.fix\" must not hold a control character",
        "\"icons.reproduce\" must not hold a bidirectional formatting character",
        "\"marks.passed\" must have a visible character",
        "\"marks.failed\" must not hold a space",
        "\"marks.flagged\" must not hold a control character",
        "\"show_icons\" must be true or false, got \"yes\"",
        "\"show_logo\" must be true or false, got \"yes\"",
    ] {
        assert!(joined.contains(says), "{says}\n{joined}");
    }
    assert_eq!(t.warnings.len(), 8, "{joined}");
    let icon = |k: &str| t.icons.get(k).map(String::as_str);
    let mark = |k: &str| t.marks.get(k).map(String::as_str);
    assert_eq!(
        (icon("lint"), icon("fix"), icon("release")),
        (Some("📜"), Some("🎅"), Some(""))
    );
    assert_eq!(
        (
            mark("passed"),
            mark("failed"),
            mark("flagged"),
            mark("cancelled")
        ),
        (Some("🎄"), Some("🪨"), Some("🔔"), Some("ok"))
    );
    assert!(t.show_icons, "the parent's");
    for shown in ["⚠\u{fe0f}", "1\u{fe0f}\u{20e3}", "🧑\u{200d}🎄", "★"] {
        let lib = library(
            json!({"festive": parent, "s": {"extends": "festive", "marks": {"failed": shown}}}),
        );
        let s = lib.load("s").unwrap();
        assert!(s.warnings.is_empty(), "{shown:?}: {:?}", s.warnings);
        assert_eq!(
            s.marks.get("failed").map(String::as_str),
            Some(shown),
            "accepted"
        );
    }
    for blank in ["", "\u{200b}", "\u{200d}\u{fe0f}", "\u{3164}"] {
        let lib = library(
            json!({"festive": parent, "b": {"extends": "festive", "marks": {"failed": blank}}}),
        );
        let b = lib.load("b").unwrap();
        assert_eq!(b.warnings.len(), 1, "{blank:?}: {:?}", b.warnings);
        assert_eq!(
            b.marks.get("failed").map(String::as_str),
            Some("🪨"),
            "{blank:?}"
        );
    }
    let u = lib.load("u").unwrap();
    let joined = u.warnings.join("\n");
    assert!(
        joined.contains("\"icons\" must be an object of names to text"),
        "{joined}"
    );
    assert!(
        joined.contains("\"marks\" must be an object of names to text"),
        "{joined}"
    );
    assert_eq!(u.marks.get("failed").map(String::as_str), Some("🪨"));
}

/// A family of the user's own whose variants set different icons, marks,
/// `show_icons` or `show_logo` is a warning, whichever variant is chosen: the run could switch between
/// them. Variants that agree, or a variant named on its own, are not.
#[test]
fn a_familys_variants_must_share_icons_and_marks() {
    let lib = library(json!({
        "odd-dark": {"family": "odd", "appearance": "dark", "extends": "aspect-dark", "marks": {"failed": "x"}},
        "odd-light": {"family": "odd", "appearance": "light", "extends": "aspect-light", "marks": {"failed": "y"}},
        "even-dark": {"family": "even", "appearance": "dark", "extends": "aspect-dark", "icons": {"lint": "a"}},
        "even-light": {"family": "even", "appearance": "light", "extends": "aspect-light", "icons": {"lint": "a"}},
        "mine-dark": {"family": "mine", "appearance": "dark", "extends": "aspect-dark", "show_icons": true},
        "mine-light": {"family": "mine", "appearance": "light", "extends": "aspect-light", "show_icons": false},
        "logo-dark": {"family": "logo", "appearance": "dark", "extends": "aspect-dark", "show_logo": true},
        "logo-light": {"family": "logo", "appearance": "light", "extends": "aspect-light"},
    }));
    for appearance in ["dark", "light"] {
        for family in ["odd", "mine", "logo"] {
            let differ = chosen(&lib, family, appearance);
            assert_eq!(differ.warnings.len(), 1, "{:?}", differ.warnings);
            assert!(
                differ.warnings[0].contains("set different icons, marks, show_icons or show_logo"),
                "{:?}",
                differ.warnings
            );
        }
        assert!(chosen(&lib, "even", appearance).warnings.is_empty());
    }
    assert!(
        lib.load("odd-dark").unwrap().warnings.is_empty(),
        "a variant on its own"
    );
}

/// The `christmas` family: a dark and a light variant with the same icons
/// and marks, shown under every layout (`show_icons`), and its own
/// colours for Aspect's voice and the outcomes, which reach the console's
/// layout roles.
#[test]
fn the_christmas_family() {
    let lib = Library::default();
    let dark = chosen(&lib, "christmas", "dark");
    let light = chosen(&lib, "christmas", "light");
    assert_eq!(
        (dark.name.as_str(), light.name.as_str()),
        ("christmas-dark", "christmas-light")
    );
    for t in [&dark, &light] {
        assert!(t.show_icons && t.show_logo, "{}", t.name);
        assert_eq!(
            t.marks.values().map(String::as_str).collect::<Vec<_>>(),
            ["⛄", "🪨", "🔔", "🎄"],
            "{}: cancelled, failed, flagged, passed",
            t.name
        );
        assert_eq!(t.icons.get("phase.build").map(String::as_str), Some("🧸"));
        assert_eq!(t.icons.get("tip").map(String::as_str), Some("🎁"));
        // The phase's `▸` and an update's `▹` in the prompt box's pine, the
        // task's `▸` and the phase titles gold; the verdict's verb in holly
        // where it passed and cranberry where it failed, bold as the verb
        // is; Bazel's `INFO:` the grey every theme draws it in.
        let bold = |p: &str| {
            if p.is_empty() {
                "1".to_string()
            } else {
                format!("1;{p}")
            }
        };
        for d in [24, 256, 16] {
            let pine = match d {
                16 => "32".to_string(),
                _ => params(t, "prompt.border", d),
            };
            assert_eq!(params(t, "phase.update", d), pine, "{} at {d}", t.name);
            assert_eq!(params(t, "phase", d), bold(&pine), "{} at {d}", t.name);
            let bold_accent = bold(&params(t, "accent", d));
            assert_eq!(params(t, "task", d), bold_accent, "{} at {d}", t.name);
            assert_eq!(
                params(t, "phase.title", d),
                bold_accent,
                "{} at {d}",
                t.name
            );
            for (verb, colour) in [("passed", "success"), ("failed", "error")] {
                assert_eq!(
                    params(t, &format!("verdict.verb.{verb}"), d),
                    bold(&params(t, colour, d)),
                    "{} at {d}",
                    t.name
                );
            }
            assert_eq!(
                params(t, "bazel.info", d),
                bold(&params(t, "muted", d)),
                "{} at {d}",
                t.name
            );
        }
        assert_eq!(t.icons.get("day").map(String::as_str), Some("❄"));
        // The full-screen console: a holly band with cream text (a reversed
        // bar at 16 colours), gold keys and a gold cursor, a tree logo.
        assert_eq!(
            params(t, "status_bar", 24),
            "1;38;2;255;243;214;48;2;23;74;44",
            "{}",
            t.name
        );
        assert_eq!(params(t, "status_bar", 16), "1;7", "{}", t.name);
        // At 256 the band keeps its green: index 22, not the grey 235 the
        // cube's nearest colour would be.
        assert!(
            params(t, "status_bar", 256).ends_with(";48;5;22"),
            "{}",
            t.name
        );
        assert_eq!(params(t, "hint.key", 24), params(t, "accent", 24));
        // The panes' borders are the prompt box's pine, a green at 256 too,
        // never one of the cube's or the ramp's greys.
        for d in [24, 256, 16] {
            assert_eq!(
                params(t, "pane.border", d),
                params(t, "prompt.border", d),
                "{} at {d}",
                t.name
            );
        }
        let index: u8 = params(t, "pane.border", 256)
            .strip_prefix("38;5;")
            .and_then(|n| n.parse().ok())
            .unwrap();
        assert!(
            index < 232 && ![16, 59, 102, 145, 188, 231].contains(&index),
            "{}: {index}",
            t.name
        );
        let logo = t.logo.as_ref().expect("a logo");
        assert_eq!(
            (
                logo.rows.len(),
                logo.name_row,
                logo.link_rows,
                logo.tagline.as_str()
            ),
            (4, 0, [2, 3], "Happy holidays from Aspect")
        );
        assert!(logo.rows[0].contains('✦'), "{}", t.name);
    }
    assert_eq!((&dark.icons, &dark.marks), (&light.icons, &light.marks));
    assert_eq!(
        dark.logo.as_ref().unwrap().rows,
        light.logo.as_ref().unwrap().rows
    );
    assert_eq!(params(&dark, "prompt.border", 24), "38;2;46;155;87");
    assert_eq!(params(&light, "prompt.border", 24), "38;2;20;113;58");
    assert_eq!(params(&dark, "input", 24), "48;2;30;51;38");
    assert_eq!(params(&light, "input", 24), "48;2;227;238;230");
    assert_eq!(params(&dark, "accent", 24), "38;2;255;210;94");
    assert_eq!(
        params(&dark, "verdict.success", 24),
        params(&dark, "success", 24)
    );
    assert_eq!(params(&light, "accent", 24), "38;2;110;86;0");
    assert_eq!(params(&dark, "task", 24), "1;38;2;255;210;94");
    // Text roles read at 4.5:1 or better: the light variant's on white, the
    // dark one's on a dark terminal's background.
    for (theme, background) in [(&light, [0xff, 0xff, 0xff]), (&dark, [0x1e, 0x1e, 0x1e])] {
        for role in ["accent", "success", "warning", "error", "muted"] {
            let (fg, _) = rgb_pair(&params(theme, role, 24));
            let ratio = contrast(fg.unwrap(), background);
            assert!(ratio >= 4.5, "{} {role}: {ratio:.2}:1", theme.name);
        }
    }
    // A dark terminal's text reads on the dark variant's gold tints: 4.5:1
    // at 24-bit; at 256, where the selection's nearest gold is index 58,
    // about 4:1 for the dimmer #c7c7c7.
    for (depth, floor) in [(24, 4.5), (256, 3.9)] {
        for role in ["selection", "chosen"] {
            let bg = tint(&dark, role, depth);
            for text in [[0xd4, 0xd4, 0xd4], [0xc7, 0xc7, 0xc7]] {
                let ratio = contrast(text, bg);
                assert!(
                    ratio >= floor,
                    "text {text:?} on {role} at {depth}: {ratio:.2}:1"
                );
            }
        }
    }
    // At 256 the dark tints stand off a dark terminal's background, #1e1e1e
    // or index 235, by ΔE 9 or more: index 236 would not.
    for role in ["selection", "chosen", "input"] {
        for background in [[0x1e, 0x1e, 0x1e], crate::colour::rgb256(235)] {
            let distance = delta_e(tint(&dark, role, 256), background);
            assert!(
                distance >= 9.0,
                "{role} at 256 on {background:?}: ΔE {distance:.1}"
            );
        }
    }
    // The input line, the chosen row and the hovered row show together, so
    // at 256 each grey stands ΔE 8 or more from the others.
    for (a, b) in [("input", "hover"), ("input", "chosen"), ("chosen", "hover")] {
        let distance = delta_e(tint(&dark, a, 256), tint(&dark, b, 256));
        assert!(distance >= 8.0, "{a} and {b} at 256: ΔE {distance:.1}");
    }
    // The light accent, the headings' gold, reads as no warning: ΔE 10 or
    // more from christmas-light's and aspect-light's at 24-bit, and another
    // index at 256.
    let aspect_light = Theme::builtin("aspect-light").unwrap();
    let rgb = |t: &Theme, role: &str| rgb_pair(&params(t, role, 24)).0.unwrap();
    for (warning, of) in [(&light, "christmas-light"), (&aspect_light, "aspect-light")] {
        let distance = delta_e(rgb(&light, "accent"), rgb(warning, "warning"));
        assert!(distance >= 10.0, "{of}'s warning: ΔE {distance:.1}");
        assert_ne!(
            params(&light, "accent", 256),
            params(warning, "warning", 256),
            "{of}'s warning at 256"
        );
    }
    // With the background unknown (the dark variant, on what may be a light
    // terminal), the gold takes the terminal's default text colour, so
    // Aspect's voice never reads as a warning at any depth: its text colour,
    // whatever bold or underline it adds, is never the warnings'.
    let unknown = chosen(&lib, "christmas", "unknown");
    assert!(unknown.follows_terminal);
    for depth in [24, 256, 16] {
        for role in ["accent", "heading", "task", "phase", "link", "link.hover"] {
            for warning in ["warning", "label.warning"] {
                let (ours, theirs) = (
                    params(&unknown, role, depth),
                    params(&unknown, warning, depth),
                );
                assert_ne!(
                    fg_of(&ours),
                    fg_of(&theirs),
                    "{role} {ours:?} and {warning} {theirs:?} at {depth}"
                );
            }
        }
    }
    assert_ne!(
        params(&light, "accent", 16),
        params(&light, "warning", 16),
        "told apart at 16 colours"
    );
}

#[test]
fn references_copy_a_style_or_take_its_colour() {
    let lib = library(json!({"t": {"extends": "aspect-dark", "roles": {
        "progress": "@label.error",
        "prompt": {"fg": "@selection", "underline": true},
        "marker": {"bg": "@accent"},
    }}}));
    let t = lib.load("t").unwrap();
    assert!(t.warnings.is_empty(), "{:?}", t.warnings);
    assert_eq!(params(&t, "progress", 256), "1;38;5;203", "whole style");
    assert_eq!(
        params(&t, "prompt", 256),
        "4;38;5;24",
        "bg when there is no fg"
    );
    assert_eq!(params(&t, "marker", 256), "48;5;75");
}

#[test]
fn a_reference_cycle_or_dangling_reference_falls_back_to_the_parent() {
    let lib = library(json!({"t": {"extends": "aspect-dark", "roles": {
        "accent": "@heading",
        "muted": "@nothing",
    }}}));
    let t = lib.load("t").unwrap();
    let joined = t.warnings.join("\n");
    assert!(
        joined.contains("cycle (accent -> heading -> accent)"),
        "{joined}"
    );
    assert!(
        joined.contains("\"nothing\", which is not a role"),
        "{joined}"
    );
    assert_eq!(params(&t, "accent", 256), "38;5;75");
    assert_eq!(params(&t, "heading", 256), "1;38;5;75");
    assert_eq!(params(&t, "muted", 256), "38;5;247");
}

/// New roles in a cycle, with nothing below either, each give way: one
/// given back is none at all, so a reference to it breaks too.
#[test]
fn a_cycle_among_new_roles_gives_each_way() {
    let lib = library(json!({"t": {"extends": "aspect-dark", "roles": {
        "go.a": "@go.b",
        "go.b": "@go.a",
    }}}));
    let t = lib.load("t").unwrap();
    assert_eq!(t.warnings.len(), 2, "{:?}", t.warnings);
    assert_eq!(params(&t, "go.a", 256), "");
    assert_eq!(params(&t, "go.b", 256), "");
}

#[test]
fn invalid_values_warn_and_keep_the_parents() {
    let lib = library(json!({"t": {"extends": "aspect-dark", "roles": {
        "error": "purple",
        "warning": {"fg": "yellow", "blink": true},
        "success": 999,
        "bazel.warning": "bazel",
        "acent": "red",
        "label.eror": "red",
        "bazel.status.success": "green",
        "bazel.status.failed": "red",
        "go.command": "@highlight",
    }}}));
    let t = lib.load("t").unwrap();
    let joined = t.warnings.join("\n");
    for says in [
        "role \"error\": \"purple\" is not a colour",
        "unknown style key \"blink\"",
        "0-255",
        "role \"bazel.warning\": \"bazel\" is not a colour",
        "\"acent\" is not a role; did you mean \"accent\"?",
        "\"label.eror\" is not a role; did you mean \"label.error\"?",
        "\"bazel.status.success\" is not a role; Bazel's closing `INFO:` takes \"bazel.info\"",
        "\"bazel.status.failed\" is not a role; Bazel's closing `ERROR:` takes \"bazel.error\"",
    ] {
        assert!(joined.contains(says), "{says}\n{joined}");
    }
    assert!(!joined.contains("bazel.test.failed"), "{joined}");
    assert_eq!(t.warnings.len(), 8, "{joined}");
    assert_eq!(params(&t, "error", 256), "38;5;203");
    assert_eq!(params(&t, "warning", 256), "38;5;221");
    assert_eq!(params(&t, "success", 256), "38;5;79");
    assert_eq!(params(&t, "bazel.warning", 256), "1;38;5;221");
    assert_eq!(
        params(&t, "go.command", 256),
        "1;38;5;75",
        "a plugin's role"
    );
}

#[test]
fn a_bad_extends_falls_back_to_base() {
    let lib = library(json!({
        "a": {"extends": "b", "roles": {"accent": "red"}},
        "b": {"extends": "a"},
        "orphan": {"extends": "aspect-drak"},
        "of_a_family": {"extends": "aspect"},
    }));
    let a = lib.load("a").unwrap();
    let joined = a.warnings.join("\n");
    assert!(joined.contains("makes a cycle (a -> b -> a)"), "{joined}");
    assert_eq!(params(&a, "accent", 256), "31");
    let orphan = lib.load("orphan").unwrap();
    let joined = orphan.warnings.join("\n");
    assert!(joined.contains("did you mean \"aspect-dark\"?"), "{joined}");
    assert_eq!(params(&orphan, "accent", 256), "36");
    // A family names its themes, never itself as a "did you mean".
    let of_a_family = lib.load("of_a_family").unwrap();
    assert_eq!(
        of_a_family.warnings,
        [
            "theme \"of_a_family\" extends \"aspect\": \"aspect\" is a family; extend one of its \
          themes: aspect-dark or aspect-light; it extends \"_base\" instead"
        ]
    );
}

#[test]
fn per_depth_values_and_the_16_colour_style() {
    let dark = Theme::aspect_dark();
    assert_eq!(params(&dark, "selection", 24), "48;2;44;74;110");
    assert_eq!(
        params(&dark, "selection", 256),
        "48;5;24",
        "pinned, not nearest"
    );
    assert_eq!(params(&dark, "selection", 16), "7", "the 16 style");
    assert_eq!(params(&dark, "error", 16), "91", "the pinned 16 name");
    assert_eq!(params(&dark, "muted", 16), "", "16 is the terminal's own");
    let lib = library(json!({"t": {"extends": "aspect-dark", "roles": {
        "accent": "#6aa6ff", "muted": 247, "link.hover": {"sgr": "4;38;5;153"}
    }}}));
    let t = lib.load("t").unwrap();
    assert_eq!(params(&t, "accent", 256), "38;5;75", "nearest");
    assert_eq!(params(&t, "accent", 16), "94", "nearest of the 16");
    assert_eq!(params(&t, "muted", 24), "38;5;247", "an index at 24-bit");
    assert_eq!(params(&t, "muted", 16), "90");
    assert_eq!(params(&t, "link.hover", 16), "4;38;5;153", "raw SGR as is");
}

#[test]
fn hyperlinks_decides_link_file() {
    let dark = Theme::aspect_dark();
    let with = Palette::new(dark.clone(), Some(Depth::Ansi256), true);
    let without = Palette::new(dark, Some(Depth::Ansi256), false);
    assert_eq!(with.params("link.file"), "4");
    assert_eq!(without.params("link.file"), "");
    assert_eq!(without.params("link"), "4;38;5;75", "true stays true");
    let var = |vars: &'static [(&'static str, &'static str)]| {
        move |name: &str| {
            vars.iter()
                .find(|(k, _)| *k == name)
                .map(|(_, v)| v.to_string())
        }
    };
    assert!(hyperlinks(var(&[("TERM_PROGRAM", "iTerm.app")]), false));
    assert!(hyperlinks(var(&[("TERM_PROGRAM", "ghostty")]), false));
    assert!(hyperlinks(var(&[("KITTY_WINDOW_ID", "1")]), false));
    assert!(hyperlinks(var(&[("WT_SESSION", "x")]), false));
    assert!(hyperlinks(var(&[("VTE_VERSION", "6003")]), false));
    assert!(!hyperlinks(var(&[("VTE_VERSION", "4205")]), false));
    assert!(!hyperlinks(
        var(&[("TERM_PROGRAM", "Apple_Terminal")]),
        false
    ));
    assert!(!hyperlinks(
        var(&[("TERM_PROGRAM", "vscode"), ("TMUX", "/tmp/t")]),
        false
    ));
    assert!(!hyperlinks(var(&[("TERM_PROGRAM", "vscode")]), true), "CI");
    assert!(!hyperlinks(var(&[]), false), "unknown");
}

#[test]
fn user_theme_files_are_found_by_name() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("night-dark.json"),
        r##"{"family": "night", "extends": "high-contrast-dark", "roles": {"accent": "#ff0000"}}"##,
    )
    .unwrap();
    std::fs::write(
        dir.path().join("night-light.json"),
        r##"{"family": "night", "extends": "aspect-light"}"##,
    )
    .unwrap();
    std::fs::write(dir.path().join("broken.json"), "{").unwrap();
    std::fs::write(
        dir.path().join("aspect-dark.json"),
        r#"{"roles": {"error": "red"}}"#,
    )
    .unwrap();
    let lib = Library {
        config: BTreeMap::new(),
        dir: Some(dir.path().to_path_buf()),
        extra: vec![],
    };
    let night = lib
        .choose("night", Some(Appearance::Dark), &mut || Seen::Unknown)
        .unwrap();
    assert_eq!(night.name, "night-dark");
    assert_eq!(params(&night, "accent", 256), "38;5;196");
    assert_eq!(
        params(&night, "muted", 256),
        "38;5;251",
        "from high-contrast-dark"
    );
    let light = lib
        .choose("night", None, &mut || Seen::Known(Appearance::Light))
        .unwrap();
    assert_eq!(light.name, "night-light");
    assert!(lib.load("broken").unwrap_err().contains("failed to parse"));
    assert_eq!(
        params(&lib.load("aspect-dark").unwrap(), "error", 256),
        "31",
        "a user file shadows"
    );
    let err = lib
        .choose("nigth", None, &mut || Seen::Unknown)
        .unwrap_err();
    assert!(err.contains("did you mean \"night\"?"), "{err}");
}

/// The theme `select` picks with the probe answering `seen`, whether it
/// follows the terminal, and how many times the probe was asked.
fn pick(
    aspect_theme: Option<&str>,
    config: Option<Value>,
    appearance: Option<Appearance>,
    seen: Seen,
) -> (String, bool, usize) {
    let mut asked = 0;
    let theme = sel(
        aspect_theme,
        config.as_ref(),
        appearance,
        &Library::default(),
        &mut || {
            asked += 1;
            seen
        },
    );
    (theme.name, theme.follows_terminal, asked)
}

const DARK: Seen = Seen::Known(Appearance::Dark);
const LIGHT: Seen = Seen::Known(Appearance::Light);

#[test]
fn precedence_aspect_theme_then_config_then_the_default_family() {
    let ansi = Some(json!("ansi"));
    assert_eq!(
        pick(Some("aspect-light"), ansi.clone(), None, DARK),
        ("aspect-light".into(), false, 0)
    );
    assert_eq!(
        pick(Some("colorblind"), ansi.clone(), None, LIGHT),
        ("colorblind-light".into(), false, 1)
    );
    assert_eq!(pick(None, ansi, None, DARK), ("ansi".into(), false, 0));
    assert_eq!(
        pick(None, None, None, DARK),
        ("aspect-dark".into(), false, 1)
    );
    assert_eq!(
        pick(None, None, None, LIGHT),
        ("aspect-light".into(), false, 1)
    );
    assert_eq!(
        pick(Some("mono"), None, None, DARK),
        ("mono".into(), false, 0)
    );
}

#[test]
fn the_appearance_picks_the_variant_and_whether_colours_are_fixed() {
    let family = Some(json!("high-contrast"));
    let system_light = Seen::System(Appearance::Light);
    assert_eq!(
        pick(None, family.clone(), None, DARK),
        ("high-contrast-dark".into(), false, 1)
    );
    assert_eq!(
        pick(None, family.clone(), None, system_light),
        ("high-contrast-light".into(), true, 1)
    );
    assert_eq!(
        pick(None, family.clone(), None, Seen::Unknown),
        ("high-contrast-dark".into(), true, 1)
    );
    assert_eq!(
        pick(None, family, Some(Appearance::Light), Seen::Unknown),
        ("high-contrast-light".into(), false, 0),
        "forced: fixed colours, no probe"
    );
    assert_eq!(
        pick(None, Some(json!("colorblind-light")), None, DARK),
        ("colorblind-light".into(), false, 0),
        "a variant pins its appearance"
    );
    let lib = library(json!({
        "mine-dark": {"family": "mine", "extends": "ansi"},
        "mine-light": {"family": "mine", "extends": "mono"},
    }));
    let theme = sel(None, Some(&json!("mine")), None, &lib, &mut || LIGHT);
    assert_eq!(theme.name, "mine-light", "a family in config.json's themes");
}

#[test]
fn an_unknown_background_puts_the_follow_terminal_roles_on_ansi() {
    let theme = sel(None, None, None, &Library::default(), &mut || Seen::Unknown);
    assert!(theme.follows_terminal);
    for (role, want) in [
        ("muted", "90"),
        ("error", "31"),
        ("label.error", "1;31"),
        ("label.info", "1;90"),
        ("tip.important", "1;35"),
        ("selection", "7"),
        ("hover", "4"),
        ("input", "1"),
        ("chosen", "7"),
        ("cursor", "7"),
        ("search.match", "1;4"),
    ] {
        for d in [24, 256, 16] {
            assert_eq!(params(&theme, role, d), want, "{role} at {d}");
        }
    }
    assert_eq!(params(&theme, "accent", 256), "38;5;75", "fixed");
}

#[test]
fn an_unknown_name_falls_back_to_the_default_family_with_a_warning() {
    let lib = Library::default();
    let unknown = sel(None, Some(&json!("drak")), None, &lib, &mut || DARK);
    assert_eq!(unknown.name, "aspect-dark");
    assert!(
        unknown.warnings[0].starts_with("config.json \"theme\": no theme or family"),
        "{:?}",
        unknown.warnings
    );
    let unknown = sel(Some("colourblind"), None, None, &lib, &mut || LIGHT);
    assert_eq!(unknown.name, "aspect-light");
    assert!(
        unknown.warnings[0].contains("did you mean \"colorblind\"?"),
        "{:?}",
        unknown.warnings
    );
    let bad = sel(None, Some(&json!(7)), None, &lib, &mut || DARK);
    assert_eq!(bad.name, "aspect-dark");
    assert_eq!(bad.warnings.len(), 1);
}

#[test]
fn the_bazel_colors_setting() {
    assert_eq!(DEFAULT_BAZEL_COLORS, BazelColors::Theme);
    assert_eq!(
        Palette::aspect_dark(Depth::Ansi256).bazel_colors(),
        BazelColors::Theme
    );
    let mut theme = Theme::aspect_dark();
    theme.bazel_colors = Some(BazelColors::Bazel);
    assert_eq!(
        Palette::new(theme, Some(Depth::Ansi256), false).bazel_colors(),
        BazelColors::Bazel
    );
    assert_eq!(BazelColors::parse(&json!("bazel")), Ok(BazelColors::Bazel));
    assert_eq!(BazelColors::parse(&json!("theme")), Ok(BazelColors::Theme));
    for old in ["shared", "tool"] {
        assert!(BazelColors::parse(&json!(old)).is_err(), "{old}");
    }
}

#[test]
fn colorfgbg() {
    assert_eq!(background(Some("0;15")), Some(Appearance::Light));
    assert_eq!(background(Some("0;7")), Some(Appearance::Light));
    assert_eq!(background(Some("0;9")), Some(Appearance::Light));
    assert_eq!(background(Some("15;0")), Some(Appearance::Dark));
    assert_eq!(
        background(Some("7;8")),
        Some(Appearance::Dark),
        "8 is bright black"
    );
    assert_eq!(background(Some("0;default;15")), Some(Appearance::Light));
    assert_eq!(background(Some("15;default")), None);
    assert_eq!(background(None), None);
    assert_eq!(
        background(Some("15;234")),
        Some(Appearance::Dark),
        "a dark grey of the 256"
    );
    assert_eq!(
        background(Some("15;16")),
        Some(Appearance::Dark),
        "the cube's black"
    );
    assert_eq!(
        background(Some("0;255")),
        Some(Appearance::Light),
        "a light grey of the 256"
    );
    assert_eq!(
        background(Some("0;231")),
        Some(Appearance::Light),
        "the cube's white"
    );
    assert_eq!(
        background(Some("0;21")),
        Some(Appearance::Dark),
        "pure blue is dark"
    );
}

#[test]
fn no_depth_writes_no_sgr_and_mono_no_colour_or_dim() {
    let plain = Palette::plain();
    for role in role_names() {
        assert_eq!(plain.params(&role), "", "{role}");
        assert_eq!(plain.paint(&role, "x"), "x");
    }
    let mono = Palette::new(
        Theme::builtin("mono").unwrap(),
        Some(Depth::TrueColor),
        true,
    );
    for role in role_names() {
        let style = mono.style(&role).unwrap();
        assert!(
            style.fg.is_none() && style.bg.is_none() && !style.dim,
            "{role}: {style:?}"
        );
    }
    assert_eq!(mono.params("label.error"), "1");
    assert_eq!(mono.params("active"), "7");
}

#[test]
fn a_palette_paints_and_splits_a_role() {
    let p = Palette::aspect_dark(Depth::Ansi256);
    assert_eq!(p.sgr("error"), "\x1b[38;5;203m");
    assert_eq!(
        p.paint("label.error", "ERROR"),
        "\x1b[1;38;5;203mERROR\x1b[0m"
    );
    assert_eq!(p.paint("text", "x"), "x");
    let search = p.entry("search.match").unwrap();
    assert_eq!(search.colour_sgr(false), "\x1b[38;5;230m");
    assert_eq!(search.colour_sgr(true), "\x1b[48;5;58m");
    assert_eq!(p.entry("muted").unwrap().colour_sgr(true), "");
    let default = json!("@highlight");
    assert_eq!(
        p.entry_or("go.command", Some(&default)).unwrap().params,
        "1;38;5;75"
    );
    assert!(
        p.entry_or("go.command", None)
            .unwrap_err()
            .contains("not a role")
    );
    assert!(
        p.entry_or("eror", None)
            .unwrap_err()
            .contains("did you mean \"error\"?")
    );
}

#[test]
fn config_values() {
    assert_eq!(parse_depth(&json!("auto")), Ok(None));
    assert_eq!(parse_depth(&json!(24)), Ok(Some(Some(Depth::TrueColor))));
    assert_eq!(parse_depth(&json!(16)), Ok(Some(Some(Depth::Ansi16))));
    assert_eq!(parse_depth(&json!(0)), Ok(Some(None)));
    assert!(parse_depth(&json!(8)).is_err());
    assert_eq!(parse_depth(&json!("256")), Ok(Some(Some(Depth::Ansi256))));
    assert!(parse_depth(&json!("8")).is_err());
    assert!(parse_depth(&json!("dim")).is_err());
    assert_eq!(Appearance::parse_setting(&json!("auto")), Ok(None));
    assert_eq!(
        Appearance::parse_setting(&json!("light")),
        Ok(Some(Appearance::Light))
    );
    assert!(Appearance::parse_setting(&json!("any")).is_err());
}

fn layer(source: &str, theme: Option<Value>, roles: Value) -> Layer {
    Layer {
        source: source.into(),
        theme,
        roles: match roles {
            Value::Object(m) => m,
            _ => Default::default(),
        },
        ..Layer::default()
    }
}

/// The user's `config.json`, the user's `config.axl`, the repository's: the
/// first that names a theme picks it, and every layer's role overrides
/// apply, the higher on top.
#[test]
fn layers_pick_the_theme_and_stack_their_role_overrides() {
    let lib = Library::default();
    let layers = [
        layer(
            "config.json",
            Some(json!("colorblind")),
            json!({"accent": "#ff0000"}),
        ),
        layer(
            "~/.aspect/config.axl",
            None,
            json!({"error": 196, "warning": 220}),
        ),
        layer(
            ".aspect/config.axl",
            Some(json!("high-contrast")),
            json!({"error": "#00ff00", "success": 46, "muted": "@nothing"}),
        ),
    ];
    let theme = select(None, &layers, &lib, &|| DEFAULT_FAMILY, &mut || DARK);
    assert_eq!(theme.name, "colorblind-dark", "the user's pick wins");
    assert_eq!(params(&theme, "accent", 256), "38;5;196");
    assert_eq!(
        params(&theme, "error", 256),
        "38;5;196",
        "the user's config.axl over the repo"
    );
    assert_eq!(
        params(&theme, "success", 256),
        "38;5;46",
        "the repo's applies to the user's pick"
    );
    assert_eq!(params(&theme, "warning", 256), "38;5;220");
    assert_eq!(
        params(&theme, "label.error", 256),
        "1;38;5;196",
        "derived roles follow"
    );
    assert_eq!(
        params(&theme, "muted", 256),
        "38;5;247",
        "a bad override keeps the value below"
    );
    assert!(
        theme
            .warnings
            .iter()
            .any(|w| w.starts_with(".aspect/config.axl \"roles\": role \"muted\"")),
        "{:?}",
        theme.warnings
    );
    let theme = select(Some("ansi"), &layers, &lib, &|| DEFAULT_FAMILY, &mut || {
        DARK
    });
    assert_eq!(theme.name, "ansi", "ASPECT_THEME over every layer");
    assert_eq!(
        params(&theme, "error", 256),
        "38;5;196",
        "its overrides still apply"
    );
}

#[test]
fn overrides_by_appearance_and_on_an_unknown_background() {
    let lib = Library::default();
    let roles = json!({
        "accent": 33,
        "dark": {"error": {"rgb": "#ff0000", "256": 196, "ansi": "bright-red"}},
        "light": {"error": 124},
    });
    let pick = |seen: Seen| {
        let mut probe = || seen;
        select(
            None,
            &[layer("config.json", Some(json!("aspect")), roles.clone())],
            &lib,
            &|| DEFAULT_FAMILY,
            &mut probe,
        )
    };
    let dark = pick(DARK);
    assert_eq!(params(&dark, "error", 256), "38;5;196");
    assert_eq!(params(&dark, "accent", 256), "38;5;33");
    let light = pick(LIGHT);
    assert_eq!(params(&light, "error", 256), "38;5;124");
    assert_eq!(params(&light, "accent", 256), "38;5;33");
    let unknown = pick(Seen::Unknown);
    assert_eq!(
        params(&unknown, "error", 256),
        "91",
        "the override's own ansi tier"
    );
    let bad = select(
        None,
        &[layer("config.json", None, json!({"dark": "red"}))],
        &lib,
        &|| DEFAULT_FAMILY,
        &mut || DARK,
    );
    assert!(
        bad.warnings[0].contains("\"roles.dark\": \"red\" is not an object of roles"),
        "{:?}",
        bad.warnings
    );
}

/// One namespace: `config.json`'s `themes`, then theme files, then each
/// `config.axl`'s, the first to define a name winning.
#[test]
fn custom_themes_and_families_from_every_source() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("shared-dark.json"),
        r##"{"extends": "aspect-dark", "roles": {"accent": "#00ff00"}}"##,
    )
    .unwrap();
    let mut user_axl = BTreeMap::new();
    user_axl.insert("shared-dark".to_string(), json!({"extends": "ansi"}));
    user_axl.insert(
        "team-dark".to_string(),
        json!({"extends": "aspect-dark", "roles": {"accent": 201}}),
    );
    user_axl.insert(
        "team-light".to_string(),
        json!({"extends": "aspect-light", "roles": {"accent": 21}}),
    );
    let mut repo_axl = BTreeMap::new();
    repo_axl.insert("team-dark".to_string(), json!({"extends": "mono"}));
    let lib = Library {
        config: BTreeMap::new(),
        dir: Some(dir.path().to_path_buf()),
        extra: vec![user_axl, repo_axl],
    };
    let pick = |name: &str, seen: Seen| {
        let mut probe = || seen;
        select(
            None,
            &[layer("config.json", Some(json!(name)), json!({}))],
            &lib,
            &|| DEFAULT_FAMILY,
            &mut probe,
        )
    };
    assert_eq!(
        params(&pick("shared", DARK), "accent", 256),
        "38;5;46",
        "a file over config.axl"
    );
    let team = pick("team", DARK);
    assert_eq!(team.name, "team-dark");
    assert_eq!(
        params(&team, "accent", 256),
        "38;5;201",
        "the user's config.axl over the repo's"
    );
    assert_eq!(params(&pick("team", LIGHT), "accent", 256), "38;5;21");
}

#[test]
fn config_json_layers_in_every_shape() {
    let mut warnings = Vec::new();
    let from = |theme: Value, warnings: &mut Vec<String>| {
        Layer::from_config_json(
            "~/.aspect/config.json",
            Some(&theme),
            BTreeMap::new(),
            warnings,
        )
    };
    let named = from(json!("colorblind"), &mut warnings);
    assert_eq!(named.theme, Some(json!("colorblind")));
    assert_eq!(named.appearance, None);
    let selection = from(
        json!({"name": "aspect", "appearance": "dark", "bazel_colors": "bazel", "roles": {"error": 196}}),
        &mut warnings,
    );
    assert_eq!(selection.theme, Some(json!("aspect")));
    assert_eq!(selection.appearance, Some(Some(Appearance::Dark)));
    assert_eq!(selection.bazel_colors, Some(BazelColors::Bazel));
    assert_eq!(selection.roles.get("error"), Some(&json!(196)));
    assert_eq!(selection.show_icons, None);
    assert_eq!(selection.show_logo, None);
    let shown = from(
        json!({"name": "aspect", "show_icons": true, "show_logo": false}),
        &mut warnings,
    );
    assert_eq!(
        (shown.show_icons, shown.show_logo),
        (Some(true), Some(false))
    );
    assert!(warnings.is_empty(), "{warnings:?}");
    let bad = from(json!({"show_icons": "yes", "show_logo": 1}), &mut warnings);
    assert_eq!((bad.show_icons, bad.show_logo), (None, None));
    assert_eq!(
        warnings,
        [
            "~/.aspect/config.json \"settings\".\"theme\".\"show_icons\": \"yes\" is not true or false; \
             ignoring it",
            "~/.aspect/config.json \"settings\".\"theme\".\"show_logo\": 1 is not true or false; \
             ignoring it",
        ]
    );
    warnings.clear();
    // The first layer that sets it decides, over the theme's own.
    let lib = Library::default();
    let layer = |show_icons| Layer {
        show_icons,
        ..Layer::default()
    };
    let shows =
        |layers: &[Layer]| select(None, layers, &lib, &|| DEFAULT_FAMILY, &mut || DARK).show_icons;
    assert!(!shows(&[]), "aspect shows none");
    assert!(shows(&[layer(None), layer(Some(true))]));
    assert!(!shows(&[layer(Some(false)), layer(Some(true))]));
    let lit = library(json!({"lit": {"extends": "aspect-dark", "show_logo": true}}));
    let logo_layer = |theme: Option<&str>, show_logo| Layer {
        theme: theme.map(|t| json!(t)),
        show_logo,
        ..Layer::default()
    };
    let logo =
        |layers: &[Layer]| select(None, layers, &lit, &|| DEFAULT_FAMILY, &mut || DARK).show_logo;
    assert!(!logo(&[]), "aspect shows its one-line banner");
    assert!(logo(&[logo_layer(Some("lit"), None)]), "the theme's own");
    assert!(!logo(&[logo_layer(Some("lit"), Some(false))]));
    assert!(logo(&[
        logo_layer(None, None),
        logo_layer(None, Some(true))
    ]));
    assert!(!logo(&[
        logo_layer(None, Some(false)),
        logo_layer(None, Some(true))
    ]));
    let only_roles = from(json!({"roles": {"error": 196}}), &mut warnings);
    assert_eq!(only_roles.theme, None, "overrides for the default family");
    let inline = from(
        json!({"extends": "aspect-dark", "roles": {"accent": 1}}),
        &mut warnings,
    );
    assert!(matches!(inline.theme, Some(Value::Object(_))));
    assert!(warnings.is_empty(), "{warnings:?}");
    from(
        json!({"name": 3, "roles": [], "colour": 1, "appearance": "dim", "bazel_colors": "x"}),
        &mut warnings,
    );
    assert_eq!(
        warnings.len(),
        4,
        "the unknown key is config.json's reader's: {warnings:?}"
    );
    for said in [
        r#"~/.aspect/config.json "settings"."theme"."name": 3 is not a theme or family name"#,
        r#"~/.aspect/config.json "settings"."theme"."roles": [] is not an object of roles"#,
        r#"~/.aspect/config.json "settings"."theme"."appearance": "dim" is not auto, light or dark; ignoring it"#,
        r#"~/.aspect/config.json "settings"."theme"."bazel_colors": "x" is neither theme nor bazel; ignoring it"#,
    ] {
        assert!(
            warnings.iter().any(|w| w.starts_with(said)),
            "{said}: {warnings:?}"
        );
    }
}

#[test]
fn input_lines_and_the_row_under_the_pointer_are_tinted_apart() {
    let lib = Library::default();
    for (name, input, hover) in [
        (
            "aspect-dark",
            ("48;2;52;58;68", "48;5;237"),
            ("48;2;68;75;85", "48;5;239"),
        ),
        (
            "high-contrast-dark",
            ("48;2;52;58;68", "48;5;237"),
            ("48;2;68;75;85", "48;5;239"),
        ),
        (
            "aspect-light",
            ("48;2;230;233;238", "48;5;254"),
            ("48;2;207;214;224", "48;5;252"),
        ),
    ] {
        let theme = lib.load(name).unwrap();
        assert_eq!(
            (params(&theme, "input", 24), params(&theme, "input", 256)),
            (input.0.to_string(), input.1.to_string()),
            "{name} input"
        );
        assert_eq!(
            (params(&theme, "hover", 24), params(&theme, "hover", 256)),
            (hover.0.to_string(), hover.1.to_string()),
            "{name} hover"
        );
        assert_eq!(
            (params(&theme, "input", 16), params(&theme, "hover", 16)),
            ("1".to_string(), "4".to_string()),
            "{name} at 16 colours"
        );
    }
}

#[test]
fn the_chosen_row_and_the_cursor_are_tints_apart_from_the_rest() {
    let lib = Library::default();
    for name in [
        "aspect-dark",
        "aspect-light",
        "colorblind-dark",
        "colorblind-light",
        "high-contrast-dark",
        "high-contrast-light",
    ] {
        let theme = lib.load(name).unwrap();
        let chosen = params(&theme, "chosen", 24);
        let cursor = params(&theme, "cursor", 24);
        assert!(
            chosen.contains("48;2;") && cursor.contains("48;2;"),
            "{name}: {chosen} {cursor}"
        );
        for other in ["hover", "input", "selection"] {
            let seen = params(&theme, other, 24);
            assert!(
                !seen.contains(&chosen) && !seen.contains(&cursor),
                "{name}: {other} {seen}"
            );
            assert_ne!(
                params(&theme, other, 256),
                params(&theme, "chosen", 256),
                "{name}: {other} at 256"
            );
        }
        assert_eq!(
            (params(&theme, "chosen", 16), params(&theme, "cursor", 16)),
            ("7".to_string(), "7".to_string()),
            "{name} at 16 colours"
        );
    }
    for name in ["ansi", "mono"] {
        let theme = lib.load(name).unwrap();
        assert_eq!(
            (params(&theme, "chosen", 256), params(&theme, "cursor", 256)),
            ("7".to_string(), "7".to_string()),
            "{name}"
        );
    }
}

/// The text colour a role's parameters leave set (`33`, `93`, `38;5;n`,
/// `38;2;r;g;b`), "" for the terminal's default, read through
/// [`sgr_attributes`]: the last colour wins, `39` and `0` (or an empty
/// parameter) reset it, a background's and an underline colour's arguments
/// are no text colour, and `38;5;0` to `38;5;15` read as the `3x` / `9x`
/// codes they name, so equivalent forms compare equal.
fn fg_of(params: &str) -> String {
    let mut fg = String::new();
    for s in sgr_attributes(params) {
        match s[0] {
            "38" => {
                let basic = s.get(1) == Some(&"5");
                fg = match s.get(2).map(|n| n.parse::<u8>()) {
                    Some(Ok(n @ 0..=7)) if basic => (30 + n).to_string(),
                    Some(Ok(n @ 8..=15)) if basic => (82 + n).to_string(),
                    _ => s.join(";"),
                }
            }
            "0" | "39" => fg.clear(),
            code if matches!(code.parse::<u8>(), Ok(30..=37 | 90..=97)) => fg = code.to_string(),
            _ => {}
        }
    }
    fg
}

#[test]
fn fg_of_reads_the_text_colour_left_set() {
    for (params, want) in [
        ("", ""),
        ("1;4", ""),
        ("1;33", "33"),
        ("4;38;2;1;2;3", "38;2;1;2;3"),
        ("38;5;221", "38;5;221"),
        ("33;48;5;0", "33"),
        ("33;58;2;0;0;0", "33"),
        ("48;5;31", ""),
        ("38;2;0;0;0", "38;2;0;0;0"),
        ("38;5;7", "37"),
        ("38;5;8", "90"),
        ("31;33", "33"),
        ("33;39", ""),
        ("33;0;1", ""),
        ("33;;1", ""),
        ("33;39;93", "93"),
        ("38;5;3", "33"),
        ("1;38;5;11", "93"),
        ("38;5;16", "38;5;16"),
    ] {
        assert_eq!(fg_of(params), want, "{params:?}");
    }
}

/// The background a role's parameters leave set (`44`, `104`, `48;5;n`,
/// `48;2;r;g;b`, each as written), "" for the terminal's default. The last
/// background wins, and `49` and `0` (or an empty parameter) reset it. A `48`
/// among a text or underline colour's arguments (`38;5;48`, `58;2;48;…`) is
/// not one.
fn bg_of(params: &str) -> String {
    let mut bg = String::new();
    for attribute in sgr_attributes(params) {
        let code = attribute[0];
        match (code, code.parse::<u8>()) {
            ("48", _) => bg = attribute.join(";"),
            (_, Ok(0 | 49)) => bg.clear(),
            (_, Ok(40..=47 | 100..=107)) => bg = code.to_string(),
            _ => {}
        }
    }
    bg
}

#[test]
fn bg_of_reads_the_background_left_set() {
    for (params, want) in [
        ("", ""),
        ("1;7", ""),
        ("38;5;48", ""),
        ("38;2;48;0;0", ""),
        ("58;5;48", ""),
        ("38;2;48;0;0;48;5;3", "48;5;3"),
        ("38;2;0;48;2;48;5;3", "48;5;3"),
        ("58;2;48;5;7;44", "44"),
        ("38;5;16;48;5;244", "48;5;244"),
        ("48;2;1;2;3", "48;2;1;2;3"),
        ("4;48;5;31", "48;5;31"),
        ("44", "44"),
        ("1;104", "104"),
        ("44;48;5;3", "48;5;3"),
        ("48;5;3;49", ""),
        ("48;5;3;0;1", ""),
        ("48;5;3;;1", ""),
        (";44", "44"),
        ("49;44", "44"),
    ] {
        assert_eq!(bg_of(params), want, "{params:?}");
    }
}

/// Every tint that can show at once (an input line, a selection, a
/// chosen row, the row under the pointer, the cursor) has a background
/// of its own in every built-in theme that gives these tints backgrounds,
/// at 24-bit and 256 colours alike; a theme that gives them none marks
/// each another way (reverse video, an underline, bold).
#[test]
fn the_tints_shown_together_differ() {
    let lib = Library::default();
    let roles = ["input", "selection", "chosen", "hover", "cursor"];
    let mut checked = 0;
    for name in crate::builtin_names() {
        let theme = lib.load(name).unwrap();
        if roles
            .iter()
            .all(|r| bg_of(&params(&theme, r, 24)).is_empty())
        {
            for depth in [24, 256] {
                for role in roles {
                    let p = params(&theme, role, depth);
                    assert!(
                        marks(&p).iter().any(|m| ["1", "4", "7"].contains(m)),
                        "{name}: {role} is marked no way at {depth}: {p:?}"
                    );
                }
            }
            continue;
        }
        checked += 1;
        for depth in [24, 256] {
            for (i, a) in roles.iter().enumerate() {
                for b in &roles[i + 1..] {
                    let (x, y) = (
                        bg_of(&params(&theme, a, depth)),
                        bg_of(&params(&theme, b, depth)),
                    );
                    assert!(
                        !x.is_empty() && x != y,
                        "{name}: {a} {x:?} and {b} {y:?} at {depth}"
                    );
                }
            }
        }
    }
    assert!(checked > 0, "no built-in theme gives the tints backgrounds");
}

/// SGR `params` split into attributes: an extended colour (`38`, `48` or
/// `58`) with its own arguments (`5;n` or `2;r;g;b`), every other code
/// alone. An empty parameter is `0`, as in SGR; empty `params` set nothing.
fn sgr_attributes(params: &str) -> Vec<Vec<&str>> {
    if params.is_empty() {
        return vec![];
    }
    let codes: Vec<&str> = params
        .split(';')
        .map(|c| if c.is_empty() { "0" } else { c })
        .collect();
    let mut out = vec![];
    let mut i = 0;
    while i < codes.len() {
        let width = match (codes[i], codes.get(i + 1)) {
            ("38" | "48" | "58", Some(&"5")) => 3,
            ("38" | "48" | "58", Some(&"2")) => 5,
            _ => 1,
        };
        out.push(codes[i..(i + width).min(codes.len())].to_vec());
        i += width;
    }
    out
}

/// The attributes SGR `params` leave set, in order, extended colours
/// (`sgr_attributes`) skipped and an underline's style (`4:3`) read as an
/// underline (`4`). Each reset clears what it turns off: `0` (or an empty
/// parameter) every attribute seen so far, `22` bold and faint (`1`, `2`),
/// `24` and `4:0` an underline (`4`), `27` reverse video (`7`).
fn marks(params: &str) -> Vec<&str> {
    let mut out = vec![];
    for attribute in sgr_attributes(params) {
        match attribute[0] {
            "38" | "48" | "58" => {}
            "0" => out.clear(),
            "22" => out.retain(|m| !["1", "2"].contains(m)),
            "24" | "4:0" => out.retain(|m| *m != "4"),
            "27" => out.retain(|m| *m != "7"),
            code => out.push(code.split(':').next().unwrap_or(code)),
        }
    }
    out
}

#[test]
fn marks_skip_colours_and_honour_resets() {
    for (params, want) in [
        ("", vec![]),
        ("1;7", vec!["1", "7"]),
        ("38;5;4;48;2;1;7;4", vec![]),
        ("4:3;58;5;4", vec!["4"]),
        ("4:0;1", vec!["1"]),
        ("4;7;4:0", vec!["7"]),
        ("38;1", vec!["1"]),
        ("1;0;7", vec!["7"]),
        ("1;;4", vec!["4"]),
        ("1;22", vec![]),
        ("2;1;22;7", vec!["7"]),
        ("4:3;24", vec![]),
        ("7;27;1", vec!["1"]),
    ] {
        assert_eq!(marks(params), want, "{params:?}");
    }
}

/// The 24-bit `fg` and `bg` a role's parameters leave set (`38;2;r;g;b`,
/// `48;2;r;g;b`), each `None` where the last colour set there is not 24-bit
/// or was reset (`39`, `49`, `0`), as in `bg_of`.
fn rgb_pair(params: &str) -> (Option<[u8; 3]>, Option<[u8; 3]>) {
    let (mut fg, mut bg) = (None, None);
    for attribute in sgr_attributes(params) {
        let rgb = (attribute.len() == 5 && attribute[1] == "2")
            .then(|| [attribute[2], attribute[3], attribute[4]].map(|c| c.parse().unwrap()));
        match (attribute[0], attribute[0].parse::<u8>()) {
            ("38", _) => fg = rgb,
            ("48", _) => bg = rgb,
            (_, Ok(0)) => (fg, bg) = (None, None),
            (_, Ok(30..=37 | 39 | 90..=97)) => fg = None,
            (_, Ok(40..=47 | 49 | 100..=107)) => bg = None,
            _ => {}
        }
    }
    (fg, bg)
}

#[test]
fn rgb_pair_reads_the_24_bit_colours_left_set() {
    for (params, want) in [
        ("", (None, None)),
        ("38;2;1;2;3;48;2;4;5;6", (Some([1, 2, 3]), Some([4, 5, 6]))),
        ("38;2;48;2;9", (Some([48, 2, 9]), None)),
        (
            "38;2;0;48;2;48;2;7;8;9",
            (Some([0, 48, 2]), Some([7, 8, 9])),
        ),
        ("48;5;38;48;2;1;1;1", (None, Some([1, 1, 1]))),
        ("48;2;1;1;1;48;2;2;2;2", (None, Some([2, 2, 2]))),
        ("48;2;1;2;3;49", (None, None)),
        ("38;2;1;2;3;48;2;4;5;6;0", (None, None)),
        ("38;2;1;2;3;48;2;4;5;6;;1", (None, None)),
        ("38;2;1;2;3;33", (None, None)),
        ("48;2;1;2;3;48;5;4", (None, None)),
    ] {
        assert_eq!(rgb_pair(params), want, "{params:?}");
    }
}

/// The background `role` draws in `theme` at `depth` (24 or 256), as sRGB.
fn tint(theme: &Theme, role: &str, depth: u32) -> [u8; 3] {
    let p = params(theme, role, depth);
    if depth == 24 {
        return rgb_pair(&p).1.unwrap();
    }
    let n: Vec<&str> = p.split(';').collect();
    let at = n.windows(3).position(|w| w[0] == "48" && w[1] == "5");
    let i = at.unwrap_or_else(|| panic!("{role}: no 256 background in {p:?}"));
    crate::colour::rgb256(n[i + 2].parse().unwrap())
}

/// CIE76 ΔE, the distance between two sRGB colours in CIELAB.
fn delta_e(a: [u8; 3], b: [u8; 3]) -> f64 {
    let lab = |c: [u8; 3]| {
        let lin = |v: u8| {
            let v = f64::from(v) / 255.0;
            if v <= 0.04045 {
                v / 12.92
            } else {
                ((v + 0.055) / 1.055).powf(2.4)
            }
        };
        let [r, g, b] = c.map(lin);
        let x = (0.4124 * r + 0.3576 * g + 0.1805 * b) / 0.95047;
        let y = 0.2126 * r + 0.7152 * g + 0.0722 * b;
        let z = (0.0193 * r + 0.1192 * g + 0.9505 * b) / 1.08883;
        let f = |t: f64| {
            if t > 0.008856 {
                t.cbrt()
            } else {
                7.787 * t + 16.0 / 116.0
            }
        };
        [
            116.0 * f(y) - 16.0,
            500.0 * (f(x) - f(y)),
            200.0 * (f(y) - f(z)),
        ]
    };
    let (p, q) = (lab(a), lab(b));
    ((p[0] - q[0]).powi(2) + (p[1] - q[1]).powi(2) + (p[2] - q[2]).powi(2)).sqrt()
}

/// WCAG's contrast ratio of two sRGB colours.
fn contrast(a: [u8; 3], b: [u8; 3]) -> f64 {
    let lum = |c: [u8; 3]| {
        let lin = |v: u8| {
            let v = f64::from(v) / 255.0;
            if v <= 0.03928 {
                v / 12.92
            } else {
                ((v + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * lin(c[0]) + 0.7152 * lin(c[1]) + 0.0722 * lin(c[2])
    };
    let (x, y) = (lum(a), lum(b));
    (x.max(y) + 0.05) / (x.min(y) + 0.05)
}

/// Text on the cursor and, in the high-contrast themes, on a chosen row
/// reads at 4.5:1 or better: each sets its own foreground for that.
#[test]
fn text_on_the_cursor_and_a_chosen_row_reads() {
    let lib = Library::default();
    let mut checked = vec![];
    for name in ["aspect-dark", "colorblind-dark", "high-contrast-dark"] {
        checked.push((name, "cursor"));
    }
    for name in ["high-contrast-dark", "high-contrast-light"] {
        checked.push((name, "chosen"));
    }
    for (name, role) in checked {
        let theme = lib.load(name).unwrap();
        let (fg, bg) = rgb_pair(&params(&theme, role, 24));
        let (fg, bg) = (fg.expect("its own fg"), bg.expect("a bg"));
        assert!(
            contrast(fg, bg) >= 4.5,
            "{name} {role}: {:.2}",
            contrast(fg, bg)
        );
    }
}

#[test]
fn merged_roles_merge_each_appearance_role_by_role() {
    let lower = json!({"info": 1, "dark": {"error": 2, "accent": 3}});
    let higher = json!({"info": 4, "dark": {"error": 5}, "light": {"error": 6}});
    let merged = merged_roles([lower.as_object().unwrap(), higher.as_object().unwrap()]);
    assert_eq!(
        Value::Object(merged),
        json!({"info": 4, "dark": {"error": 5, "accent": 3}, "light": {"error": 6}})
    );
    // A higher flat role lays over a lower bucket's; a bad value is none.
    let lower = json!({"dark": {"error": 160}, "accent": 1});
    let higher = json!({"error": 46, "accent": "no-such-colour"});
    let merged = merged_roles([lower.as_object().unwrap(), higher.as_object().unwrap()]);
    assert_eq!(Value::Object(merged), json!({"accent": 1, "error": 46}));
    // References in a chain are taken, as `select` takes them.
    let chain = json!({"go.a": "@error", "go.b": "@go.a", "go.c": "@go.b", "info": "@go.a"});
    let merged = merged_roles([chain.as_object().unwrap()]);
    assert_eq!(Value::Object(merged), chain);
    // A reference to a broken reference is broken too, as `select` has it.
    let broken = json!({"go.a": "@nope", "go.b": "@go.a"});
    assert_eq!(
        Value::Object(merged_roles([broken.as_object().unwrap()])),
        json!({})
    );
    // A reference to a role nothing has is none, as `select` reverts it.
    let config_axl = json!({"accent": 1});
    let config_json = json!({"accent": "@nope", "info": "@accent"});
    let merged = merged_roles([
        config_axl.as_object().unwrap(),
        config_json.as_object().unwrap(),
    ]);
    assert_eq!(
        Value::Object(merged),
        json!({"accent": 1, "info": "@accent"})
    );
}

/// `select` over the layers merged into one lays the roles as `select`
/// over the layers does: flat roles and `dark`/`light` buckets mixed both
/// ways, bad values among them, under either appearance.
#[test]
fn select_over_merged_roles_is_select_over_the_layers() {
    let lib = Library::default();
    // Plugin roles set flat alone, so their references make no cycle and
    // run through no bucket: `go.target` to anything but itself, `go.cmd`
    // to anything (a broken reference, and `@go.target` before a layer sets
    // it, among it), and `go.chain` to `@go.cmd`, so a reference may reach
    // a theme's role three steps on, or break across layers. The theme's
    // roles may refer to `go.target` or to no role, broken ones included.
    let roles = [
        "error",
        "accent",
        "info",
        "notarole",
        "go.cmd",
        "go.target",
        "go.chain",
    ];
    let values = [
        json!(160),
        json!("#00FF00"),
        json!(46),
        json!("no-such-colour"),
        // References: to a theme's role that names none, to no role, and
        // to a role a layer may set.
        json!("@muted"),
        json!("@notarole"),
        json!("@go.target"),
    ];
    let mut seed: u64 = 0x2545_f491_4f6c_dd1d;
    let mut next = |n: usize| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed % n as u64) as usize
    };
    for _ in 0..600 {
        let mut layers = Vec::new();
        for _ in 0..1 + next(3) {
            let mut map = serde_json::Map::new();
            // Up to eight entries, so a layer often holds a whole chain.
            for _ in 0..next(9) {
                let role = roles[next(roles.len())];
                let value = values[next(values.len())].clone();
                if role == "go.chain" {
                    map.insert(role.into(), json!("@go.cmd"));
                    continue;
                }
                if role == "go.cmd" {
                    map.insert(role.into(), value);
                    continue;
                }
                if role == "go.target" {
                    // Anything but itself, so no cycle, a corner that
                    // `merged_roles` documents it does not follow: a broken
                    // reference among it, which a higher layer's references
                    // to it must then break over.
                    if value != json!("@go.target") {
                        map.insert(role.into(), value);
                    }
                    continue;
                }
                match next(4) {
                    0 => {
                        map.insert(role.into(), value);
                    }
                    // An appearance's roles of no shape `select` takes.
                    3 => {
                        map.insert("dark".into(), json!(5));
                    }
                    pick => {
                        let bucket = if pick == 1 { "dark" } else { "light" };
                        let entry = map.entry(bucket).or_insert_with(|| json!({}));
                        if let Some(bucket) = entry.as_object_mut() {
                            bucket.insert(role.into(), value);
                        }
                    }
                }
            }
            layers.push(map);
        }
        // `select` takes the highest layer first.
        let separate: Vec<Layer> = layers
            .iter()
            .rev()
            .map(|m| layer("l", None, Value::Object(m.clone())))
            .collect();
        let merged = merged_roles(layers.iter());
        let one = [layer("l", None, Value::Object(merged.clone()))];
        // Nothing merged is a value `select` refuses: each laid alone (a
        // reference, which needs what it names, aside) lays with no warning.
        for (key, value) in &merged {
            let alone: Vec<Value> = match value {
                Value::Object(bucket) if key == "dark" || key == "light" => bucket
                    .iter()
                    .map(|(r, v)| json!({key.clone(): {r.clone(): v.clone()}}))
                    .collect(),
                _ => vec![json!({key.clone(): value.clone()})],
            };
            let reference = |v: &Value| v.to_string().contains("\"@");
            for roles in alone.into_iter().filter(|r| !reference(r)) {
                for seen in [DARK, LIGHT] {
                    let laid = select(
                        None,
                        &[layer("l", None, roles.clone())],
                        &lib,
                        &|| DEFAULT_FAMILY,
                        &mut || seen,
                    );
                    assert!(laid.warnings.is_empty(), "{roles}: {:?}", laid.warnings);
                }
            }
        }
        for seen in [DARK, LIGHT] {
            let a = select(None, &separate, &lib, &|| DEFAULT_FAMILY, &mut || seen);
            let b = select(None, &one, &lib, &|| DEFAULT_FAMILY, &mut || seen);
            for role in roles {
                assert_eq!(
                    params(&a, role, 24),
                    params(&b, role, 24),
                    "{role} under {seen:?}: {layers:?} merged {merged:?}"
                );
            }
        }
    }
}

/// A level settles the same whatever the order of its keys: a role that
/// refers to a role the same level broke follows that role's inherited
/// value, with one warning, for the broken role alone.
#[test]
fn a_level_settles_the_same_in_either_key_order() {
    let lib = Library::default();
    // Named so the referrer sorts first, then last; the same shape else.
    for (lower, upper, referrer, broken) in [
        (
            json!({"go.b": 46}),
            json!({"go.a": "@go.b", "go.b": "@notarole"}),
            "go.a",
            "go.b",
        ),
        (
            json!({"go.a": 46}),
            json!({"go.b": "@go.a", "go.a": "@notarole"}),
            "go.b",
            "go.a",
        ),
    ] {
        let layers = [layer("l", None, upper.clone()), layer("l", None, lower)];
        let t = select(None, &layers, &lib, &|| DEFAULT_FAMILY, &mut || DARK);
        assert_eq!(params(&t, broken, 256), "38;5;46", "{upper}");
        assert_eq!(params(&t, referrer, 256), "38;5;46", "{upper}");
        assert_eq!(t.warnings.len(), 1, "{upper}: {:?}", t.warnings);
        assert!(
            t.warnings[0].contains(&format!("role {broken:?}")),
            "{upper}: {:?}",
            t.warnings
        );
    }
}

/// A three-step chain whose middle role a higher layer breaks: in its own
/// layer or the same one as the chain, the middle follows its inherited
/// value and the chain stands, in `select` and in `merged_roles` alike.
#[test]
fn a_chain_whose_middle_breaks_stands() {
    let lib = Library::default();
    for layers in [
        vec![
            json!({"go.a": 46, "go.b": "@go.a", "go.c": "@go.b"}),
            json!({"go.b": "@nope"}),
        ],
        vec![
            json!({"go.b": 46}),
            json!({"go.a": "@go.b", "go.b": "@nope", "go.c": "@go.a"}),
        ],
    ] {
        let separate: Vec<Layer> = layers
            .iter()
            .rev()
            .map(|r| layer("l", None, r.clone()))
            .collect();
        let merged = merged_roles(layers.iter().map(|v| v.as_object().unwrap()));
        let one = [layer("l", None, Value::Object(merged.clone()))];
        let a = select(None, &separate, &lib, &|| DEFAULT_FAMILY, &mut || DARK);
        let b = select(None, &one, &lib, &|| DEFAULT_FAMILY, &mut || DARK);
        for role in ["go.a", "go.b", "go.c"] {
            assert_eq!(params(&a, role, 256), "38;5;46", "{role}: {layers:?}");
            assert_eq!(params(&b, role, 256), "38;5;46", "{role}: {merged:?}");
        }
    }
}

/// A reference to a role a lower layer had to give back with nothing below
/// it breaks, as a reference to a role never set does: the theme's value
/// stands, in `select` over the layers and over `merged_roles` alike.
#[test]
fn a_reference_to_a_role_given_back_to_nothing_breaks() {
    let lib = Library::default();
    let layers = [
        json!({"go.target": "@notarole"}),
        json!({"error": "@go.target"}),
    ];
    let separate: Vec<Layer> = layers
        .iter()
        .rev()
        .map(|r| layer("l", None, r.clone()))
        .collect();
    let merged = merged_roles(layers.iter().map(|v| v.as_object().unwrap()));
    assert_eq!(Value::Object(merged.clone()), json!({}));
    let theme = select(None, &[], &lib, &|| DEFAULT_FAMILY, &mut || DARK);
    let a = select(None, &separate, &lib, &|| DEFAULT_FAMILY, &mut || DARK);
    let b = select(
        None,
        &[layer("l", None, Value::Object(merged))],
        &lib,
        &|| DEFAULT_FAMILY,
        &mut || DARK,
    );
    assert_eq!(
        params(&a, "error", 256),
        params(&theme, "error", 256),
        "{:?}",
        a.warnings
    );
    assert_eq!(params(&b, "error", 256), params(&theme, "error", 256));
    assert_eq!(params(&a, "go.target", 256), "");
}

/// `select` over `layers` (lowest first) under `seen`.
fn laid(layers: &[Value], seen: Seen) -> Theme {
    let separate: Vec<Layer> = layers
        .iter()
        .rev()
        .map(|r| layer("l", None, r.clone()))
        .collect();
    select(
        None,
        &separate,
        &Library::default(),
        &|| DEFAULT_FAMILY,
        &mut || seen,
    )
}

/// `select` over `layers` merged into one (`merged_roles`), under `seen`.
fn laid_merged(layers: &[Value], seen: Seen) -> Theme {
    let merged = merged_roles(layers.iter().map(|v| v.as_object().unwrap()));
    laid(&[Value::Object(merged)], seen)
}

/// A theme's role that refers to a new role the level breaks keeps its
/// inherited value, and both lose their own: two warnings, by name.
#[test]
fn a_theme_role_through_a_broken_new_role_keeps_its_own() {
    let t = laid(&[json!({"muted": "@go.t", "go.t": "@nope"})], DARK);
    assert_eq!(params(&t, "muted", 256), "38;5;247");
    assert_eq!(t.warnings.len(), 2, "{:?}", t.warnings);
    assert!(t.warnings[0].contains("role \"go.t\""), "{:?}", t.warnings);
    assert!(t.warnings[1].contains("role \"muted\""), "{:?}", t.warnings);
}

/// A style whose `fg` names a role that breaks gives way whole, its `bg`
/// with it: the theme's value stands, in `select` and the merge alike.
#[test]
fn a_style_through_a_broken_role_gives_way_whole() {
    let layers = [json!({"error": {"fg": "@go.a", "bg": "@go.b"}, "go.a": "@nope", "go.b": 46})];
    let theme = select(
        None,
        &[],
        &Library::default(),
        &|| DEFAULT_FAMILY,
        &mut || DARK,
    );
    for t in [laid(&layers, DARK), laid_merged(&layers, DARK)] {
        assert_eq!(params(&t, "error", 256), params(&theme, "error", 256));
        assert_eq!(params(&t, "go.b", 256), "38;5;46");
    }
}

/// A role that only refers into a cycle follows what the cycle settles to,
/// with no warning of its own: one warning, however many refer into it.
#[test]
fn a_role_referring_into_a_cycle_follows_it() {
    let mut roles = json!({"error": "@success", "success": "@error", "accent": "@error"});
    let t = laid(&[roles.clone()], DARK);
    let theme = select(
        None,
        &[],
        &Library::default(),
        &|| DEFAULT_FAMILY,
        &mut || DARK,
    );
    assert_eq!(params(&t, "accent", 256), params(&theme, "error", 256));
    assert_eq!(t.warnings.len(), 1, "{:?}", t.warnings);
    assert!(t.warnings[0].contains("role \"error\""), "{:?}", t.warnings);
    for i in 0..100 {
        roles[format!("go.r{i}")] = json!("@error");
    }
    assert_eq!(laid(&[roles], DARK).warnings.len(), 1);
}

/// A role the level breaks gives way to its inherited value, which may
/// refer back through roles the level set: they settle on it.
#[test]
fn an_inherited_back_reference_settles() {
    let layers = [
        json!({"go.o": "@go.r", "go.r": 33, "go.p": 46}),
        json!({"go.r": "@go.o", "go.o": "@go.p", "go.p": "@nope"}),
    ];
    let t = laid(&layers, DARK);
    for role in ["go.o", "go.r", "go.p"] {
        assert_eq!(params(&t, role, 256), "38;5;46", "{role}: {:?}", t.warnings);
    }
    assert_eq!(t.warnings.len(), 1, "{:?}", t.warnings);
    assert!(t.warnings[0].contains("role \"go.p\""), "{:?}", t.warnings);
}

/// A level settles the same in every order of its keys, flat and in
/// `dark`/`light`, warnings and all: chains, diamonds, references in `fg`,
/// `bg` and `16` styles, broken ones, theme and plugin roles.
#[test]
fn a_level_settles_the_same_in_every_key_order() {
    // A shuffle is only one if a `serde_json::Map` keeps its keys in the
    // order they came (its `preserve_order` feature, which only other
    // crates turn on under Bazel).
    let order: serde_json::Map<String, Value> = ["b", "a", "c"]
        .map(|k| (k.to_owned(), json!(1)))
        .into_iter()
        .collect();
    assert_eq!(order.keys().collect::<Vec<_>>(), ["b", "a", "c"]);
    let roles = ["error", "accent", "muted", "go.a", "go.b", "go.c", "go.d"];
    let mut seed: u64 = 0x9e37_79b9_7f4a_7c15;
    let mut next = |n: usize| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed % n as u64) as usize
    };
    for _ in 0..1500 {
        let value = |next: &mut dyn FnMut(usize) -> usize| -> Value {
            let target = |next: &mut dyn FnMut(usize) -> usize| {
                let pick = next(roles.len() + 2);
                match pick {
                    p if p < roles.len() => format!("@{}", roles[p]),
                    p if p == roles.len() => "@nope".to_owned(),
                    _ => "@go.z".to_owned(),
                }
            };
            match next(6) {
                0 => json!(next(250)),
                1 => json!("bogus-colour"),
                2 => json!({"fg": target(next), "bg": target(next)}),
                3 => json!({"fg": 160, "16": {"fg": target(next)}}),
                _ => json!(target(next)),
            }
        };
        let mut layers: Vec<Vec<(String, Value)>> = Vec::new();
        for _ in 0..1 + next(3) {
            let mut entries = Vec::new();
            // Each key once: a shuffle must not pick which of two stands.
            for _ in 0..next(8) {
                let role = roles[next(roles.len())].to_owned();
                let value = value(&mut next);
                if !entries.iter().any(|(k, _)| *k == role) {
                    entries.push((role, value));
                }
            }
            let mut bucket: Vec<(String, Value)> = Vec::new();
            for _ in 0..next(3) {
                let role = roles[next(roles.len())].to_owned();
                let value = value(&mut next);
                if !bucket.iter().any(|(k, _)| *k == role) {
                    bucket.push((role, value));
                }
            }
            if !bucket.is_empty() {
                entries.push((
                    "dark".to_owned(),
                    Value::Object(bucket.into_iter().collect()),
                ));
            }
            layers.push(entries);
        }
        let mut seen_once: Option<(Vec<String>, Vec<String>)> = None;
        for _ in 0..6 {
            // The same layers, each one's keys, and its bucket's, shuffled.
            let shuffled: Vec<Value> = layers
                .iter()
                .map(|entries| {
                    let mut entries: Vec<(String, Value)> = entries
                        .iter()
                        .map(|(k, v)| {
                            let v = match v {
                                Value::Object(m) if k == "dark" => {
                                    let mut inner: Vec<(String, Value)> =
                                        m.iter().map(|(a, b)| (a.clone(), b.clone())).collect();
                                    for i in (1..inner.len()).rev() {
                                        inner.swap(i, next(i + 1));
                                    }
                                    Value::Object(inner.into_iter().collect())
                                }
                                v => v.clone(),
                            };
                            (k.clone(), v)
                        })
                        .collect();
                    for i in (1..entries.len()).rev() {
                        entries.swap(i, next(i + 1));
                    }
                    Value::Object(entries.into_iter().collect())
                })
                .collect();
            let t = laid(&shuffled, DARK);
            let styles: Vec<String> = roles
                .iter()
                .flat_map(|r| [24, 256, 16].map(|d| format!("{r}@{d}={}", params(&t, r, d))))
                .collect();
            let now = (styles, t.warnings.clone());
            match &seen_once {
                None => seen_once = Some(now),
                Some(first) => assert_eq!(&now, first, "{shuffled:?}"),
            }
        }
    }
}

/// A role removed makes culprits of the roles that name it in the same
/// round: a broken chain of new roles warns once each, in order by name,
/// a reference to a removed role saying it gave way.
#[test]
fn a_broken_chain_gives_way_in_one_round() {
    let t = laid(
        &[json!({"go.c": "@nope", "go.b": "@go.c", "go.a": "@go.b"})],
        DARK,
    );
    let named: Vec<&str> = t
        .warnings
        .iter()
        .map(|w| {
            ["go.a", "go.b", "go.c"]
                .into_iter()
                .find(|r| w.contains(&format!("role {r:?}")))
                .unwrap()
        })
        .collect();
    assert_eq!(named, ["go.a", "go.b", "go.c"], "{:?}", t.warnings);
    // A reference to a role the level removed says it gave way.
    assert!(
        t.warnings[0].contains("refers to \"go.b\", which gave way with nothing below"),
        "{:?}",
        t.warnings
    );
    assert!(
        t.warnings[2].contains("refers to \"nope\", which is not a role"),
        "{:?}",
        t.warnings
    );
}

/// Two roles that name each other only across depths (one's `fg` names the
/// other, which names it back only in its `16` style) make no cycle at any
/// depth: both keep their own, with no warning.
#[test]
fn roles_naming_each_other_at_different_depths_make_no_cycle() {
    let t = laid(
        &[json!({
            "error": {"fg": "@accent", "16": {"fg": 1}},
            "accent": {"fg": 46, "16": {"fg": "@error"}},
        })],
        DARK,
    );
    assert!(t.warnings.is_empty(), "{:?}", t.warnings);
    for role in ["error", "accent"] {
        assert_eq!(params(&t, role, 256), "38;5;46", "{role}");
        assert_eq!(params(&t, role, 16), params(&t, "error", 16), "{role}");
    }
    assert_ne!(params(&t, "error", 16), params(&t, "error", 256));
}

/// Each role a level sets whose own value it loses (to its inherited value,
/// or to nothing) has exactly one warning, and one that keeps its own has
/// none; every role left resolves at 24, 256 and 16 colours. The values
/// name each other through `fg`, `bg` and `16` styles, so a cycle at one
/// depth need not be one at another, and some are the same as below. The
/// same holds of some of the roles then following the terminal, and each
/// role lost had to be: its own value put back alone does not resolve. Over
/// several seeds, and `ASPECT_THEME_SEED` for one more.
#[test]
fn each_role_a_level_loses_warns_once() {
    let roles = ["error", "accent", "go.a", "go.b", "go.c"];
    let value = |next: &mut dyn FnMut(usize) -> usize| -> Value {
        let target = |next: &mut dyn FnMut(usize) -> usize| -> Value {
            match next(roles.len() + 2) {
                p if p < roles.len() => json!(format!("@{}", roles[p])),
                p if p == roles.len() => json!("@nope"),
                _ => json!(next(250)),
            }
        };
        match next(7) {
            0 => json!(next(250)),
            1 => target(next),
            2 => json!({"fg": target(next), "bg": target(next)}),
            3 => json!({"fg": target(next), "16": {"fg": target(next)}}),
            4 => json!({"bg": 17, "16": {"fg": target(next), "bg": target(next)}}),
            5 => {
                json!({"fg": target(next), "16": {"fg": target(next), "16": {"fg": target(next)}}})
            }
            _ => json!({"16": {"fg": target(next)}}),
        }
    };
    let level = |next: &mut dyn FnMut(usize) -> usize| {
        let mut map = serde_json::Map::new();
        for _ in 0..next(roles.len() + 1) {
            let role = roles[next(roles.len())];
            map.insert(role.to_owned(), value(next));
        }
        map
    };
    // How many of `own` laid over `inherited` lost their own value, `out`
    // and `warnings` checked against them.
    fn assert_settled(
        label: &str,
        inherited: &BTreeMap<String, RoleSpec>,
        own: &BTreeMap<String, RoleSpec>,
        out: &BTreeMap<String, RoleSpec>,
        warnings: &[String],
    ) -> usize {
        let mut lost = 0;
        for (role, spec) in own {
            let said = warnings
                .iter()
                .filter(|w| w.starts_with(&format!("{label}: role {role:?}:")))
                .count();
            let kept = out.get(role) == Some(spec);
            lost += usize::from(!kept);
            assert_eq!(
                said,
                usize::from(!kept),
                "{label} {role}: {own:?} over {inherited:?}: {warnings:?}"
            );
            // Each role lost had to be: its own value put back alone over
            // what settled does not resolve.
            if !kept {
                let mut back = out.clone();
                back.insert(role.clone(), spec.clone());
                assert!(
                    back.keys().any(|r| check(&back, r).is_err()),
                    "{label} {role} gave way needlessly: {own:?} over {inherited:?}: {warnings:?}"
                );
            }
        }
        assert_eq!(lost, warnings.len(), "{label} {own:?}: {warnings:?}");
        for role in out.keys() {
            assert_eq!(
                check(out, role),
                Ok(()),
                "{label} {role}: {own:?} over {inherited:?}"
            );
        }
        lost
    }
    // Several seeds, and one more from `ASPECT_THEME_SEED` to try another.
    let mut seeds: Vec<u64> = vec![
        0x2545_f491_4f6c_dd1d,
        0x9e37_79b9_7f4a_7c15,
        0xbf58_476d_1ce4_e5b9,
        0x94d0_49bb_1331_11eb,
        0xd6e8_feb8_6659_fd93,
        0xa076_1d64_78bd_642f,
        0xe703_7ed1_a0b4_28db,
        0x8ebc_6af0_9c88_c6e3,
        0x5899_65cc_7537_4cc3,
        0x1d8e_4e27_c47d_124f,
        0x0123_4567_89ab_cdef,
        0xfedc_ba98_7654_3210,
    ];
    if let Some(seed) = std::env::var("ASPECT_THEME_SEED")
        .ok()
        .and_then(|s| s.parse().ok())
    {
        seeds.push(seed);
    }
    let (mut lost_laid, mut lost_following) = (0, 0);
    for start in seeds {
        let mut seed = start;
        let mut next = |n: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % n as u64) as usize
        };
        for _ in 0..4000 {
            let below = level(&mut next);
            let inherited = overlay("below", BTreeMap::new(), &below, &mut Vec::new());
            // Some of the level's values the same as below: a role given back
            // its inherited value then keeps its own.
            let mut own = level(&mut next);
            for (role, value) in &below {
                if next(3) == 0 {
                    own.insert(role.clone(), value.clone());
                }
            }
            let specs = own
                .iter()
                .map(|(role, value)| (role.clone(), RoleSpec::parse(value).unwrap()))
                .collect();
            let mut warnings = Vec::new();
            let out = overlay("l", inherited.clone(), &own, &mut warnings);
            lost_laid += assert_settled("l", &inherited, &specs, &out, &warnings);
            // Some of the roles then follow the terminal (`Seen::Unknown`).
            let swapped: BTreeMap<String, RoleSpec> = out
                .iter()
                .filter(|_| next(2) == 0)
                .map(|(role, spec)| (role.clone(), spec.following_terminal()))
                .collect();
            let mut warnings = Vec::new();
            let followed = settle(
                &|_| "f".to_owned(),
                out.clone(),
                swapped.clone(),
                &BTreeSet::new(),
                "k",
                &mut warnings,
            );
            lost_following += assert_settled("f", &out, &swapped, &followed, &warnings);
        }
    }
    assert!(lost_laid > 1000, "{lost_laid}");
    assert!(lost_following > 100, "{lost_following}");
}

/// The role picked to break a cycle is one whose giving way breaks it: a
/// role whose inherited value still names the cycle keeps its own.
#[test]
fn a_cycle_held_up_by_an_inherited_value_breaks_where_it_can() {
    let t = laid(
        &[
            json!({"go.a": {"fg": "@go.b"}, "go.b": 3}),
            json!({"go.a": {"fg": "@go.b", "bold": true}, "go.b": {"fg": "@go.a"}}),
        ],
        DARK,
    );
    assert_eq!(params(&t, "go.a", 256), "1;38;5;3", "{:?}", t.warnings);
    assert_eq!(t.warnings.len(), 1, "{:?}", t.warnings);
    assert!(t.warnings[0].contains("role \"go.b\""), "{:?}", t.warnings);
}

/// Of a cycle, a role with an inherited value to give way to goes before a
/// new one, which would take the roles naming it with it.
#[test]
fn a_cycle_breaks_at_a_role_with_an_inherited_value_first() {
    let t = laid(
        &[
            json!({"go.b": 2}),
            json!({"go.a": "@go.b", "go.b": "@go.a"}),
        ],
        DARK,
    );
    assert_eq!(t.warnings.len(), 1, "{:?}", t.warnings);
    assert!(t.warnings[0].contains("role \"go.b\""), "{:?}", t.warnings);
    for role in ["go.a", "go.b"] {
        assert_eq!(params(&t, role, 256), "38;5;2", "{role}");
    }
}

/// Whether a role's giving way breaks its cycle is whether it is still in
/// one once given its inherited value, not whether that value names a role
/// of the cycle: `go.a`'s names `go.c`, which names `go.a` back.
#[test]
fn a_cycle_breaks_where_giving_way_ends_it() {
    let t = laid(
        &[
            json!({"go.a": "@go.c", "go.b": 2, "go.c": 3}),
            json!({"go.a": "@go.b", "go.b": "@go.a", "go.c": "@go.a"}),
        ],
        DARK,
    );
    assert_eq!(t.warnings.len(), 1, "{:?}", t.warnings);
    assert!(t.warnings[0].contains("role \"go.b\""), "{:?}", t.warnings);
    for role in ["go.a", "go.b", "go.c"] {
        assert_eq!(params(&t, role, 256), "38;5;2", "{role}");
    }
}

/// The roles of a level and which of them warn, `go.*` and `accent`.
fn warned(t: &Theme) -> Vec<&str> {
    let mut out: Vec<&str> = ["accent", "go.a", "go.b", "go.c", "go.d"]
        .into_iter()
        .filter(|r| {
            t.warnings
                .iter()
                .any(|w| w.contains(&format!("role {r:?}")))
        })
        .collect();
    out.sort();
    out
}

/// Of overlapping cycles, the role all of them pass through gives way
/// alone: `go.a` would leave its own cycle but not `go.b`'s with `go.c`, so
/// `go.a` takes its own value back once `go.b` gave way.
#[test]
fn overlapping_cycles_break_at_the_role_they_share() {
    let t = laid(
        &[
            json!({"go.a": 5, "go.b": 7, "go.c": 8}),
            json!({"go.a": "@go.b", "go.b": {"fg": "@go.a", "bg": "@go.c"}, "go.c": "@go.b"}),
        ],
        DARK,
    );
    assert_eq!(warned(&t), ["go.b"], "{:?}", t.warnings);
    for role in ["go.a", "go.b", "go.c"] {
        assert_eq!(params(&t, role, 256), "38;5;7", "{role}");
    }
}

/// The roles that gave way take their own values back the last first: of
/// three cycles in a row, `go.a`, `go.b` and `go.c` give way in turn, and
/// then `go.c` cannot take its own value back, `go.b` can, and `go.a` then
/// cannot, so `go.a` and `go.c` warn. Taken back the first first, `go.a`
/// would, and `go.b` and `go.c` would warn.
#[test]
fn the_last_to_give_way_takes_its_own_value_back_first() {
    let t = laid(
        &[
            json!({"go.a": 5, "go.b": 7, "go.c": 8}),
            json!({
                "go.a": "@go.b",
                "go.b": {"fg": "@go.a", "bg": "@go.c"},
                "go.c": {"fg": "@go.b", "bg": "@go.d"},
                "go.d": "@go.c",
            }),
        ],
        DARK,
    );
    assert_eq!(warned(&t), ["go.a", "go.c"], "{:?}", t.warnings);
}

/// A new role in a cycle gives way to nothing, which takes the roles naming
/// it with it; once the cycle's other roles gave way as they had to, it and
/// they take their own values back: `go.b` and `go.d` alone warn.
#[test]
fn roles_a_removal_took_down_take_their_own_back() {
    let t = laid(
        &[
            json!({"go.b": {"fg": 1, "16": {"fg": "@go.d"}}, "go.d": 5}),
            json!({
                "accent": "@go.c",
                "go.a": "@go.c",
                "go.b": "@go.c",
                "go.c": "@go.b",
                "go.d": {"fg": 5, "16": {"fg": "@go.c"}},
            }),
        ],
        DARK,
    );
    assert_eq!(warned(&t), ["go.b", "go.d"], "{:?}", t.warnings);
    for role in ["accent", "go.a", "go.c"] {
        assert_eq!(params(&t, role, 256), "38;5;1", "{role}");
    }
}

/// With no role whose giving way leaves it in no cycle at every depth, one
/// whose giving way leaves it in none at its cycle's depth gives way:
/// `go.b`, whose inherited `16` style makes a cycle with `go.d` there,
/// which then gives way too; not `go.a`, whose inherited value names
/// `go.c`, which names `go.a` back.
#[test]
fn a_cycle_breaks_at_its_depth_before_a_role_naming_none_of_it() {
    let t = laid(
        &[
            json!({"go.c": 3, "go.d": 5, "go.a": {"fg": "@go.c"}, "go.b": {"fg": 1, "16": {"fg": "@go.d"}}}),
            json!({"go.a": "@go.b", "go.b": "@go.a", "go.c": "@go.a", "go.d": {"fg": 5, "16": {"fg": "@go.b"}}}),
        ],
        DARK,
    );
    assert_eq!(warned(&t), ["go.b", "go.d"], "{:?}", t.warnings);
}

/// A role whose inherited value would make the cycle again at another
/// depth keeps its own, and one whose inherited value names none of the
/// cycle at any depth gives way: `go.a`'s inherited `16` style names `go.b`.
#[test]
fn a_cycle_breaks_where_no_depth_makes_it_again() {
    let t = laid(
        &[
            json!({"go.a": {"fg": 1, "16": {"fg": "@go.b"}}, "go.b": 2}),
            json!({"go.a": {"fg": "@go.b", "16": {"fg": 5}}, "go.b": {"fg": "@go.a"}}),
        ],
        DARK,
    );
    assert_eq!(t.warnings.len(), 1, "{:?}", t.warnings);
    assert!(t.warnings[0].contains("role \"go.b\""), "{:?}", t.warnings);
    assert_eq!(params(&t, "go.a", 256), "38;5;2");
    assert_eq!(params(&t, "go.a", 16), "35");
}

/// With no role whose inherited value names none of the cycle at any
/// depth, the first whose inherited value names none of it at the cycle's
/// depth gives way: `go.b`, as `go.a`'s inherited value would make the
/// cycle again.
#[test]
fn a_cycle_breaks_at_its_depth_when_no_role_breaks_it_at_every_depth() {
    let t = laid(
        &[
            json!({"go.a": {"fg": "@go.b", "16": {"fg": 4}}, "go.b": {"fg": 2, "16": {"fg": "@go.a"}}}),
            json!({"go.a": {"fg": "@go.b", "bold": true, "16": {"fg": 6}}, "go.b": {"fg": "@go.a"}}),
        ],
        DARK,
    );
    assert_eq!(t.warnings.len(), 1, "{:?}", t.warnings);
    assert!(t.warnings[0].contains("role \"go.b\""), "{:?}", t.warnings);
    assert_eq!(params(&t, "go.a", 256), "1;38;5;2");
    assert_eq!(params(&t, "go.b", 16), "36");
}

/// A role that follows the terminal into a cycle the theme makes only then
/// keeps its colours for a known background, with a warning, rather than
/// going unstyled: `muted`'s `16` style names `go.x`, which names `muted`
/// back at the richer depths.
#[test]
fn following_the_terminal_into_a_cycle_keeps_known_background_colours() {
    let roles = json!({
        "muted": {"fg": 244, "16": {"fg": "@go.x"}},
        "go.x": {"fg": "@muted", "16": {"fg": 3}},
    });
    let t = laid(&[roles], Seen::Unknown);
    assert!(t.follow_terminal.iter().any(|r| r == "muted"));
    assert_eq!(t.warnings.len(), 1, "{:?}", t.warnings);
    assert!(
        t.warnings[0]
            .contains("following the terminal: role \"muted\": its references make a cycle"),
        "{:?}",
        t.warnings
    );
    for role in ["muted", "go.x"] {
        assert_eq!(params(&t, role, 256), "38;5;244", "{role}");
        assert_eq!(params(&t, role, 16), "33", "{role}");
    }
    // The warning names the override that set the role.
    assert!(
        t.warnings[0].starts_with("l \"roles\", following"),
        "{:?}",
        t.warnings
    );
}

/// A logo of four rows, one wide character among them, painted in a
/// reference made bold, a colour (two letters of it) and a 256-colour
/// index, which stays one at 24-bit, and nothing; its last row free for
/// the tagline.
fn tree() -> Value {
    json!({
        "rows": [" ✦ ", "▟█▙", "中 ", "   "],
        "paint": [" s ", "gGg", "tt ", "   "],
        "colors": {"s": {"fg": "@accent", "bold": true}, "g": "#2e9b57", "G": "#2e9b57", "t": 130},
        "name_row": 0, "link_rows": [1, 2],
        "tagline": "Hi"
    })
}

/// A theme's `logo` parses and resolves at each depth: a run of cells of
/// one colour in its SGR and a reset (two letters of the same colour one
/// run), a wide character in its first cell's letter, a space unstyled;
/// plain with no colour at all; `@accent` following the theme's accent.
#[test]
fn a_logo_resolves_at_each_depth() {
    let lib = library(json!({"t": {"extends": "aspect-dark", "logo": tree()}}));
    let t = lib.load("t").unwrap();
    assert!(t.warnings.is_empty(), "{:?}", t.warnings);
    let logo = t.logo.clone().unwrap();
    assert_eq!(
        (logo.name_row, logo.link_rows, logo.tagline.as_str()),
        (0, [1, 2], "Hi")
    );
    let star = |d: u32| format!("1;{}", params(&t, "accent", d));
    let rows = |d: Option<Depth>| Palette::new(t.clone(), d, false).logo().unwrap().to_vec();
    assert_eq!(
        rows(Some(Depth::TrueColor)),
        [
            format!(" \x1b[{}m✦{RESET} ", star(24)),
            format!("\x1b[38;2;46;155;87m▟█▙{RESET}"),
            format!("\x1b[38;5;130m中{RESET} "),
            "   ".to_string(),
        ]
    );
    assert_eq!(
        rows(Some(Depth::Ansi256))[..2],
        [
            format!(" \x1b[{}m✦{RESET} ", star(256)),
            format!("\x1b[38;5;29m▟█▙{RESET}"),
        ]
    );
    assert_eq!(
        rows(Some(Depth::Ansi16))[0],
        format!(" \x1b[{}m✦{RESET} ", star(16))
    );
    assert_eq!(rows(None), [" ✦ ", "▟█▙", "中 ", "   "]);
    assert_eq!(Palette::aspect_dark(Depth::TrueColor).logo(), None);
}

/// A child's `logo` replaces its parent's whole; a child that sets none
/// inherits it; `null` drops it for the Aspect mark; a broken one keeps
/// its parent's.
#[test]
fn a_logo_inherits_whole() {
    let mut small = tree();
    small["rows"] = json!(["a", "b", "c", "d"]);
    small["paint"] = json!(["s", " ", "s", " "]);
    let lib = library(json!({
        "parent": {"extends": "aspect-dark", "logo": tree()},
        "child": {"extends": "parent"},
        "own": {"extends": "parent", "logo": small},
        "dropped": {"extends": "parent", "logo": null},
        "broken": {"extends": "parent", "logo": {"rows": []}},
    }));
    let parent = lib.load("parent").unwrap().logo;
    assert_eq!(lib.load("child").unwrap().logo, parent);
    assert_eq!(
        lib.load("own").unwrap().logo.unwrap().rows,
        ["a", "b", "c", "d"]
    );
    let dropped = lib.load("dropped").unwrap();
    assert_eq!((dropped.logo, dropped.warnings.len()), (None, 0));
    let broken = lib.load("broken").unwrap();
    assert_eq!(broken.logo, parent);
    assert!(
        broken.warnings[0].ends_with("; it draws its parent's"),
        "{:?}",
        broken.warnings
    );
}

/// A logo's unknown key, and a tagline with no row free for it, are
/// warnings that keep the logo.
#[test]
fn a_logo_warns_and_keeps_itself() {
    let load = |change: &dyn Fn(&mut Value)| {
        let mut logo = tree();
        change(&mut logo);
        library(json!({"t": {"extends": "aspect-dark", "logo": logo}}))
            .load("t")
            .unwrap()
    };
    let t = load(&|l| l["size"] = json!(3));
    assert!(t.logo.is_some());
    assert_eq!(
        t.warnings,
        ["theme \"t\": \"logo\" has an unknown key \"size\"; ignoring it"]
    );
    let t = load(&|l| {
        l["rows"] = json!(["a", "b", "c"]);
        l["paint"] = json!(["s", "s", "s"]);
    });
    assert!(t.logo.is_some());
    assert_eq!(
        t.warnings,
        [
            "theme \"t\": \"logo\" has a \"tagline\" but no row besides \"name_row\" and \"link_rows\" for it to sit beside; it shows none"
        ]
    );
}

/// Each fault of a logo is a warning of its own, naming the theme and the
/// item at fault, its value quoted with control and format characters
/// escaped and a long one cut; a fault that follows from a bad `rows`
/// is not said again; the theme draws the Aspect mark (no logo).
#[test]
fn a_broken_logo_warns_of_each_fault() {
    let faults = |change: &dyn Fn(&mut Value)| {
        let mut logo = tree();
        change(&mut logo);
        let t = library(json!({"t": {"extends": "aspect-dark", "logo": logo}}))
            .load("t")
            .unwrap();
        assert_eq!(t.logo, None);
        t.warnings
            .iter()
            .map(|w| {
                w.strip_prefix("theme \"t\": \"logo\" ")
                    .and_then(|w| w.strip_suffix("; it draws the Aspect mark"))
                    .unwrap_or_else(|| panic!("{w}"))
                    .to_string()
            })
            .collect::<Vec<_>>()
    };
    let remove = |key: &'static str| {
        move |l: &mut Value| {
            l.as_object_mut().unwrap().remove(key);
        }
    };
    let cases: Vec<(Box<dyn Fn(&mut Value)>, Vec<&str>)> = vec![
        (
            Box::new(|l| *l = json!("tree")),
            vec!["must be an object or null, got \"tree\""],
        ),
        (
            Box::new(|l| l["rows"][1] = json!("▟██▙")),
            vec![
                "\"rows\" must all be as many cells wide, are 3, 4, 3, 3",
                "\"paint\"[1] must have a letter or space for each of its row's 4 cells, has 3",
            ],
        ),
        (
            Box::new(|l| {
                let long = "x".repeat(25);
                l["rows"] = json!([long, long, long, long]);
                l["paint"] = json!([long, long, long, long]);
                l["colors"] = json!({"x": "red"});
            }),
            (0..4).map(|_| "").collect::<Vec<_>>(),
        ),
        (
            Box::new(|l| {
                l["rows"] = json!(vec!["x"; 5000]);
                l["paint"] = json!(vec!["g"; 5000]);
            }),
            vec![
                "\"rows\" must have 1 to 8 rows, has 5000",
                "\"paint\" must have 1 to 8 rows, has 5000",
            ],
        ),
        (
            Box::new(|l| l["rows"] = json!([])),
            vec!["\"rows\" must have 1 to 8 rows, has 0"],
        ),
        (
            Box::new(|l| l["rows"][1] = json!(1)),
            vec!["\"rows\"[1] must be a string, got 1"],
        ),
        (
            Box::new(|l| l["rows"] = json!("▟█▙")),
            vec!["\"rows\" must be a list of strings, got \"▟█▙\""],
        ),
        (
            Box::new(|l| l["rows"][0] = json!(" \u{1b} ")),
            vec!["\"rows\"[0] must not hold a control character"],
        ),
        (
            Box::new(|l| l["rows"][0] = json!(" \u{9b} ")),
            vec!["\"rows\"[0] must not hold a control character"],
        ),
        (
            Box::new(|l| {
                l["rows"][0] = json!("☺\u{fe0f}x");
                l["paint"][0] = json!("sss");
            }),
            vec![
                "\"rows\"[0] holds a sequence terminals draw at another width than its characters' \
                 (an emoji with U+FE0F or a joiner); use single characters",
            ],
        ),
        (
            Box::new(|l| {
                l["rows"][0] = json!("👩\u{200d}🔬");
                l["paint"][0] = json!("sss");
            }),
            vec![
                "\"rows\"[0] holds a sequence terminals draw at another width than its characters' \
                 (an emoji with U+FE0F or a joiner); use single characters",
            ],
        ),
        (
            Box::new(|l| l["paint"] = json!([" s ", "gGg"])),
            vec!["\"paint\" must have a row for each of the 4 rows, has 2"],
        ),
        (
            Box::new(|l| l["paint"][0] = json!(" 1 ")),
            vec!["\"paint\"[0] must hold only ASCII letters and spaces, got \" 1 \""],
        ),
        (
            Box::new(|l| l["paint"][0] = json!(" é ")),
            vec!["\"paint\"[0] must hold only ASCII letters and spaces, got \" é \""],
        ),
        (
            Box::new(|l| l["paint"][0] = json!(" x ")),
            vec!["\"paint\" uses 'x', which \"colors\" has no value for"],
        ),
        (
            Box::new(|l| l["colors"]["s"] = json!("@nope")),
            vec!["\"colors.s\" refers to \"nope\", which is not a role"],
        ),
        (
            Box::new(|l| l["colors"]["st"] = json!("red")),
            vec!["\"colors\" key \"st\" must be one ASCII letter"],
        ),
        (
            Box::new(|l| l["colors"]["1"] = json!("red")),
            vec!["\"colors\" key \"1\" must be one ASCII letter"],
        ),
        (
            Box::new(|l| l["colors"] = json!(["\u{9b}\u{202e}", "y".repeat(60)])),
            vec![
                "\"colors\" must be an object of paint letters to role values, got [\"\\u{9b}\\u{202e}\",\"yyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyy…",
            ],
        ),
        (Box::new(remove("rows")), vec!["has no \"rows\""]),
        (Box::new(remove("paint")), vec!["has no \"paint\""]),
        (Box::new(remove("colors")), vec!["has no \"colors\""]),
        (Box::new(remove("name_row")), vec!["has no \"name_row\""]),
        (Box::new(remove("link_rows")), vec!["has no \"link_rows\""]),
        (
            Box::new(|l| l["name_row"] = json!(4)),
            vec!["\"name_row\" must be a row of the logo, 0 to 3, got 4"],
        ),
        (
            Box::new(|l| l["name_row"] = json!(-1)),
            vec!["\"name_row\" must be a row of the logo, 0 to 3, got -1"],
        ),
        (
            Box::new(|l| l["name_row"] = json!(1.5)),
            vec!["\"name_row\" must be a row of the logo, 0 to 3, got 1.5"],
        ),
        (
            Box::new(|l| l["link_rows"] = json!([1])),
            vec!["\"link_rows\" must be a list of two rows, got [1]"],
        ),
        (
            Box::new(|l| l["link_rows"] = json!([0, 2])),
            vec!["\"name_row\" and \"link_rows\" must be three different rows, are 0, 0 and 2"],
        ),
        (
            Box::new(|l| l["tagline"] = json!("a\u{202e}b")),
            vec!["\"tagline\" must not hold a bidirectional formatting character"],
        ),
        (
            Box::new(|l| l["tagline"] = json!(7)),
            vec!["\"tagline\" must be a string, got 7"],
        ),
    ];
    for (n, (change, want)) in cases.iter().enumerate() {
        let got = faults(change.as_ref());
        if n == 2 {
            // Each too-wide row its own fault, nothing else.
            assert_eq!(
                got,
                (0..4)
                    .map(|i| format!("\"rows\"[{i}] must be 1 to 24 cells wide, is 25"))
                    .collect::<Vec<_>>()
            );
            continue;
        }
        assert_eq!(got, *want, "case {n}");
    }
}

/// A default family whose theme file of the user's own does not load (it
/// shadows the built-in) is the built-in, with a warning, never a panic:
/// when nothing names a theme, and when a name cannot be had.
#[test]
fn a_broken_file_shadowing_the_default_family_gives_the_built_in() {
    for family in [DEFAULT_FAMILY, "christmas"] {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(format!("{family}-dark.json")), "{").unwrap();
        let lib = Library {
            dir: Some(dir.path().to_path_buf()),
            ..Library::default()
        };
        let theme = select(None, &[], &lib, &|| family, &mut || DARK);
        assert_eq!(theme.name, format!("{family}-dark"));
        assert!(
            theme.warnings[0].ends_with(&format!("; using the built-in {family:?}")),
            "{family}: {:?}",
            theme.warnings
        );
    }
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("aspect-dark.json"), "{").unwrap();
    let lib = Library {
        dir: Some(dir.path().to_path_buf()),
        ..Library::default()
    };
    let named = [layer("config.json", Some(json!("nope")), json!({}))];
    let theme = select(None, &named, &lib, &|| "christmas", &mut || DARK);
    assert_eq!(theme.name, "aspect-dark");
    assert_eq!(theme.warnings.len(), 2, "{:?}", theme.warnings);
    assert!(
        theme.warnings[0].contains("using \"aspect\""),
        "{:?}",
        theme.warnings
    );
    assert!(
        theme.warnings[1].contains("using the built-in \"aspect\""),
        "{:?}",
        theme.warnings
    );
}

/// Whether `text` holds a character a terminal acts on rather than shows:
/// a control (C0, `ESC` among them, or C1, `CSI` among them) or a
/// bidirectional override.
fn acts_on_a_terminal(text: &str) -> bool {
    text.chars()
        .any(|c| c.is_control() || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'))
}

/// A value that is `ESC`, `CSI` (U+009B) and a bidirectional override, as a
/// cloned repository's `config.json` could hold one.
const HOSTILE: &str = "\u{1b}[31m\u{9b}2J\u{202e}x";

/// Every warning about a theme's value quotes it escaped
/// ([`crate::quoted`]): none carries `ESC`, `CSI` or a bidirectional
/// override to the terminal, whichever key holds it.
#[test]
fn a_themes_warnings_quote_its_values_escaped() {
    let bad = json!([HOSTILE]);
    let lib = library(json!({"t": {
        "extends": bad,
        "follow_terminal": HOSTILE,
        "roles": bad,
        "show_icons": bad,
        "marks": bad,
        "icons": {HOSTILE: 3, "lint": bad},
    }, "u": {
        "roles": {
            "accent": {"bold": HOSTILE},
            "error": {"sgr": bad},
            "warning": {"fg": {"rgb": HOSTILE}},
            "muted": bad,
            "label.warning": {"fg": {"ansi": HOSTILE}},
            "label.error": {"fg": {"256": HOSTILE}},
            "success": {"fg": bad},
        },
    }}));
    let mut said = lib.load("t").unwrap().warnings;
    said.extend(lib.load("u").unwrap().warnings);
    for key in [
        "\"extends\" must be a theme name, got [",
        "\"follow_terminal\" must be a list of role names, got \"",
        "\"roles\" must be an object, got [",
        "\"show_icons\" must be true or false, got [",
        "\"marks\" must be an object of names to text, got [",
        "\"icons.lint\" must be a string, got [",
        "\"icons.\\u{1b}[31m\\u{9b}2J\\u{202e}x\"",
        "\"bold\" must be true, false or \"hyperlinks\", got \"",
        "\"sgr\" must be a string, got [",
        "\"rgb\" must be a #rrggbb colour, got \"",
        "is not a colour",
        "\"ansi\" must be an ANSI colour name or \"default\", got \"",
        "is not a 256-colour index (0-255)",
    ] {
        assert!(said.iter().any(|w| w.contains(key)), "{key}: {said:#?}");
    }
    for warning in &said {
        assert!(!acts_on_a_terminal(warning), "{warning:?}");
    }
    assert!(
        said.iter().any(|w| w.contains("\\u{9b}2J\\u{202e}x")),
        "CSI and the override written out: {said:#?}"
    );
}

/// A `config.json` layer's warnings, and those of the settings' own
/// parsers, quote a value escaped too.
#[test]
fn a_config_json_layers_warnings_quote_its_values_escaped() {
    let bad = json!([HOSTILE]);
    let mut said = Vec::new();
    Layer::from_config_json(
        "/r/.aspect/config.json",
        Some(&json!({
            "name": bad,
            "appearance": HOSTILE,
            "bazel_colors": HOSTILE,
            "show_logo": bad,
            "roles": bad,
        })),
        BTreeMap::new(),
        &mut said,
    );
    Layer::from_config_json(
        "/r/.aspect/config.json",
        Some(&bad),
        BTreeMap::new(),
        &mut said,
    );
    let layer = Layer {
        source: "/r/.aspect/config.json".into(),
        in_settings: true,
        roles: serde_json::Map::from_iter([("dark".to_owned(), bad.clone())]),
        ..Layer::default()
    };
    let theme = select(
        Some("aspect-dark"),
        &[layer],
        &Library::default(),
        &|| DEFAULT_FAMILY,
        &mut || Seen::Unknown,
    );
    said.extend(theme.warnings);
    said.push(parse_depth(&json!(HOSTILE)).unwrap_err());
    assert_eq!(said.len(), 8, "{said:#?}");
    for warning in &said {
        assert!(!acts_on_a_terminal(warning), "{warning:?}");
        assert!(warning.contains("\\u{9b}"), "{warning:?}");
    }
}

/// `f`'s result, run on a thread with the default stack, as a test's own
/// is; fails when it takes over 10 seconds, which the themes below take
/// in well under one even in a debug build. Resolving them in time
/// exponential in their roles, or merging a long chain a pass per role,
/// would take minutes or more, and recursing a call per reference or per
/// `extends` would overflow the stack.
fn in_bounded_time<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    let (done, result) = std::sync::mpsc::channel();
    let run = std::thread::spawn(move || {
        let _ = done.send(f());
    });
    match result.recv_timeout(std::time::Duration::from_secs(10)) {
        Ok(value) => value,
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
            std::panic::resume_unwind(run.join().expect_err("it sends unless it panics"))
        }
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
            panic!("does not finish within 10 seconds")
        }
    }
}

/// `n` plugin roles `go.r0`.., each a style whose `fg` and `bg` name the
/// next two, the last two naming the first two (a ring), or with `end` a
/// colour (a web every path through which ends there).
fn dense(n: usize, end: Option<Value>) -> serde_json::Map<String, Value> {
    (0..n)
        .map(|i| {
            let value = match &end {
                Some(end) if i + 2 >= n => end.clone(),
                _ => json!({
                    "fg": format!("@go.r{}", (i + 1) % n),
                    "bg": format!("@go.r{}", (i + 2) % n),
                }),
            };
            (format!("go.r{i}"), value)
        })
        .collect()
}

/// A role reached by exponentially many paths is resolved once per
/// palette.
#[test]
fn a_dense_web_of_references_resolves_in_linear_time() {
    let roles = dense(900, Some(json!("#102030")));
    let palette = in_bounded_time(move || {
        let theme = laid(&[Value::Object(roles)], Seen::Known(Appearance::Dark));
        Palette::new(theme, Some(Depth::TrueColor), true)
    });
    assert!(
        palette.theme().warnings.is_empty(),
        "{:?}",
        palette.theme().warnings
    );
    for i in 0..898 {
        assert_eq!(
            palette.params(&format!("go.r{i}")),
            "38;2;16;32;48;48;2;16;32;48",
            "go.r{i}"
        );
    }
    assert_eq!(palette.params("go.r899"), "38;2;16;32;48");
}

/// A dense ring of references laid over values for the same roles settles
/// with two of them giving way, and the rest, now a dense web, resolve once
/// each to check what settled and once to draw it.
#[test]
fn a_dense_ring_of_references_settles_in_linear_time() {
    let below: serde_json::Map<String, Value> = (0..900)
        .map(|i| (format!("go.r{i}"), json!("#102030")))
        .collect();
    let ring = dense(900, None);
    let palette = in_bounded_time(move || {
        let theme = laid(
            &[Value::Object(below), Value::Object(ring)],
            Seen::Known(Appearance::Dark),
        );
        Palette::new(theme, Some(Depth::TrueColor), true)
    });
    let warnings = &palette.theme().warnings;
    assert_eq!(warnings.len(), 2, "{warnings:#?}");
    for warning in warnings {
        assert!(warning.contains("its references make a cycle"), "{warning}");
    }
    for i in 0..900 {
        assert_ne!(palette.params(&format!("go.r{i}")), "", "go.r{i}");
    }
}

/// A chain of 20,000 references resolves without a call per reference.
#[test]
fn a_long_chain_of_references_resolves_without_deep_recursion() {
    let n = 20_000;
    let roles: BTreeMap<String, RoleSpec> = (0..n)
        .map(|i| {
            let spec = match i + 1 == n {
                true => RoleSpec::parse(&json!("#102030")),
                false => RoleSpec::parse(&json!(format!("@go.a{}", i + 1))),
            };
            (format!("go.a{i}"), spec.unwrap())
        })
        .collect();
    let style = in_bounded_time(move || {
        let target = Target {
            depth: Some(Depth::Ansi256),
            hyperlinks: true,
        };
        let style = Resolver::new(&roles, target).role("go.a0");
        assert_eq!(check(&roles, "go.a0"), Ok(()));
        style
    });
    assert_eq!(style.unwrap().params(), "38;5;234");
}

/// A chain of 10,000 references keeps the first [`MAX_ROLES`] roles a
/// theme has room for, each resolving to its end, whether laid as layers
/// or merged (`merged_roles`, which takes each role once).
#[test]
fn a_long_chain_of_references_keeps_the_most_roles() {
    let n = 10_000;
    let chain = Value::Object(
        (0..n)
            .map(|i| {
                let value = match i {
                    0 => json!("#102030"),
                    i => json!(format!("@go.a{:05}", i - 1)),
                };
                (format!("go.a{i:05}"), value)
            })
            .collect(),
    );
    let (alone, merged) = in_bounded_time(move || {
        let layers = [chain];
        let palette = |theme| Palette::new(theme, Some(Depth::Ansi256), true);
        let dark = Seen::Known(Appearance::Dark);
        (
            palette(laid(&layers, dark)),
            palette(laid_merged(&layers, dark)),
        )
    });
    let kept = MAX_ROLES - role_names().len();
    for palette in [&alone, &merged] {
        assert_eq!(
            palette.theme().warnings,
            [format!(
                "l \"roles\": a theme has at most {MAX_ROLES} roles; ignoring the {} past \
                 that, from \"go.a{kept:05}\" by name",
                n - kept
            )]
        );
        for i in [0, kept - 1] {
            assert_eq!(palette.params(&format!("go.a{i:05}")), "38;5;234", "{i}");
        }
        assert_eq!(palette.params(&format!("go.a{kept:05}")), "");
    }
}

/// A theme past [`MAX_EXTENDS`] themes deep extends `_base`, with a
/// warning, and its chain is built without a call per theme beyond that.
#[test]
fn an_extends_chain_too_deep_extends_base() {
    let n = 3000;
    let themes: serde_json::Map<String, Value> = (0..n)
        .map(|i| {
            let parent = match i + 1 == n {
                true => "aspect-dark".to_owned(),
                false => format!("t{}", i + 1),
            };
            (
                format!("t{i}"),
                json!({"extends": parent, "roles": {"go.x": i % 200}}),
            )
        })
        .collect();
    let theme = in_bounded_time(move || library(Value::Object(themes)).load("t0").unwrap());
    let deepest = MAX_EXTENDS - 1;
    assert_eq!(
        theme.warnings,
        [format!(
            "theme \"t{deepest}\": \"extends\" goes more than {MAX_EXTENDS} themes deep; \
             it extends \"_base\" instead of \"t{MAX_EXTENDS}\""
        )]
    );
    assert_eq!(params(&theme, "go.x", 256), "38;5;0");
    assert_eq!(
        params(&theme, "accent", 256),
        params(&Theme::builtin("ansi").unwrap(), "accent", 256)
    );
}

/// A theme holds at most [`MAX_ROLES`] roles: the new ones past that, by
/// name, are ignored with one warning, and a role it has already is still
/// set.
#[test]
fn a_theme_past_the_most_roles_ignores_the_rest() {
    let base = role_names().len();
    let mut roles: serde_json::Map<String, Value> = (0..MAX_ROLES - base + 5)
        .map(|i| (format!("go.r{i:04}"), json!("#102030")))
        .collect();
    roles.insert("accent".into(), json!("#405060"));
    let theme = library(json!({"t": {"extends": "aspect-dark", "roles": roles}}))
        .load("t")
        .unwrap();
    let first = MAX_ROLES - base;
    assert_eq!(
        theme.warnings,
        [format!(
            "theme \"t\": a theme has at most {MAX_ROLES} roles; ignoring the 5 past that, \
             from \"go.r{first:04}\" by name"
        )]
    );
    assert_eq!(theme.roles().count(), MAX_ROLES);
    assert_eq!(
        params(&theme, &format!("go.r{:04}", first - 1), 256),
        "38;5;234"
    );
    assert_eq!(params(&theme, &format!("go.r{first:04}"), 256), "");
    assert_eq!(params(&theme, "accent", 256), "38;5;239");
}

/// A logo colour whose name is a role resolves afresh: through a role the
/// palette resolved before, it may come back to that name, a cycle, so it
/// draws unstyled at draw time as it is at parse time.
#[test]
fn a_logo_colour_named_as_a_role_sees_a_cycle_through_it() {
    let mut logo = tree();
    logo["colors"]["s"] = json!("@my.r");
    let lib = library(json!({
        "parent": {"extends": "aspect-dark", "roles": {"my.r": "red"}, "logo": logo},
        "child": {"extends": "parent", "roles": {"logo.s": "green", "my.r": "@logo.s"}},
    }));
    let child = lib.load("child").unwrap();
    assert!(child.warnings.is_empty(), "{:?}", child.warnings);
    let palette = Palette::new(child, Some(Depth::Ansi256), true);
    assert_eq!(palette.params("my.r"), "32");
    assert!(
        palette.logo().unwrap()[0].starts_with(" ✦ "),
        "{:?}",
        palette.logo()
    );
}

/// A role that names one ignored past [`MAX_ROLES`] says so.
#[test]
fn a_reference_to_a_role_past_the_most_says_so() {
    let base = role_names().len();
    let mut roles: serde_json::Map<String, Value> = (0..MAX_ROLES - base + 1)
        .map(|i| (format!("go.r{i:04}"), json!("#102030")))
        .collect();
    roles.insert(
        "go.a".into(),
        json!(format!("@go.r{:04}", MAX_ROLES - base)),
    );
    let theme = library(json!({"t": {"extends": "aspect-dark", "roles": roles}}))
        .load("t")
        .unwrap();
    let past = format!("go.r{:04}", MAX_ROLES - base - 1);
    assert_eq!(
        theme.warnings,
        [
            format!(
                "theme \"t\": a theme has at most {MAX_ROLES} roles; ignoring the 2 past \
                 that, from {past:?} by name"
            ),
            format!(
                "theme \"t\": role \"go.a\": refers to {:?}, which is past the most \
                 roles a theme has; using no styling",
                format!("go.r{:04}", MAX_ROLES - base)
            ),
        ]
    );
}

/// A family with one variant, chosen for the other background, says it has
/// no variant for it, naming the one it has, and the default is used.
#[test]
fn a_family_missing_a_variant_says_which_it_has() {
    let lib = library(json!({"solo-light": {"extends": "aspect-light"}}));
    let theme = sel(None, Some(&json!("solo")), None, &lib, &mut || {
        Seen::Unknown
    });
    assert_eq!(theme.name, "aspect-dark");
    assert_eq!(
        theme.warnings,
        [
            r#"config.json "theme": family "solo" has no dark variant ("solo-dark" is not defined), only "solo-light"; define "solo-dark", or name "solo-light" itself; using "aspect""#
        ]
    );
    let light = sel(None, Some(&json!("solo")), None, &lib, &mut || {
        Seen::Known(Appearance::Light)
    });
    assert_eq!(light.name, "solo-light");
    assert!(light.warnings.is_empty(), "{:?}", light.warnings);
}
