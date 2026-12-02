//! The `category` of a task or command group: which section of
//! `aspect --help` lists it.
//!
//! A known id names a section with a fixed title and position
//! ([`KNOWN_CATEGORIES`]). Any other string is a section of its own, titled
//! with that string. [`normalize`] checks a category as written and maps a
//! known title, or a known id in any case, to the id, so the same section
//! cannot be spelled twice; the uncategorised section's title,
//! [`OTHER_TITLE`], is reserved.

/// The categories with a title of their own, in section order, as
/// `(id, title)`.
pub const KNOWN_CATEGORIES: &[(&str, &str)] = &[
    ("build", "Build & test"),
    ("code", "Code"),
    ("workspace", "Workspace"),
    ("account", "Account"),
    ("ci", "CI"),
    ("cli", "CLI"),
];

/// The title of the section that lists uncategorised commands.
pub const OTHER_TITLE: &str = "Other commands";

/// The longest category, in characters: it is a section title.
pub const MAX_CATEGORY_LEN: usize = 40;

/// `category` as `task()` or `task_group()` (named by `context`) stores it:
/// empty for uncategorised, the id for a known id in any case or a known
/// title, and otherwise the string as written. Fails on a category that is
/// not one short line of text: control characters, surrounding whitespace,
/// more than [`MAX_CATEGORY_LEN`] characters, a trailing `:` (the help adds
/// it), or the reserved [`OTHER_TITLE`].
pub fn normalize(category: &str, context: &str) -> Result<String, String> {
    if category.is_empty() {
        return Ok(String::new());
    }
    if category.chars().any(char::is_control) {
        return Err(format!(
            "{context} category {category:?} cannot contain control characters"
        ));
    }
    if category.trim() != category {
        return Err(format!(
            "{context} category {category:?} cannot have leading or trailing whitespace"
        ));
    }
    if category.chars().count() > MAX_CATEGORY_LEN {
        return Err(format!(
            "{context} category {category:?} is longer than {MAX_CATEGORY_LEN} characters"
        ));
    }
    if category.ends_with(':') {
        return Err(format!(
            "{context} category {category:?} cannot end with ':'; `aspect --help` adds it to the section title"
        ));
    }
    if category.eq_ignore_ascii_case(OTHER_TITLE) {
        return Err(format!(
            "{context} category {category:?} is reserved for uncategorised commands; omit `category` instead"
        ));
    }
    let known = KNOWN_CATEGORIES.iter().find(|(id, title)| {
        category.eq_ignore_ascii_case(id) || category.eq_ignore_ascii_case(title)
    });
    Ok(known.map_or(category, |(id, _)| id).to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_titles_and_ids_in_any_case_map_to_the_id() {
        for (written, id) in [
            ("cli", "cli"),
            ("CLI", "cli"),
            ("Build & test", "build"),
            ("build & TEST", "build"),
            ("Workspace", "workspace"),
        ] {
            assert_eq!(normalize(written, "task").as_deref(), Ok(id), "{written}");
        }
    }

    #[test]
    fn a_custom_category_is_kept_as_written() {
        assert_eq!(normalize("Release", "task").as_deref(), Ok("Release"));
        assert_eq!(normalize("", "task").as_deref(), Ok(""));
    }

    #[test]
    fn a_category_that_is_not_one_short_line_is_rejected() {
        for (bad, why) in [
            ("Deploy:", "cannot end with ':'"),
            (" Deploy", "whitespace"),
            ("De\tploy", "control characters"),
            ("De\u{1b}[1mploy", "control characters"),
            ("Other Commands", "reserved"),
        ] {
            let err = normalize(bad, "task").expect_err(bad);
            assert!(err.contains(why), "{bad:?}: {err}");
        }
        let long = "x".repeat(MAX_CATEGORY_LEN + 1);
        assert!(
            normalize(&long, "task")
                .unwrap_err()
                .contains("longer than")
        );
        assert!(normalize(&"x".repeat(MAX_CATEGORY_LEN), "task").is_ok());
    }
}
