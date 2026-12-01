//! Bazel labels, as buildtools' `labels` package parses and prints them.

/// A target label.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct Label {
    /// The repository, empty for the current one.
    pub repository: String,
    /// The package, empty for the root package.
    pub package: String,
    /// The target name.
    pub target: String,
}

/// The last element of a slash-separated path, as Go's `path.Base`.
pub(crate) fn path_base(p: &str) -> &str {
    // The split points are ASCII, so the slice is UTF-8 when `p` is.
    std::str::from_utf8(path_base_bytes(p.as_bytes())).unwrap()
}

fn path_base_bytes(p: &[u8]) -> &[u8] {
    if p.is_empty() {
        return b".";
    }
    let end = p.iter().rposition(|&c| c != b'/').map_or(0, |i| i + 1);
    let trimmed = &p[..end];
    if trimmed.is_empty() {
        return b"/";
    }
    match trimmed.iter().rposition(|&c| c == b'/') {
        Some(i) => &trimmed[i + 1..],
        None => trimmed,
    }
}

/// A label's parts as bytes, the way Go strings hold them, for string literals
/// whose value is not UTF-8. [`Label`] is the same parse on text.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct RawLabel {
    pub repository: Vec<u8>,
    pub package: Vec<u8>,
    pub target: Vec<u8>,
}

impl RawLabel {
    /// [`Label::parse`] on bytes.
    pub(crate) fn parse(target: &[u8]) -> RawLabel {
        let mut label = RawLabel::default();
        let mut target = target.to_vec();
        if target.starts_with(b"@") {
            let t: Vec<u8> = target.iter().copied().skip_while(|&c| c == b'@').collect();
            match t.iter().position(|&c| c == b'/') {
                None => {
                    return RawLabel {
                        repository: t.clone(),
                        package: Vec::new(),
                        target: t,
                    };
                }
                Some(i) => {
                    label.repository = t[..i].to_vec();
                    target = t[i..].to_vec();
                }
            }
        }
        let (pkg, name) = match target.iter().position(|&c| c == b':') {
            Some(i) => (&target[..i], Some(&target[i + 1..])),
            None => (&target[..], None),
        };
        let pkg = pkg.strip_prefix(b"//").unwrap_or(pkg);
        label.package = pkg.to_vec();
        match name {
            Some(n) if !n.is_empty() => label.target = n.to_vec(),
            _ if !target.starts_with(b"//") => {
                label.target = target.clone();
                label.package = Vec::new();
            }
            _ => label.target = path_base_bytes(pkg).to_vec(),
        }
        label
    }

    /// [`Label::parse_relative`] on bytes.
    pub(crate) fn parse_relative(input: &[u8], pkg: &[u8]) -> RawLabel {
        if !input.starts_with(b"@") && !input.starts_with(b"//") {
            let start = input.iter().position(|&c| c != b':').unwrap_or(input.len());
            return RawLabel {
                repository: Vec::new(),
                package: pkg.to_vec(),
                target: input[start..].to_vec(),
            };
        }
        RawLabel::parse(input)
    }

    fn into_label(self) -> Label {
        // Every part is split from the input at ASCII bytes.
        let text = |b: Vec<u8>| String::from_utf8(b).unwrap();
        Label {
            repository: text(self.repository),
            package: text(self.package),
            target: text(self.target),
        }
    }
}

impl Label {
    /// Parses an absolute label (`//pkg:name`, `@repo//pkg:name`, `@repo`). A string
    /// that is not a label ends up whole in `target`.
    pub fn parse(target: &str) -> Label {
        RawLabel::parse(target.as_bytes()).into_label()
    }

    /// Parses a label that may be relative (`:name`, `name`) to package `pkg`.
    pub fn parse_relative(input: &str, pkg: &str) -> Label {
        RawLabel::parse_relative(input.as_bytes(), pkg.as_bytes()).into_label()
    }

    /// The absolute form, leaving out a target name equal to the package's last
    /// directory (`//pkg/foo:foo` is `//pkg/foo`).
    pub fn format(&self) -> String {
        let mut b = String::new();
        if !self.repository.is_empty() {
            b.push('@');
            b.push_str(&self.repository);
        }
        if self.repository == self.target && self.package.is_empty() {
            return b;
        }
        b.push_str("//");
        b.push_str(&self.package);
        if self.target != path_base(&self.package) {
            b.push(':');
            b.push_str(&self.target);
        }
        b
    }

    /// The form relative to `pkg`: `:name` within it, absolute elsewhere.
    pub fn format_relative(&self, pkg: &str) -> String {
        if !self.repository.is_empty() || pkg != self.package {
            return self.format();
        }
        format!(":{}", self.target)
    }
}

/// Rewrites an absolute label to its canonical form relative to `pkg`; anything
/// else (a relative label, a file name) is returned unchanged.
pub fn shorten(input: &str, pkg: &str) -> String {
    if !input.starts_with("//") && !input.starts_with('@') {
        return input.to_string();
    }
    Label::parse(input).format_relative(pkg)
}

/// Reports whether two labels name the same target, relative to `pkg`.
pub fn equal(label1: &str, label2: &str, pkg: &str) -> bool {
    Label::parse_relative(label1, pkg) == Label::parse_relative(label2, pkg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_and_format() {
        let l = Label::parse("@repo//pkg/foo:foo");
        assert_eq!(
            (l.repository.as_str(), l.package.as_str(), l.target.as_str()),
            ("repo", "pkg/foo", "foo")
        );
        assert_eq!(l.format(), "@repo//pkg/foo");
        assert_eq!(Label::parse("@repo").format(), "@repo");
        assert_eq!(Label::parse("//a/b").target, "b");
        assert_eq!(shorten("//a/b:c", "a/b"), ":c");
        assert_eq!(shorten("x.go", "a"), "x.go");
        assert!(equal(":c", "//a/b:c", "a/b"));
        assert_eq!(Label::parse("@@r//p").repository, "r");
        assert_eq!(Label::parse("x/y").target, "x/y");
        assert_eq!(RawLabel::parse(b"//a\xff").target, b"a\xff");
    }
}
