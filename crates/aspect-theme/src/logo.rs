//! A theme's `logo`: art the full-screen console's welcome card draws in
//! place of the Aspect mark, its `Aspect CLI` and version beside one row
//! (`name_row`) and its two links beside two others (`link_rows`), and a
//! `tagline` beside the first row left free.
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
//! whole. One that is wrong in any way is a warning for each fault, and the
//! theme keeps its parent's.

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
    /// What sits beside the first row nothing else does; may be empty.
    pub tagline: String,
}

impl Logo {
    /// `value` as a logo whose `colors` refer to `roles`, or every fault
    /// it has: an unknown key; `rows` not 1 to [`MAX_ROWS`] strings, each
    /// 1 to [`MAX_CELLS`] cells (as a terminal's width tables count them)
    /// and all as wide; `paint` not a string of letters and spaces for each
    /// row, as many as its cells; a paint letter `colors` has no value for,
    /// or a value that does not parse or resolve; `name_row` and
    /// `link_rows` (two) not distinct rows of the logo; a control or
    /// bidirectional formatting character in a row or the tagline.
    pub(crate) fn parse(
        value: &Value,
        roles: &BTreeMap<String, RoleSpec>,
    ) -> Result<Logo, Vec<String>> {
        let Value::Object(def) = value else {
            return Err(vec![format!("must be an object, got {value}")]);
        };
        let mut faults = Vec::new();
        for key in def.keys() {
            if !matches!(
                key.as_str(),
                "rows" | "paint" | "colors" | "name_row" | "link_rows" | "tagline"
            ) {
                faults.push(format!("has an unknown key {key:?}"));
            }
        }
        let strings = |key: &str, faults: &mut Vec<String>| match def.get(key) {
            Some(Value::Array(items)) if items.iter().all(Value::is_string) => items
                .iter()
                .filter_map(Value::as_str)
                .map(String::from)
                .collect(),
            Some(other) => {
                faults.push(format!("\"{key}\" must be a list of strings, got {other}"));
                Vec::new()
            }
            None => {
                faults.push(format!("has no \"{key}\""));
                Vec::new()
            }
        };
        let rows = strings("rows", &mut faults);
        let paint = strings("paint", &mut faults);
        if def.get("rows").is_some_and(Value::is_array) && !(1..=MAX_ROWS).contains(&rows.len()) {
            faults.push(format!(
                "\"rows\" must have 1 to {MAX_ROWS} rows, has {}",
                rows.len()
            ));
        }
        let widths: Vec<usize> = rows.iter().map(|r| r.width()).collect();
        for (at, row) in rows.iter().enumerate() {
            if let Err(e) = crate::glyph(&Value::String(row.clone()), false) {
                faults.push(format!("\"rows\"[{at}] {e}"));
            }
            if !(1..=MAX_CELLS).contains(&widths[at]) {
                faults.push(format!(
                    "\"rows\"[{at}] must be 1 to {MAX_CELLS} cells wide, is {}",
                    widths[at]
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
        if def.get("paint").is_some_and(Value::is_array) && paint.len() != rows.len() {
            faults.push(format!(
                "\"paint\" must have a row for each of the {} rows, has {}",
                rows.len(),
                paint.len()
            ));
        }
        for (at, (letters, width)) in paint.iter().zip(&widths).enumerate() {
            if !letters.chars().all(|c| c == ' ' || c.is_ascii_alphabetic()) {
                faults.push(format!(
                    "\"paint\"[{at}] must hold only ASCII letters and spaces, got {letters:?}"
                ));
            }
            if letters.chars().count() != *width {
                faults.push(format!(
                    "\"paint\"[{at}] must have a letter or space for each of its row's {width} cells, has {}",
                    letters.chars().count()
                ));
            }
        }
        let mut colors = BTreeMap::new();
        match def.get("colors") {
            Some(Value::Object(map)) => {
                for (key, value) in map {
                    let mut chars = key.chars();
                    let (Some(letter), None) = (chars.next(), chars.next()) else {
                        faults.push(format!("\"colors\" key {key:?} must be one ASCII letter"));
                        continue;
                    };
                    if !letter.is_ascii_alphabetic() {
                        faults.push(format!("\"colors\" key {key:?} must be one ASCII letter"));
                        continue;
                    }
                    match parsed_colour(key, value, roles) {
                        Ok(spec) => {
                            colors.insert(letter, spec);
                        }
                        Err(e) => faults.push(format!("\"colors.{key}\" {e}")),
                    }
                }
            }
            Some(other) => faults.push(format!(
                "\"colors\" must be an object of paint letters to role values, got {other}"
            )),
            None => faults.push("has no \"colors\"".to_string()),
        }
        let keyed = def.get("colors").map(|c| c.as_object());
        let mut unpainted: Vec<char> = paint
            .iter()
            .flat_map(|p| p.chars())
            .filter(|c| c.is_ascii_alphabetic())
            .filter(|c| {
                keyed
                    .flatten()
                    .is_some_and(|m| !m.contains_key(&c.to_string()))
            })
            .collect();
        unpainted.sort();
        unpainted.dedup();
        for letter in unpainted {
            faults.push(format!(
                "\"paint\" uses {letter:?}, which \"colors\" has no value for"
            ));
        }
        let row_index = |key: &str, value: &Value, faults: &mut Vec<String>| match value.as_u64() {
            Some(at) if (at as usize) < rows.len() => Some(at as usize),
            _ => {
                faults.push(format!(
                    "\"{key}\" must be a row of the logo, 0 to {}, got {value}",
                    rows.len().saturating_sub(1)
                ));
                None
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
                    "\"link_rows\" must be a list of two rows, got {other}"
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
            Some(v) => crate::glyph(v, false).unwrap_or_else(|e| {
                faults.push(format!("\"tagline\" {e}"));
                String::new()
            }),
        };
        match (faults.is_empty(), name_row, link_rows) {
            (true, Some(name_row), Some((docs, source))) => Ok(Logo {
                rows,
                paint,
                colors,
                name_row,
                link_rows: [docs, source],
                tagline,
            }),
            _ => Err(faults),
        }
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
