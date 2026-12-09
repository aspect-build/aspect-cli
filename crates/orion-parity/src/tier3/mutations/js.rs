//! The JS ops: edits of the shapes aspect-gazelle's JS language reads when it
//! merges a target into an existing rule, each behind bugs that the
//! aspect-gazelle JS reviews found. They apply only where aspect-gazelle is
//! the reference and JS is enabled.
//!
//! - `js-package`: a new package with a `ts_project` or `js_library` listing
//!   `srcs` and `assets`, its asset written as a path, a label of one of the
//!   main repository's forms (`:f`, `//d:f`, `@//d:f`, `@@//d:f`), a
//!   non-ASCII name, an `@icons/` path, a dotfile or a name with braces, and
//!   its sources importing it or not. It is the seed the other ops use where
//!   the repository has no such rule.
//! - `js-drop-transpiled`: deletes every transpiled source of a `ts_project`
//!   with `assets` (added if it has none), so its target becomes a
//!   `js_library`, leaving a declaration or JS file or nothing.
//! - `js-keep`: `# keep` (or `# keep: reason`) above a rule, after `)` or
//!   `x(`, above `srcs` or `assets`, after its value, between `=` and the
//!   value, after `[`, or on one entry.
//! - `js-attr-value`: replaces `srcs` or `assets` with a glob (plain, with a
//!   variable `exclude`, with `{}` or matching dotfiles), a select, a list
//!   plus a glob or a select, a name assigned above the rule, or a
//!   parenthesised list.
//! - `js-map-kind`: `map_kind` of `ts_project`, `js_library` or both, to
//!   another kind, to itself, through a chain or both to one kind, or an
//!   `alias_kind` of `ts_project`; sometimes with a package's rules renamed
//!   to the kind they map to.
//! - `js-pin-srcs`: pins `srcs` while a source imports an asset or a
//!   `js_asset_files` directive matches one, sometimes with a file of another
//!   package importing the asset.
//! - `js-import-spec`: a relative import whose first segment names an npm
//!   package or Node.js builtin (`../jquery/x`), or that normalises to a
//!   root-level name (`../fs`), with the file there or not.
//! - `js-repo-name`: a `repo_name` on the root module, with an entry of a
//!   rule written as a label of that name.
//!
//! An op that edits a rule picks a JS rule of the tree (a `ts_project`,
//! `js_library` or a kind a `map_kind` or `alias_kind` directive gives them),
//! or, when there is none or by chance, writes a new package and edits that,
//! all within the one op.

use std::collections::{BTreeMap, BTreeSet};

use super::{Gen, is_rule_start, relative};
use crate::tier3::view::{Lang, base, dir, is_build_name, join};

/// A package a JS op edits: its BUILD file's lines and the op's edits to the
/// package's other files so far, by path.
struct Pkg {
    dir: String,
    build: String,
    lines: Vec<String>,
    files: BTreeMap<String, Option<String>>,
}

/// A run of lines, both ends included.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Span {
    start: usize,
    end: usize,
}

const TS_EXTS: &[&str] = &[".ts", ".tsx", ".mts", ".cts"];
const DECL_EXTS: &[&str] = &[".d.ts", ".d.mts", ".d.cts"];
const JS_EXTS: &[&str] = &[".js", ".jsx", ".mjs", ".cjs"];

fn transpiled(name: &str) -> bool {
    TS_EXTS.iter().any(|e| name.ends_with(e)) && !DECL_EXTS.iter().any(|e| name.ends_with(e))
}

fn js_source(name: &str) -> bool {
    TS_EXTS.iter().chain(JS_EXTS).any(|e| name.ends_with(e))
}

impl Gen<'_, '_, '_> {
    fn js_enabled(&self) -> bool {
        self.repo.src.reference == "aspect-gazelle" && self.repo.src.langs.contains(&Lang::Js)
    }

    /// The kinds a JS rule of the tree may have: `ts_project` and
    /// `js_library`, and what `map_kind` and `alias_kind` directives give
    /// them; and of those, the ones a `ts_project` may have.
    fn js_kinds(&self) -> (BTreeSet<String>, BTreeSet<String>) {
        let mut maps: Vec<(String, String)> = Vec::new();
        for path in self.build_files() {
            let Some(text) = self.view.read(&path) else {
                continue;
            };
            for line in text.lines() {
                let Some(rest) = line
                    .strip_prefix("# gazelle:")
                    .or_else(|| line.strip_prefix("# aspect:"))
                else {
                    continue;
                };
                let words: Vec<&str> = rest.split_whitespace().collect();
                match words.as_slice() {
                    ["map_kind", from, to, ..] => maps.push((from.to_string(), to.to_string())),
                    ["alias_kind", wrapper, kind] => {
                        maps.push((kind.to_string(), wrapper.to_string()))
                    }
                    _ => {}
                }
            }
        }
        let close = |mut set: BTreeSet<String>| {
            for _ in 0..3 {
                for (from, to) in &maps {
                    if set.contains(from) {
                        set.insert(to.clone());
                    }
                }
            }
            set
        };
        let ts = close(BTreeSet::from(["ts_project".to_string()]));
        let all = close(BTreeSet::from([
            "ts_project".to_string(),
            "js_library".to_string(),
        ]));
        (all, ts)
    }

    /// The BUILD files with a rule of one of `kinds`.
    fn js_rule_files(&self, kinds: &BTreeSet<String>) -> Vec<String> {
        self.build_files()
            .into_iter()
            .filter(|p| {
                self.view.read(p).is_some_and(|t| {
                    let lines: Vec<String> = t.lines().map(str::to_string).collect();
                    rules(&lines).iter().any(|(k, _)| kinds.contains(k))
                })
            })
            .collect()
    }

    fn pkg_at(&self, build: &str) -> Option<Pkg> {
        let text = self.view.read(build)?;
        Some(Pkg {
            dir: dir(build).to_string(),
            build: build.to_string(),
            lines: text.lines().map(str::to_string).collect(),
            files: BTreeMap::new(),
        })
    }

    /// A package with a rule of `kinds`: mostly one of the tree's, else a new
    /// one with a `ts_project` when `ts`, or by chance.
    fn pkg_with(&mut self, kinds: &BTreeSet<String>, ts: bool) -> Option<Pkg> {
        let existing = self.js_rule_files(kinds);
        if !existing.is_empty() && self.rng.chance(60) {
            let build = self.rng.pick(&existing)?.clone();
            return self.pkg_at(&build);
        }
        let ts = ts || self.rng.chance(70);
        self.synthetic(ts).map(|(pkg, _)| pkg)
    }

    /// The names of the files directly in `pkg`'s directory, with its edits.
    fn pkg_files(&self, pkg: &Pkg) -> BTreeSet<String> {
        let mut out: BTreeSet<String> = self
            .view
            .files()
            .into_iter()
            .filter(|f| dir(f) == pkg.dir && !matches!(pkg.files.get(f), Some(None)))
            .map(|f| base(&f).to_string())
            .collect();
        out.extend(
            pkg.files
                .iter()
                .filter(|(p, c)| c.is_some() && dir(p) == pkg.dir)
                .map(|(p, _)| base(p).to_string()),
        );
        out.retain(|n| !is_build_name(n));
        out
    }

    /// The content of `path` with `pkg`'s edits.
    fn pkg_read(&self, pkg: &Pkg, path: &str) -> Option<String> {
        match pkg.files.get(path) {
            Some(c) => c.clone(),
            None => self.view.read(path),
        }
    }

    /// Writes `pkg`'s BUILD file and its other files.
    fn emit(&mut self, pkg: Pkg) {
        let mut text = pkg.lines.join("\n");
        text.push('\n');
        self.set(pkg.build, Some(text));
        for (path, content) in pkg.files {
            self.set(path, content);
        }
    }

    /// A new package, not yet written, and the shape of its asset entry.
    fn synthetic(&mut self, ts: bool) -> Option<(Pkg, &'static str)> {
        let parent = self.dir_for(Lang::Js);
        let stem = format!("{}{}js", self.word(), self.n);
        let d = self.fresh(&parent, Some(&stem), "")?;
        let n = self.n;
        let mut srcs: Vec<String> = Vec::new();
        if ts {
            srcs.push("index.ts".into());
            if self.rng.chance(30) {
                srcs.push(format!("a{n}.ts"));
            }
        }
        match self.rng.below(3) {
            0 => srcs.push("types.d.ts".into()),
            1 => srcs.push("util.js".into()),
            _ => {}
        }
        if srcs.is_empty() {
            srcs.push("index.js".into());
        }
        let shape = *self
            .rng
            .pick(&[
                "path",
                "path",
                "label",
                "non-ascii",
                "at-path",
                "dotfile",
                "braces",
            ])
            .expect("shapes");
        let asset = match shape {
            "non-ascii" => "ünï.svg".to_string(),
            "at-path" => "@icons/x.svg".to_string(),
            "dotfile" => ".hidden.svg".to_string(),
            "braces" => "{a}.svg".to_string(),
            _ => self
                .rng
                .pick(&["logo.svg", "styles.css", "data.json", "l10n.yml"])
                .expect("assets")
                .to_string(),
        };
        let entry = if shape == "label" {
            match self.rng.below(4) {
                0 => format!(":{asset}"),
                1 => format!("//{d}:{asset}"),
                2 => format!("@//{d}:{asset}"),
                _ => format!("@@//{d}:{asset}"),
            }
        } else {
            asset.clone()
        };
        let mut assets = vec![entry];
        if self.rng.chance(30) {
            assets.push("extra.css".into());
        }
        let mut files = BTreeMap::new();
        let imports = self.rng.chance(60);
        for s in &srcs {
            let mut text = String::new();
            if imports && transpiled(s) {
                text += &format!("import \"./{asset}\";\n\n");
            }
            text += &if s.ends_with(".d.ts") {
                format!("export declare const t{n}: number;\n")
            } else {
                format!("export const fuzz{n} = 1;\n")
            };
            files.insert(join(&d, s), Some(text));
        }
        for a in [asset.as_str(), "extra.css"] {
            if a == "extra.css" && assets.len() < 2 {
                continue;
            }
            files.insert(join(&d, a), Some(asset_content(a)));
        }
        let kind = if ts { "ts_project" } else { "js_library" };
        let mut lines = vec![load_line(kind), String::new(), format!("{kind}(")];
        lines.push(format!("    name = {},", quote(base(&d))));
        lines.extend(list_attr("srcs", &srcs));
        lines.extend(list_attr("assets", &assets));
        lines.push(")".into());
        let pkg = Pkg {
            build: join(&d, "BUILD.bazel"),
            dir: d,
            lines,
            files,
        };
        Some((pkg, shape))
    }

    pub(super) fn js_package_op(&mut self) -> Option<String> {
        if !self.js_enabled() {
            return None;
        }
        let ts = self.rng.chance(70);
        let (pkg, shape) = self.synthetic(ts)?;
        self.emit(pkg);
        Some(format!(
            "js-package:{}:{shape}",
            if ts { "ts_project" } else { "js_library" }
        ))
    }

    /// Adds `assets` naming an asset of the package, written if missing, to
    /// the rule at `rule`.
    fn add_assets(&mut self, pkg: &mut Pkg, rule: Span) {
        let have = self.pkg_files(pkg);
        let asset = have
            .iter()
            .find(|f| !js_source(f) && !f.ends_with(".json") && !f.starts_with('.'))
            .cloned()
            .unwrap_or_else(|| "logo.svg".into());
        if !have.contains(&asset) {
            pkg.files
                .insert(join(&pkg.dir, &asset), Some(asset_content(&asset)));
        }
        pkg.lines
            .insert(rule.end, format!("    assets = [{}],", quote(&asset)));
    }

    /// The index among `pkg`'s rules of one of `kinds`, which stays its
    /// index while lines are added around and within rules.
    fn pick_rule(&mut self, pkg: &Pkg, kinds: &BTreeSet<String>) -> Option<usize> {
        let found: Vec<usize> = rules(&pkg.lines)
            .iter()
            .enumerate()
            .filter(|(_, (k, _))| kinds.contains(k))
            .map(|(i, _)| i)
            .collect();
        self.rng.pick(&found).copied()
    }

    pub(super) fn js_drop_transpiled(&mut self) -> Option<String> {
        if !self.js_enabled() {
            return None;
        }
        let (_, ts) = self.js_kinds();
        let mut pkg = self.pkg_with(&ts, true)?;
        let rule = rule_at(&pkg, self.pick_rule(&pkg, &ts)?);
        let gone: Vec<String> = self
            .pkg_files(&pkg)
            .into_iter()
            .filter(|f| transpiled(f))
            .collect();
        if gone.is_empty() {
            return None;
        }
        if attr_span(&pkg.lines, rule, "assets").is_none() {
            self.add_assets(&mut pkg, rule);
        }
        for f in &gone {
            let path = join(&pkg.dir, f);
            if self.view.exists(&path) {
                pkg.files.insert(path, None);
            } else {
                pkg.files.remove(&path);
            }
        }
        let left = self.pkg_files(&pkg).into_iter().any(|f| js_source(&f));
        let mut label = "js-drop-transpiled".to_string();
        if !left {
            if self.rng.chance(80) {
                let n = self.n;
                pkg.files.insert(
                    join(&pkg.dir, "index.d.ts"),
                    Some(format!("export declare const d{n}: number;\n")),
                );
            } else {
                label += ":empty";
            }
        }
        self.emit(pkg);
        Some(label)
    }

    pub(super) fn js_keep(&mut self) -> Option<String> {
        if !self.js_enabled() {
            return None;
        }
        let (kinds, _) = self.js_kinds();
        let mut pkg = self.pkg_with(&kinds, false)?;
        let index = self.pick_rule(&pkg, &kinds)?;
        let rule = rule_at(&pkg, index);
        let keep = if self.rng.chance(25) {
            "# keep: fuzz"
        } else {
            "# keep"
        };
        let reason = if keep == "# keep" { "" } else { ":reason" };
        let pos = *self
            .rng
            .pick(&[
                "rule-above",
                "rule-close",
                "rule-open",
                "attr-above",
                "attr-suffix",
                "value-line",
                "list-open",
                "entry",
            ])
            .expect("positions");
        if pos.starts_with("rule-") {
            let at = match pos {
                "rule-above" => {
                    pkg.lines.insert(rule.start, keep.into());
                    None
                }
                "rule-close" => Some(rule.end),
                _ => Some(rule.start),
            };
            if let Some(i) = at {
                suffix(&mut pkg.lines[i], keep)?;
            }
            self.emit(pkg);
            return Some(format!("js-keep:rule:{pos}{reason}"));
        }
        let attr = if self.rng.chance(50) {
            "srcs"
        } else {
            "assets"
        };
        if attr_span(&pkg.lines, rule, attr).is_none() {
            if attr == "srcs" {
                return None;
            }
            self.add_assets(&mut pkg, rule);
        }
        let mut span = attr_span(&pkg.lines, rule_at(&pkg, index), attr)?;
        if pos == "list-open" || pos == "entry" {
            span = explode(&mut pkg.lines, span)?;
        }
        match pos {
            "attr-above" => pkg.lines.insert(span.start, format!("    {keep}")),
            "attr-suffix" => suffix(&mut pkg.lines[span.end], keep)?,
            "value-line" => {
                let first = pkg.lines[span.start].clone();
                let (head, value) = first.split_once(" = ")?;
                pkg.lines[span.start] = format!("{head} =");
                pkg.lines.insert(span.start + 1, format!("        {keep}"));
                pkg.lines.insert(span.start + 2, format!("        {value}"));
            }
            "list-open" => suffix(&mut pkg.lines[span.start], keep)?,
            _ => {
                let entries: Vec<usize> = (span.start + 1..span.end).collect();
                let i = *self.rng.pick(&entries)?;
                suffix(&mut pkg.lines[i], keep)?;
            }
        }
        self.emit(pkg);
        Some(format!("js-keep:{attr}:{pos}{reason}"))
    }

    pub(super) fn js_attr_value(&mut self) -> Option<String> {
        if !self.js_enabled() {
            return None;
        }
        let (kinds, _) = self.js_kinds();
        let mut pkg = self.pkg_with(&kinds, false)?;
        let index = self.pick_rule(&pkg, &kinds)?;
        let attr = if self.rng.chance(50) {
            "srcs"
        } else {
            "assets"
        };
        if attr_span(&pkg.lines, rule_at(&pkg, index), attr).is_none() {
            if attr == "srcs" {
                return None;
            }
            let rule = rule_at(&pkg, index);
            self.add_assets(&mut pkg, rule);
        }
        let rule = rule_at(&pkg, index);
        let span = attr_span(&pkg.lines, rule, attr)?;
        let entries = strings(&pkg.lines[span.start..=span.end]);
        let list = format!(
            "[{}]",
            entries
                .iter()
                .map(|e| quote(e))
                .collect::<Vec<_>>()
                .join(", ")
        );
        let (plain, braces, dotfiles) = if attr == "srcs" {
            ("*.ts", "*.{ts,js}", "[\".*.ts\", \"*.ts\"]")
        } else {
            ("*.svg", "*.{svg,css}", "[\".*.svg\", \"*.svg\"]")
        };
        let plain = if self.rng.chance(30) {
            format!("**/{plain}")
        } else {
            plain.to_string()
        };
        let n = self.n;
        let shape = *self
            .rng
            .pick(&[
                "glob",
                "glob-exclude-var",
                "glob-braces",
                "glob-dotfiles",
                "select",
                "list-glob",
                "list-select",
                "name",
                "parens",
            ])
            .expect("shapes");
        let mut assign = None;
        let value = match shape {
            "glob" => format!("glob([{}])", quote(&plain)),
            "glob-exclude-var" => {
                let name = format!("EXCLUDE{n}");
                let excluded = entries
                    .first()
                    .cloned()
                    .unwrap_or_else(|| "index.ts".into());
                assign = Some(format!("{name} = [{}]", quote(&excluded)));
                format!("glob([{}], exclude = {name})", quote(&plain))
            }
            "glob-braces" => format!("glob([{}])", quote(braces)),
            "glob-dotfiles" => {
                let hidden = if attr == "srcs" {
                    ".hidden.ts"
                } else {
                    ".hidden.svg"
                };
                let path = join(&pkg.dir, hidden);
                if self.pkg_read(&pkg, &path).is_none() {
                    pkg.files.insert(path, Some(asset_content(hidden)));
                }
                format!("glob({dotfiles})")
            }
            "select" => format!("select({{\"//conditions:default\": {list}}})"),
            "list-glob" => format!("{list} + glob([{}])", quote(&plain)),
            "list-select" => format!("{list} + select({{\"//conditions:default\": []}})"),
            "name" => {
                let name = format!("{}{n}", attr.to_uppercase());
                assign = Some(format!("{name} = {list}"));
                name
            }
            _ => format!("({list})"),
        };
        pkg.lines
            .splice(span.start..=span.end, [format!("    {attr} = {value},")]);
        if let Some(assign) = assign {
            let mut at = rule.start;
            while at > 0 && pkg.lines[at - 1].starts_with('#') {
                at -= 1;
            }
            pkg.lines.splice(at..at, [assign, String::new()]);
        }
        self.emit(pkg);
        Some(format!("js-attr-value:{attr}:{shape}"))
    }

    pub(super) fn js_map_kind(&mut self) -> Option<String> {
        if !self.js_enabled() {
            return None;
        }
        let variant = *self
            .rng
            .pick(&[
                "ts",
                "js",
                "both",
                "identity-ts",
                "identity-js",
                "chained",
                "same",
                "alias",
            ])
            .expect("variants");
        let (directives, renames): (Vec<&str>, Vec<(&str, &str, &str)>) = match variant {
            "ts" => (
                vec!["map_kind ts_project fuzz_ts //fuzz:ts.bzl"],
                vec![("ts_project", "fuzz_ts", "//fuzz:ts.bzl")],
            ),
            "js" => (
                vec!["map_kind js_library fuzz_js //fuzz:js.bzl"],
                vec![("js_library", "fuzz_js", "//fuzz:js.bzl")],
            ),
            "both" => (
                vec![
                    "map_kind ts_project fuzz_ts //fuzz:ts.bzl",
                    "map_kind js_library fuzz_js //fuzz:js.bzl",
                ],
                vec![
                    ("ts_project", "fuzz_ts", "//fuzz:ts.bzl"),
                    ("js_library", "fuzz_js", "//fuzz:js.bzl"),
                ],
            ),
            "identity-ts" => (
                vec!["map_kind ts_project ts_project //fuzz:ts.bzl"],
                vec![("ts_project", "ts_project", "//fuzz:ts.bzl")],
            ),
            "identity-js" => (
                vec!["map_kind js_library js_library //fuzz:js.bzl"],
                vec![("js_library", "js_library", "//fuzz:js.bzl")],
            ),
            "chained" => (
                vec![
                    "map_kind ts_project fuzz_ts //fuzz:ts.bzl",
                    "map_kind fuzz_ts fuzz_ts2 //fuzz:ts2.bzl",
                ],
                vec![("ts_project", "fuzz_ts2", "//fuzz:ts2.bzl")],
            ),
            "same" => (
                vec![
                    "map_kind ts_project fuzz_lib //fuzz:lib.bzl",
                    "map_kind js_library fuzz_lib //fuzz:lib.bzl",
                ],
                vec![
                    ("ts_project", "fuzz_lib", "//fuzz:lib.bzl"),
                    ("js_library", "fuzz_lib", "//fuzz:lib.bzl"),
                ],
            ),
            _ => (
                vec!["alias_kind fuzz_wrap ts_project"],
                vec![("ts_project", "fuzz_wrap", "//fuzz:wrap.bzl")],
            ),
        };
        let base_kinds = BTreeSet::from(["ts_project".to_string(), "js_library".to_string()]);
        let mut pkg = if self.rng.chance(50) {
            self.pkg_with(&base_kinds, false)
        } else {
            None
        };
        let rename = pkg.is_some();
        if let Some(pkg) = &mut pkg {
            let mut loads = BTreeSet::new();
            for (_, span) in rules(&pkg.lines) {
                let line = &mut pkg.lines[span.start];
                for (from, to, bzl) in &renames {
                    if let Some(rest) = line.strip_prefix(from)
                        && rest.starts_with('(')
                    {
                        *line = format!("{to}{rest}");
                        loads.insert((*bzl, *to));
                        break;
                    }
                }
            }
            for (bzl, kind) in loads.into_iter().rev() {
                pkg.lines
                    .insert(0, format!("load({}, {})", quote(bzl), quote(kind)));
            }
        }
        let lines: Vec<String> = directives
            .iter()
            .map(|d| format!("# gazelle:{d}"))
            .collect();
        let at_root = pkg.is_none() || self.rng.chance(60);
        let target = if at_root {
            self.view
                .build_file("")
                .unwrap_or_else(|| "BUILD.bazel".into())
        } else {
            pkg.as_ref().expect("a package").build.clone()
        };
        match &mut pkg {
            Some(pkg) if pkg.build == target => {
                pkg.lines.splice(0..0, lines);
            }
            _ => {
                let text = self.view.read(&target).unwrap_or_default();
                let mut out = lines.join("\n");
                out.push('\n');
                if !text.is_empty() {
                    out.push('\n');
                    out += &text;
                }
                self.set(target, Some(out));
            }
        }
        if let Some(pkg) = pkg {
            self.emit(pkg);
        }
        Some(format!(
            "js-map-kind:{variant}{}",
            if rename { ":rename" } else { "" }
        ))
    }

    pub(super) fn js_pin_srcs(&mut self) -> Option<String> {
        if !self.js_enabled() {
            return None;
        }
        let (kinds, _) = self.js_kinds();
        let mut pkg = self.pkg_with(&kinds, true)?;
        let index = self.pick_rule(&pkg, &kinds)?;
        let files = self.pkg_files(&pkg);
        let mode = if self.rng.chance(50) {
            "imported"
        } else {
            "asset-files"
        };
        let asset = if mode == "imported" {
            let asset = *self
                .rng
                .pick(&["logo.svg", "styles.css", "data.json"])
                .expect("assets");
            let sources: Vec<&String> = files.iter().filter(|f| js_source(f)).collect();
            let src = join(&pkg.dir, self.rng.pick(&sources)?);
            let text = self.pkg_read(&pkg, &src)?;
            pkg.files
                .insert(src, Some(format!("import \"./{asset}\";\n{text}")));
            asset.to_string()
        } else {
            pkg.lines.insert(0, "# gazelle:js_asset_files *.svg".into());
            files
                .iter()
                .find(|f| f.ends_with(".svg") && !f.starts_with('.'))
                .cloned()
                .unwrap_or_else(|| "logo.svg".into())
        };
        if !files.contains(&asset) {
            pkg.files
                .insert(join(&pkg.dir, &asset), Some(asset_content(&asset)));
        }
        let span = attr_span(&pkg.lines, rule_at(&pkg, index), "srcs")?;
        if self.rng.chance(50) {
            suffix(&mut pkg.lines[span.end], "# keep")?;
        } else {
            pkg.lines.insert(span.start, "    # keep".into());
        }
        let mut label = format!("js-pin-srcs:{mode}");
        if self.rng.chance(40) {
            let n = self.n;
            let dirs: Vec<String> = self
                .files_of(Lang::Js)
                .iter()
                .map(|f| dir(f).to_string())
                .filter(|d| *d != pkg.dir)
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            let from = match self.rng.pick(&dirs) {
                Some(d) => d.clone(),
                None => self.fresh("", Some(&format!("fuzz_app{n}")), "")?,
            };
            let path = self.fresh(&from, Some(&format!("importer{n}")), ".ts")?;
            let spec = relative(&from, &join(&pkg.dir, &asset), false);
            self.set(
                path,
                Some(format!("import \"{spec}\";\n\nexport const i{n} = 1;\n")),
            );
            label += ":importer";
        }
        self.emit(pkg);
        Some(label)
    }

    pub(super) fn js_import_spec(&mut self) -> Option<String> {
        if !self.js_enabled() {
            return None;
        }
        let n = self.n;
        let npm: Vec<String> = if self.repo.src.npm.is_empty() {
            vec!["jquery".into(), "lodash".into()]
        } else {
            self.repo.src.npm.clone()
        };
        let mode = if self.rng.chance(55) {
            "npm-dir"
        } else {
            "root-name"
        };
        let importers: Vec<String> = self
            .files_of(Lang::Js)
            .into_iter()
            .filter(|f| !dir(f).is_empty() && transpiled(base(f)))
            .collect();
        let importer = match self.rng.pick(&importers) {
            Some(f) if self.rng.chance(70) => f.clone(),
            _ => join(
                &self.fresh("", Some(&format!("fuzz_app{n}")), "")?,
                "main.ts",
            ),
        };
        let depth = dir(&importer).split('/').count();
        let up = "../".repeat(depth);
        let (spec, target, provided) = if mode == "npm-dir" {
            let name = self.rng.pick(&npm)?.clone();
            match self.rng.below(3) {
                0 => (
                    format!("{up}{name}/x"),
                    Some((join(&name, "x.ts"), format!("export const x{n} = 1;\n"))),
                    "provided",
                ),
                1 => (
                    format!("{up}{name}/l10n.json"),
                    Some((join(&name, "l10n.json"), "{}\n".to_string())),
                    "data",
                ),
                _ => (format!("{up}{name}/x"), None, "missing"),
            }
        } else {
            let mut names: Vec<String> = npm.into_iter().filter(|p| !p.contains('/')).collect();
            names.extend(["fs", "path", "events"].map(String::from));
            let name = self.rng.pick(&names)?.clone();
            let file = (self.rng.chance(50))
                .then(|| (format!("{name}.ts"), format!("export const r{n} = 1;\n")));
            let provided = if file.is_some() {
                "provided"
            } else {
                "missing"
            };
            (format!("{up}{name}"), file, provided)
        };
        if let Some((path, text)) = target
            && !self.view.exists(&path)
        {
            if self.view.clashes(dir(&path), base(&path)) {
                return None;
            }
            self.set(path, Some(text));
        }
        let line = if self.rng.chance(50) {
            format!("import \"{spec}\";")
        } else {
            format!("import {{ v{n} }} from \"{spec}\";")
        };
        let old = self.view.read(&importer).unwrap_or_default();
        self.set(importer, Some(format!("{line}\n{old}")));
        Some(format!("js-import-spec:{mode}:{provided}"))
    }

    pub(super) fn js_repo_name(&mut self) -> Option<String> {
        if !self.js_enabled() {
            return None;
        }
        let text = self.view.read("MODULE.bazel")?;
        if text.contains("repo_name") {
            return None;
        }
        let mut lines: Vec<String> = text.lines().map(str::to_string).collect();
        let i = lines.iter().position(|l| l.starts_with("module("))?;
        if lines[i].trim_end() == "module(" {
            lines.insert(i + 1, "    repo_name = \"fuzz_repo\",".into());
        } else {
            lines[i] = lines[i].replacen("module(", "module(repo_name = \"fuzz_repo\", ", 1);
        }
        self.set("MODULE.bazel".into(), Some(lines.join("\n") + "\n"));
        let labels = self.rng.chance(60) && self.repo_name_label().is_some();
        Some(format!(
            "js-repo-name{}",
            if labels { ":labels" } else { "" }
        ))
    }

    /// Writes an entry of a JS rule's `srcs` or `assets` as a label of the
    /// repository name `js-repo-name` gives; `None` when no rule has a plain
    /// path entry.
    fn repo_name_label(&mut self) -> Option<()> {
        let (kinds, _) = self.js_kinds();
        let mut pkg = self.pkg_with(&kinds, false)?;
        let rule = rule_at(&pkg, self.pick_rule(&pkg, &kinds)?);
        let plain = |s: &String| !s.contains([':', '/', '@']);
        let mut spots = Vec::new();
        for attr in ["srcs", "assets"] {
            if let Some(span) = attr_span(&pkg.lines, rule, attr) {
                spots.extend(
                    (span.start..=span.end)
                        .filter(|i| strings(&pkg.lines[*i..=*i]).iter().any(plain)),
                );
            }
        }
        let i = *self.rng.pick(&spots)?;
        let s = strings(&pkg.lines[i..=i]).into_iter().find(plain)?;
        let label = format!("@fuzz_repo//{}:{s}", pkg.dir);
        pkg.lines[i] = pkg.lines[i].replacen(&quote(&s), &quote(&label), 1);
        self.emit(pkg);
        Some(())
    }
}

/// The span of `pkg`'s rule of index `i` among its rules.
fn rule_at(pkg: &Pkg, i: usize) -> Span {
    rules(&pkg.lines)[i].1
}

/// The load statement of a JS rule kind.
fn load_line(kind: &str) -> String {
    let bzl = if kind == "ts_project" {
        "@aspect_rules_ts//ts:defs.bzl"
    } else {
        "@aspect_rules_js//js:defs.bzl"
    };
    format!("load({}, {})", quote(bzl), quote(kind))
}

/// An attribute holding `values`, on one line when it has one, as the
/// generator writes it.
fn list_attr(attr: &str, values: &[String]) -> Vec<String> {
    match values {
        [one] => vec![format!("    {attr} = [{}],", quote(one))],
        _ => {
            let mut sorted = values.to_vec();
            sorted.sort();
            let mut out = vec![format!("    {attr} = [")];
            out.extend(sorted.iter().map(|v| format!("        {},", quote(v))));
            out.push("    ],".into());
            out
        }
    }
}

fn asset_content(name: &str) -> String {
    match name.rsplit_once('.').map(|(_, e)| e) {
        Some("svg") => "<svg/>\n".into(),
        Some("css") => ".a {}\n".into(),
        Some("json") => "{}\n".into(),
        Some("yml") => "a: 1\n".into(),
        _ => "export const h = 1;\n".into(),
    }
}

/// A Starlark string literal of `s`.
fn quote(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

/// Appends a comment to `line`; `None` when it has one.
fn suffix(line: &mut String, comment: &str) -> Option<()> {
    if code(line).len() != line.len() {
        return None;
    }
    line.push_str("  ");
    line.push_str(comment);
    Some(())
}

/// `line` without its comment.
fn code(line: &str) -> &str {
    let mut quote = None;
    let mut escaped = false;
    for (i, c) in line.char_indices() {
        match quote {
            Some(q) => {
                if escaped {
                    escaped = false;
                } else if c == '\\' {
                    escaped = true;
                } else if c == q {
                    quote = None;
                }
            }
            None if c == '"' || c == '\'' => quote = Some(c),
            None if c == '#' => return line[..i].trim_end(),
            None => {}
        }
    }
    line
}

/// How far `line` opens brackets, less how far it closes them, outside
/// strings and comments.
fn depth(line: &str) -> i32 {
    let mut d = 0;
    let mut quote = None;
    let mut escaped = false;
    for c in code(line).chars() {
        match quote {
            Some(q) => {
                if escaped {
                    escaped = false;
                } else if c == '\\' {
                    escaped = true;
                } else if c == q {
                    quote = None;
                }
            }
            None => match c {
                '"' | '\'' => quote = Some(c),
                '(' | '[' | '{' => d += 1,
                ')' | ']' | '}' => d -= 1,
                _ => {}
            },
        }
    }
    d
}

/// The string literals in `lines`, outside comments.
fn strings(lines: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for line in lines {
        let mut cur: Option<String> = None;
        let mut escaped = false;
        for c in code(line).chars() {
            match &mut cur {
                Some(s) => {
                    if escaped {
                        s.push(c);
                        escaped = false;
                    } else if c == '\\' {
                        escaped = true;
                    } else if c == '"' {
                        out.push(cur.take().expect("in a string"));
                    } else {
                        s.push(c);
                    }
                }
                None if c == '"' => cur = Some(String::new()),
                None => {}
            }
        }
    }
    out
}

/// The top-level rule calls of a BUILD file's lines, with their kinds: from
/// a line `kind(` (a comment after it allowed) to the next line that starts
/// with `)`.
fn rules(lines: &[String]) -> Vec<(String, Span)> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let head = code(&lines[i]);
        if is_rule_start(head)
            && let Some(end) = (i + 1..lines.len()).find(|j| lines[*j].starts_with(')'))
        {
            let kind = head.trim_end_matches('(').to_string();
            out.push((kind, Span { start: i, end }));
            i = end;
        }
        i += 1;
    }
    out
}

/// The lines of the rule's attribute `attr`, from `    attr =` to the line
/// that closes its value.
fn attr_span(lines: &[String], rule: Span, attr: &str) -> Option<Span> {
    let head = format!("    {attr} =");
    let start = (rule.start + 1..rule.end).find(|i| {
        lines[*i]
            .strip_prefix(&head)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with(' '))
    })?;
    let mut d = 0;
    for (i, line) in lines.iter().enumerate().take(rule.end).skip(start) {
        d += depth(line);
        let open = code(line).trim_end().ends_with('=') || line.trim_start().starts_with('#');
        if d <= 0 && !open {
            return Some(Span { start, end: i });
        }
    }
    None
}

/// Writes a one-line list attribute (`    x = ["a", "b"],`) one entry per
/// line and returns its new span; `None` when its value is not a plain list.
fn explode(lines: &mut Vec<String>, span: Span) -> Option<Span> {
    if span.start != span.end {
        let opens = code(&lines[span.start]).ends_with('[');
        let closes = code(&lines[span.end]).trim() == "],";
        return (opens && closes && span.end > span.start + 1).then_some(span);
    }
    let line = code(&lines[span.start]).to_string();
    let (head, value) = line.split_once(" = ")?;
    if !(value.starts_with('[') && value.ends_with("],")) {
        return None;
    }
    let entries = strings(std::slice::from_ref(&line));
    if entries.is_empty() {
        return None;
    }
    let mut out = vec![format!("{head} = [")];
    out.extend(entries.iter().map(|e| format!("        {},", quote(e))));
    out.push("    ],".into());
    let end = span.start + out.len() - 1;
    lines.splice(span.start..=span.end, out);
    Some(Span {
        start: span.start,
        end,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(text: &str) -> Vec<String> {
        text.lines().map(str::to_string).collect()
    }

    #[test]
    fn finds_rules_attributes_and_entries() {
        let l = lines(
            "load(\"x\", \"y\")\n\nts_project(  # keep\n    name = \"a\",\n    srcs = [\n        \"a.ts\",  # keep\n        \"b.ts\",\n    ],\n    assets =\n        # keep\n        [\"x.svg\"],\n    deps = [\":c\"],\n)\n",
        );
        let r = rules(&l);
        assert_eq!(r, [("ts_project".to_string(), Span { start: 2, end: 12 })]);
        assert_eq!(
            attr_span(&l, r[0].1, "srcs"),
            Some(Span { start: 4, end: 7 })
        );
        assert_eq!(
            attr_span(&l, r[0].1, "assets"),
            Some(Span { start: 8, end: 10 })
        );
        assert_eq!(
            attr_span(&l, r[0].1, "deps"),
            Some(Span { start: 11, end: 11 })
        );
        assert_eq!(attr_span(&l, r[0].1, "src"), None);
        assert_eq!(strings(&l[4..=7]), ["a.ts", "b.ts"]);
        assert_eq!(code("    \"a#b\",  # keep"), "    \"a#b\",");
        assert_eq!(depth("x = glob([\"(\"]) + ["), 1);
    }

    #[test]
    fn explodes_a_one_line_list() {
        let mut l = lines("x(\n    srcs = [\"a.ts\", \"b.ts\"],\n)\n");
        let span = attr_span(&l, Span { start: 0, end: 2 }, "srcs").unwrap();
        assert_eq!(explode(&mut l, span), Some(Span { start: 1, end: 4 }));
        assert_eq!(
            l.join("\n"),
            "x(\n    srcs = [\n        \"a.ts\",\n        \"b.ts\",\n    ],\n)"
        );
        let mut g = lines("x(\n    srcs = glob([\"*.ts\"]),\n)\n");
        let span = attr_span(&g, Span { start: 0, end: 2 }, "srcs").unwrap();
        assert_eq!(explode(&mut g, span), None);
    }
}
