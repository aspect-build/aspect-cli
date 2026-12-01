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
    if p.is_empty() {
        return ".";
    }
    let trimmed = p.trim_end_matches('/');
    if trimmed.is_empty() {
        return "/";
    }
    match trimmed.rfind('/') {
        Some(i) => &trimmed[i + 1..],
        None => trimmed,
    }
}

impl Label {
    /// Parses an absolute label (`//pkg:name`, `@repo//pkg:name`, `@repo`). A string
    /// that is not a label ends up whole in `target`.
    pub fn parse(target: &str) -> Label {
        let mut label = Label::default();
        let mut target = target.to_string();
        if target.starts_with('@') {
            let t = target.trim_start_matches('@').to_string();
            match t.split_once('/') {
                None => {
                    return Label {
                        repository: t.clone(),
                        package: String::new(),
                        target: t,
                    };
                }
                Some((repo, rest)) => {
                    label.repository = repo.to_string();
                    target = format!("/{rest}");
                }
            }
        }
        let (pkg, name) = match target.split_once(':') {
            Some((p, n)) => (p, Some(n)),
            None => (target.as_str(), None),
        };
        let pkg = pkg.strip_prefix("//").unwrap_or(pkg);
        label.package = pkg.to_string();
        match name {
            Some(n) if !n.is_empty() => label.target = n.to_string(),
            _ if !target.starts_with("//") => {
                label.target = target.clone();
                label.package = String::new();
            }
            _ => label.target = path_base(pkg).to_string(),
        }
        label
    }

    /// Parses a label that may be relative (`:name`, `name`) to package `pkg`.
    pub fn parse_relative(input: &str, pkg: &str) -> Label {
        if !input.starts_with('@') && !input.starts_with("//") {
            return Label {
                repository: String::new(),
                package: pkg.to_string(),
                target: input.trim_start_matches(':').to_string(),
            };
        }
        Label::parse(input)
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
    }
}
