//! A theme's `logo`: art the full-screen console's welcome card draws in
//! place of the Aspect mark, its `Aspect CLI` and version beside one row
//! (`name_row`) and its two links beside two others (`link_rows`), and a
//! `tagline` beside the first row neither of them takes.
//!
//! ```json
//! "logo": {
//!   "rows":  ["  /\\  ", " /  \\ ", "/____\\"],
//!   "paint": ["  aa  ", " abba ", "aaaaaa"],
//!   "colors": {"a": "@accent", "b": {"fg": "#ff8a3d", "bold": true}},
//!   "name_row": 0, "link_rows": [1, 2],
//!   "tagline": "Made by the team"
//! }
//! ```
//!
//! `paint` has a letter for each cell of `rows` naming its colour in
//! `colors`, a space for a cell left unstyled; a `colors` value is any role
//! value, resolved against the theme at the palette's depth
//! ([`crate::Palette::logo`]). A child theme's `logo` replaces its parent's
//! whole, and `null` drops it for the Aspect mark. One that is wrong in any
//! way is a warning for each fault, and the theme keeps its parent's.

use std::collections::BTreeMap;

use serde_json::Value;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::spec::RoleSpec;
use crate::{Depth, Entry, RESET, Target, resolve_spec, sgr};

/// The most rows a logo has.
pub const MAX_ROWS: usize = 8;

/// The most cells in a logo's row.
pub const MAX_CELLS: usize = 24;

/// A theme's logo, checked ([`Logo::parse`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Logo {
    /// The art, a row each, every row as many cells wide.
    pub rows: Vec<String>,
    /// For each row, a letter for each of its cells naming the cell's
    /// colour in `colors`, a space for a cell left unstyled.
    paint: Vec<String>,
    /// Each paint letter's role value.
    colors: BTreeMap<char, RoleSpec>,
    /// The row `Aspect CLI` and the version sit beside.
    pub name_row: usize,
    /// The rows the docs' and the source's links sit beside.
    pub link_rows: [usize; 2],
    /// What sits beside the first row that is neither `name_row` nor one
    /// of `link_rows`; may be empty.
    pub tagline: String,
}

/// What [`Logo::parse`] made of a theme's `logo`: the logo, or every fault
/// that keeps it from being drawn; and the warnings that do not (an
/// unknown key, a tagline with no row to sit beside).
pub(crate) struct Parsed {
    pub logo: Result<Logo, Vec<String>>,
    pub warnings: Vec<String>,
}

/// The most characters of a value a warning quotes.
const QUOTED_CHARS: usize = 40;

/// `value` as a warning quotes it: compact JSON, each control or format
/// character (C0, C1, bidirectional and zero-width ones) written as
/// `\u{…}` so none reaches the terminal, cut to [`QUOTED_CHARS`] with `…`.
pub(crate) fn quoted(value: &Value) -> String {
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

/// `key` of `def` as a list of 1 to [`MAX_ROWS`] strings, or None with
/// its fault: missing, not a list, too long or too short, or an item that
/// is no string (each named, `"rows"[1] must be a string, got 1`).
fn strings(
    def: &serde_json::Map<String, Value>,
    key: &str,
    faults: &mut Vec<String>,
) -> Option<Vec<String>> {
    let items = match def.get(key) {
        Some(Value::Array(items)) => items,
        Some(other) => {
            faults.push(format!(
                "\"{key}\" must be a list of strings, got {}",
                quoted(other)
            ));
            return None;
        }
        None => {
            faults.push(format!("has no \"{key}\""));
            return None;
        }
    };
    if !(1..=MAX_ROWS).contains(&items.len()) {
        faults.push(format!(
            "\"{key}\" must have 1 to {MAX_ROWS} rows, has {}",
            items.len()
        ));
        return None;
    }
    let mut out = Vec::new();
    for (at, item) in items.iter().enumerate() {
        match item.as_str() {
            Some(text) => out.push(text.to_string()),
            None => faults.push(format!(
                "\"{key}\"[{at}] must be a string, got {}",
                quoted(item)
            )),
        }
    }
    (out.len() == items.len()).then_some(out)
}

impl Logo {
    /// `value` as a logo whose `colors` refer to `roles`
    /// ([`Parsed::logo`]), or every fault it has: `rows` not 1 to
    /// [`MAX_ROWS`] strings, each 1 to [`MAX_CELLS`] cells and all as
    /// wide, with no control or bidirectional formatting character and no
    /// sequence whose width differs from its characters' (an emoji with
    /// U+FE0F or a joiner, which terminals draw differently); `paint` not a
    /// string of ASCII letters and spaces for each row, one for each of its
    /// cells; a paint letter `colors` has no value for, or a value that
    /// does not parse or resolve; `name_row` and `link_rows` (two) not
    /// three different rows of the logo; a tagline that is no string or
    /// holds a control or bidirectional formatting character. A check that
    /// needs `rows` is skipped where `rows` itself is at fault. A cell's
    /// width is [`UnicodeWidthChar::width`]'s for each character, as the
    /// full-screen console counts it. An unknown key, and a tagline with no
    /// row left free for it, are warnings ([`Parsed::warnings`]) that keep
    /// the logo.
    pub(crate) fn parse(value: &Value, roles: &BTreeMap<String, RoleSpec>) -> Parsed {
        let mut warnings = Vec::new();
        let Value::Object(def) = value else {
            return Parsed {
                logo: Err(vec![format!(
                    "must be an object or null, got {}",
                    quoted(value)
                )]),
                warnings,
            };
        };
        let mut faults = Vec::new();
        for key in def.keys() {
            if !matches!(
                key.as_str(),
                "rows" | "paint" | "colors" | "name_row" | "link_rows" | "tagline"
            ) {
                warnings.push(format!(
                    "has an unknown key {}; ignoring it",
                    quoted(&Value::String(key.clone()))
                ));
            }
        }
        let rows = strings(def, "rows", &mut faults);
        let paint = strings(def, "paint", &mut faults);
        // Each row's cells, its characters' widths summed, where every row
        // reads; else None, and the checks that count cells are skipped.
        let mut widths: Option<Vec<usize>> = None;
        if let Some(rows) = &rows {
            let before = faults.len();
            let counted: Vec<usize> = rows
                .iter()
                .map(|r| r.chars().map(|c| c.width().unwrap_or(0)).sum())
                .collect();
            for (at, row) in rows.iter().enumerate() {
                if let Err(e) = crate::glyph(&Value::String(row.clone()), false) {
                    faults.push(format!("\"rows\"[{at}] {e}"));
                } else if row.width() != counted[at] {
                    faults.push(format!(
                        "\"rows\"[{at}] holds a sequence terminals draw at another width than its characters' \
                         (an emoji with U+FE0F or a joiner); use single characters"
                    ));
                }
            }
            widths = (faults.len() == before).then_some(counted);
        }
        if let Some(widths) = &widths {
            for (at, width) in widths.iter().enumerate() {
                if !(1..=MAX_CELLS).contains(width) {
                    faults.push(format!(
                        "\"rows\"[{at}] must be 1 to {MAX_CELLS} cells wide, is {width}"
                    ));
                }
            }
            if widths.iter().any(|w| *w != widths[0]) {
                faults.push(format!(
                    "\"rows\" must all be as many cells wide, are {}",
                    widths
                        .iter()
                        .map(usize::to_string)
                        .collect::<Vec<_>>()
                        .join(", ")
                ));
            }
        }
        if let Some(paint) = &paint {
            for (at, letters) in paint.iter().enumerate() {
                if !letters.chars().all(|c| c == ' ' || c.is_ascii_alphabetic()) {
                    faults.push(format!(
                        "\"paint\"[{at}] must hold only ASCII letters and spaces, got {}",
                        quoted(&Value::String(letters.clone()))
                    ));
                }
            }
            if let Some(widths) = &widths {
                if paint.len() != widths.len() {
                    faults.push(format!(
                        "\"paint\" must have a row for each of the {} rows, has {}",
                        widths.len(),
                        paint.len()
                    ));
                }
                for (at, (letters, width)) in paint.iter().zip(widths).enumerate() {
                    if letters.chars().count() != *width {
                        faults.push(format!(
                            "\"paint\"[{at}] must have a letter or space for each of its row's {width} cells, has {}",
                            letters.chars().count()
                        ));
                    }
                }
            }
        }
        let mut colors = BTreeMap::new();
        match def.get("colors") {
            Some(Value::Object(map)) => {
                for (key, value) in map {
                    let mut chars = key.chars();
                    let letter = match (chars.next(), chars.next()) {
                        (Some(letter), None) if letter.is_ascii_alphabetic() => letter,
                        _ => {
                            faults.push(format!(
                                "\"colors\" key {} must be one ASCII letter",
                                quoted(&Value::String(key.clone()))
                            ));
                            continue;
                        }
                    };
                    match parsed_colour(key, value, roles) {
                        Ok(spec) => {
                            colors.insert(letter, spec);
                        }
                        Err(e) => faults.push(format!("\"colors.{key}\" {e}")),
                    }
                }
            }
            Some(other) => faults.push(format!(
                "\"colors\" must be an object of paint letters to role values, got {}",
                quoted(other)
            )),
            None => faults.push("has no \"colors\"".to_string()),
        }
        if let (Some(paint), Some(keyed)) = (&paint, def.get("colors").and_then(Value::as_object)) {
            let mut unpainted: Vec<char> = paint
                .iter()
                .flat_map(|p| p.chars())
                .filter(|c| c.is_ascii_alphabetic() && !keyed.contains_key(&c.to_string()))
                .collect();
            unpainted.sort();
            unpainted.dedup();
            for letter in unpainted {
                faults.push(format!(
                    "\"paint\" uses {letter:?}, which \"colors\" has no value for"
                ));
            }
        }
        let count = rows.as_ref().map(Vec::len);
        let row_index = |key: &str, value: &Value, faults: &mut Vec<String>| {
            let count = count?;
            match value.as_u64() {
                Some(at) if (at as usize) < count => Some(at as usize),
                _ => {
                    faults.push(format!(
                        "\"{key}\" must be a row of the logo, 0 to {}, got {}",
                        count - 1,
                        quoted(value)
                    ));
                    None
                }
            }
        };
        let name_row = match def.get("name_row") {
            Some(v) => row_index("name_row", v, &mut faults),
            None => {
                faults.push("has no \"name_row\"".to_string());
                None
            }
        };
        let link_rows = match def.get("link_rows") {
            Some(Value::Array(items)) if items.len() == 2 => {
                let docs = row_index("link_rows", &items[0], &mut faults);
                let source = row_index("link_rows", &items[1], &mut faults);
                docs.zip(source)
            }
            Some(other) => {
                faults.push(format!(
                    "\"link_rows\" must be a list of two rows, got {}",
                    quoted(other)
                ));
                None
            }
            None => {
                faults.push("has no \"link_rows\"".to_string());
                None
            }
        };
        if let (Some(name), Some((docs, source))) = (name_row, link_rows)
            && (name == docs || name == source || docs == source)
        {
            faults.push(format!(
                "\"name_row\" and \"link_rows\" must be three different rows, are {name}, {docs} and {source}"
            ));
        }
        let tagline = match def.get("tagline") {
            None => String::new(),
            Some(v @ Value::String(_)) => crate::glyph(v, false).unwrap_or_else(|e| {
                faults.push(format!("\"tagline\" {e}"));
                String::new()
            }),
            Some(other) => {
                faults.push(format!(
                    "\"tagline\" must be a string, got {}",
                    quoted(other)
                ));
                String::new()
            }
        };
        if !tagline.is_empty() && count == Some(3) && name_row.is_some() && link_rows.is_some() {
            warnings.push(
                "has a \"tagline\" but no row besides \"name_row\" and \"link_rows\" for it to sit beside; it shows none"
                    .to_string(),
            );
        }
        let logo = match (faults.is_empty(), rows, paint, name_row, link_rows) {
            (true, Some(rows), Some(paint), Some(name_row), Some((docs, source))) => Ok(Logo {
                rows,
                paint,
                colors,
                name_row,
                link_rows: [docs, source],
                tagline,
            }),
            _ => Err(faults),
        };
        Parsed { logo, warnings }
    }

    /// The rows drawn at `target`'s depth over `roles`: each run of cells
    /// whose paint letter is the same in its colour's SGR and a reset, a
    /// cell left unstyled (a space in `paint`, or a colour with no styling
    /// here) as it is. A wide character takes the letter of its first
    /// cell, a zero-width one the letter of the character before it.
    pub(crate) fn styled(&self, roles: &BTreeMap<String, RoleSpec>, target: Target) -> Vec<String> {
        let params: BTreeMap<char, String> = self
            .colors
            .iter()
            .map(|(letter, spec)| {
                let style =
                    resolve_spec(roles, &format!("logo.{letter}"), spec, target, &mut vec![])
                        .unwrap_or_default();
                (*letter, Entry::of(style, target.depth).params)
            })
            .collect();
        self.rows
            .iter()
            .zip(&self.paint)
            .map(|(row, paint)| {
                let letters: Vec<char> = paint.chars().collect();
                let mut runs: Vec<(&str, String)> = Vec::new();
                let mut cell = 0;
                let mut current = "";
                for c in row.chars() {
                    let width = c.width().unwrap_or(0);
                    if width > 0 {
                        current = letters
                            .get(cell)
                            .and_then(|l| params.get(l))
                            .map_or("", String::as_str);
                        cell += width;
                    }
                    match runs.last_mut() {
                        Some((p, text)) if *p == current => text.push(c),
                        _ => runs.push((current, c.to_string())),
                    }
                }
                runs.into_iter()
                    .map(|(p, text)| match p {
                        "" => text,
                        p => format!("{}{text}{RESET}", sgr(p)),
                    })
                    .collect()
            })
            .collect()
    }
}

/// A `colors` value, parsed and resolving against `roles` at every depth.
fn parsed_colour(
    key: &str,
    value: &Value,
    roles: &BTreeMap<String, RoleSpec>,
) -> Result<RoleSpec, String> {
    let spec = RoleSpec::parse(value)?;
    for depth in Depth::ALL {
        let target = Target {
            depth: Some(depth),
            hyperlinks: false,
        };
        resolve_spec(roles, &format!("logo.{key}"), &spec, target, &mut vec![])
            .map_err(|e| e.to_string())?;
    }
    Ok(spec)
}
