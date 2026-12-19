//! Clickable paths and URLs for a console shown on a terminal: OSC 8
//! hyperlinks, which take no columns, so a row of curses' progress area keeps
//! its width.
//!
//! [`Linker::link`] links each `http://` or `https://` URL to itself, and
//! each path to a file that exists as its [`LinkFormat`] says (never a
//! directory, which an editor would open as a folder; nothing under
//! `none`): an absolute path as written, a relative one
//! (`src/a.cc:3:4`, `BUILD.bazel`) from the first of the linker's
//! directories it exists under. For Bazel's console those are the
//! workspace the build runs in, which Bazel's own paths are relative to,
//! then the directory the task runs from. A path `relativize_paths` made
//! relative it links itself, as only it knows the file (`BUILD.bazel` from
//! a package directory is that package's), even one that does not exist,
//! in the same style ([`styled_osc8`]): the linker leaves text already
//! linked alone. Text between [`UNLINKED_START`] and [`UNLINKED_END`] (AXL's
//! `ansi.unlinked`, for a path that is a word to type, not a place to open)
//! is never linked, its URLs included, however the pairs nest, and the
//! markers go ([`strip_unlinked`] where no linker runs;
//! [`Linker::link_written_marked`] keeps them, for a copy linked again). A response file's path
//! (`@pkg/x.params`) is linked after its `@`. Only the path is linked, not
//! a `:line:col` after it. A path to nothing (a sandbox gone with its
//! action, a label, prose) or cut short (`src/a.c…`) is left alone. A
//! binary file (a compiled program, or anything not text), a FIFO, socket
//! or device file, or anything under the system's own directories
//! (`/bin/bash` in a genrule's command), is never linked: there is nothing
//! in it to read. A script a repository keeps (`tools/lint.sh`) is linked,
//! as an editor only shows it. The check is when the link is made: a file
//! changed after is not relinked. A URL ends before trailing punctuation, a bracket that closes
//! none of its own, and a `…` that marks it cut.
//!
//! What a file's link opens is a [`LinkFormat`], as ripgrep's
//! `--hyperlink-format` is: an editor's URL scheme
//! (`vscode://file{path}:{line}:{column}`) at the line and column that
//! follow the path (`:12:3`, `(12,3)`, a Starlark traceback's
//! `", line 12, column 3`), or none, which links URLs alone. Never
//! `file://`, which has the system open the file with whatever it picks,
//! and run one it runs ([`LinkFormat::parse`] refuses it). A tool's own
//! `file:` link in the text, however long the record, links its file as
//! the CLI's do, or is taken out, its text kept. [`LinkFormat::auto`] finds
//! the editor. Where a terminal shows no OSC 8 link but opens a URL written
//! out (Terminal.app), each link's URL is written beside it too
//! ([`FileLinks::text`]).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock};

/// How many URLs links have written out beside them (the macOS Terminal's,
/// which shows no OSC 8 link), shared by every clone: one pipeline's
/// [`FileLinks`] count together. A count, not part of what the links are,
/// so equal whatever it holds.
#[derive(Debug, Clone, Default)]
pub struct WrittenCount(Arc<AtomicU64>);

impl WrittenCount {
    /// How many so far.
    pub fn get(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }

    fn add(&self) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}

impl PartialEq for WrittenCount {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl Eq for WrittenCount {}

use regex::bytes::Regex;

use super::ansi;
use super::forward::LineProcessor;

/// A URL, up to the first byte no URL holds unquoted; trailing punctuation
/// is trimmed after ([`url_end`]).
static URL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"https?://[^\s\x00-\x1f\x7f<>"'`]+"#).unwrap());

/// A run of the bytes a path is written with.
static PATH: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[A-Za-z0-9._/~+@-]+").unwrap());

/// Whether a path written as [`PATH`] matches can go on through `b`, for
/// `relativize_paths`, which finds where a path ends and what it is joined
/// to as the linker will (`node_modules/@types/…`).
pub(crate) fn is_path_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b"._/~+@-".contains(&b)
}

/// How long a path found to name nothing is taken to still name nothing:
/// long enough that a busy console does not look one up on every line,
/// short enough that a file made since is linked.
const MISS_FOR: std::time::Duration = std::time::Duration::from_secs(1);

/// How many paths a [`Linker`] remembers resolving, and [`never_linked`] judging,
/// before forgetting them all.
const REMEMBERED: usize = 4096;

/// The longest record linked: a longer one (a command line) is left as it is.
const MAX_RECORD: usize = 8192;

/// Where text that is never linked starts: an APC string, which a terminal
/// that is handed one ignores, though the linker takes it out.
pub const UNLINKED_START: &[u8] = b"\x1b_aspect:unlinked\x1b\\";

/// Where text that is never linked ends ([`UNLINKED_START`]).
pub const UNLINKED_END: &[u8] = b"\x1b_aspect:/unlinked\x1b\\";

/// `record` without [`UNLINKED_START`] and [`UNLINKED_END`], for text no
/// linker sees.
pub fn strip_unlinked(record: &[u8]) -> std::borrow::Cow<'_, [u8]> {
    if !contains(record, b"\x1b_aspect:") {
        return std::borrow::Cow::Borrowed(record);
    }
    std::borrow::Cow::Owned(
        ansi::segments(record)
            .filter(|&(escape, seg)| !(escape && (seg == UNLINKED_START || seg == UNLINKED_END)))
            .flat_map(|(_, seg)| seg.iter().copied())
            .collect(),
    )
}

/// What a link to a file opens: ripgrep's `--hyperlink-format`, an alias or
/// a template over `{path}`, `{line}`, `{column}` and `{host}`, or nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkFormat {
    /// Files are not linked; URLs still are.
    None,
    /// A URL template, `{path}` its file's absolute path, percent-encoded,
    /// `{line}` and `{column}` where in it (1 when not said).
    Template(String),
}

impl LinkFormat {
    /// The names [`LinkFormat::parse`] takes, ripgrep's, each with the
    /// editor's name for a person and the template it stands for.
    pub const ALIASES: &[(&str, &str, &str)] = &[
        ("vscode", "VS Code", "vscode://file{path}:{line}:{column}"),
        (
            "vscode-insiders",
            "VS Code Insiders",
            "vscode-insiders://file{path}:{line}:{column}",
        ),
        ("cursor", "Cursor", "cursor://file{path}:{line}:{column}"),
        (
            "vscodium",
            "VSCodium",
            "vscodium://file{path}:{line}:{column}",
        ),
        ("zed", "Zed", "zed://file{path}:{line}:{column}"),
        (
            "idea",
            "IntelliJ IDEA",
            "idea://open?file={path}&line={line}&column={column}",
        ),
        (
            "macvim",
            "MacVim",
            "mvim://open?url=file://{path}&line={line}&column={column}",
        ),
        (
            "textmate",
            "TextMate",
            "txmt://open?url=file://{path}&line={line}&column={column}",
        ),
    ];

    /// The editor's name for a person an alias of [`LinkFormat::ALIASES`]
    /// stands for; None for another word.
    pub fn editor_name(alias: &str) -> Option<&'static str> {
        Self::ALIASES
            .iter()
            .find(|(name, _, _)| *name == alias)
            .map(|(_, editor, _)| *editor)
    }

    /// `none`, an alias, or a template naming `{path}`. Never a `file://`
    /// one (`file`, kitty's): the system would open the file with whatever
    /// it picks, and run one it runs; a file opens in an editor or not at
    /// all.
    pub fn parse(value: &str) -> Result<LinkFormat, String> {
        if value == "none" {
            return Ok(LinkFormat::None);
        }
        if value == "file" || value == "kitty" || is_file(value.trim_start()) {
            return Err(format!(
                "{value:?} is not a hyperlink format: a file:// link has the system open the file, \
                 which may run it; name an editor ({}), or none",
                Self::ALIASES
                    .iter()
                    .map(|(name, _, _)| *name)
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        if let Some((_, _, template)) = Self::ALIASES.iter().find(|(name, _, _)| *name == value) {
            return Ok(LinkFormat::Template(template.to_string()));
        }
        if value.contains("{path}") && value.contains("://") {
            return Ok(LinkFormat::Template(value.to_string()));
        }
        let names: Vec<&str> = std::iter::once("none")
            .chain(Self::ALIASES.iter().map(|(name, _, _)| *name))
            .collect();
        Err(format!(
            "{value:?} is not a hyperlink format: expected auto, {}, or a URL template naming {{path}}",
            names.join(", ")
        ))
    }

    /// The editors `auto` finds a person's choice of, by the command that
    /// starts each, in the order picked when more than one is installed.
    pub const EDITORS: &[(&str, &str)] = &[
        ("cursor", "cursor"),
        ("code", "vscode"),
        ("code-insiders", "vscode-insiders"),
        ("zed", "zed"),
        ("codium", "vscodium"),
        ("idea", "idea"),
        ("mvim", "macvim"),
        ("mate", "textmate"),
    ];

    /// The format for a terminal that says nothing of its own, the first
    /// of:
    ///
    /// - on a remote machine (SSH, a dev container, Codespaces), none, as
    ///   a local editor cannot open its paths;
    /// - in an editor's integrated terminal, that editor: Cursor, VSCodium,
    ///   VS Code Insiders or VS Code, each setting `TERM_PROGRAM=vscode`
    ///   and told apart by the program its git extension names
    ///   (`VSCODE_GIT_ASKPASS_NODE`); none for any other, a fork not known,
    ///   a remote VS Code server or code-server;
    /// - the editor `$VISUAL`, else `$EDITOR`, starts (`code --wait`), when
    ///   it is one of [`LinkFormat::EDITORS`]; a terminal editor (`vim`)
    ///   cannot be opened by a click;
    /// - the first of [`LinkFormat::EDITORS`] `installed` ([`installed`]);
    /// - none.
    pub fn auto(
        var: impl Fn(&str) -> Option<std::ffi::OsString>,
        installed: impl Fn(&str) -> bool,
    ) -> LinkFormat {
        let has =
            |name: &str, want: &str| var(name).is_some_and(|v| v.to_string_lossy().contains(want));
        let alias = |name: &str| Self::parse(name).expect("an alias");
        if ["SSH_CONNECTION", "REMOTE_CONTAINERS", "CODESPACES"]
            .iter()
            .any(|v| var(v).is_some())
        {
            return LinkFormat::None;
        }
        // The program the editor's git extension gives the shell, its own:
        // the app's bundle on macOS (`Cursor.app/…/Cursor Helper (Plugin)`),
        // its executable on Linux (`/usr/share/codium/codium`).
        let exe = var("VSCODE_GIT_ASKPASS_NODE").map(|v| v.to_string_lossy().into_owned());
        let named = |app: &str, file: &str| {
            exe.as_deref().is_some_and(|p| {
                p.contains(&format!("/{app}.app/"))
                    || std::path::Path::new(p)
                        .file_name()
                        .is_some_and(|f| f == file)
            })
        };
        if has("TERM_PROGRAM", "Cursor")
            || var("CURSOR_TRACE_ID").is_some()
            || named("Cursor", "cursor")
        {
            return alias("cursor");
        }
        if has("TERM_PROGRAM", "vscode") {
            if named("VSCodium", "codium") {
                return alias("vscodium");
            }
            if named("Visual Studio Code - Insiders", "code-insiders")
                || has("TERM_PROGRAM_VERSION", "insider")
            {
                return alias("vscode-insiders");
            }
            // VS Code itself, or one whose git extension names nothing; a
            // fork, a remote server's `node` or code-server's names
            // another program, whose paths a local VS Code may not open.
            return if exe.is_none() || named("Visual Studio Code", "code") {
                alias("vscode")
            } else {
                LinkFormat::None
            };
        }
        let chosen = ["VISUAL", "EDITOR"].iter().find_map(|name| {
            let command = editor_command(&var(name)?.to_string_lossy())?;
            Self::EDITORS
                .iter()
                .find(|(c, _)| *c == command)
                .map(|(_, a)| *a)
        });
        if let Some(name) = chosen {
            return alias(name);
        }
        Self::EDITORS
            .iter()
            .find(|(command, _)| installed(command))
            .map_or(LinkFormat::None, |(_, name)| alias(name))
    }
}

/// The file name of the program a `$VISUAL`/`$EDITOR` value starts, read
/// as a shell would: quotes and backslashes taken off (`"/Applications/Visual
/// Studio Code.app/…/bin/code" --wait`, `Visual\ Studio\ Code.app`), and
/// `env` and `NAME=value` before it passed over (`env FOO=1 code`).
fn editor_command(value: &str) -> Option<String> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut quote = None;
    let mut quoted = false;
    let mut escaped = false;
    for c in value.chars() {
        if escaped {
            word.push(c);
            escaped = false;
            continue;
        }
        match quote {
            Some(q) if c == q => quote = None,
            // A backslash keeps the next character, but in single quotes.
            Some('"') if c == '\\' => escaped = true,
            Some(_) => word.push(c),
            None if c == '\\' => {
                escaped = true;
                quoted = true;
            }
            None if c == '"' || c == '\'' => {
                quote = Some(c);
                quoted = true;
            }
            None if c.is_whitespace() => {
                if quoted || !word.is_empty() {
                    words.push(std::mem::take(&mut word));
                }
                quoted = false;
            }
            None => word.push(c),
        }
    }
    if quoted || !word.is_empty() {
        words.push(word);
    }
    let command = words
        .into_iter()
        .find(|w| w != "env" && !(w.contains('=') && !w.starts_with('/')))?;
    Some(command.rsplit('/').next().unwrap_or(&command).to_string())
}

/// The macOS apps of [`LinkFormat::EDITORS`], by command. The app is what
/// registers the URL scheme a link opens, and an editor's command is often
/// never put on `PATH` (VS Code's and Cursor's are each a palette command
/// away).
const APPS: &[(&str, &[&str])] = &[
    ("cursor", &["Cursor.app"]),
    ("code", &["Visual Studio Code.app"]),
    ("code-insiders", &["Visual Studio Code - Insiders.app"]),
    ("zed", &["Zed.app", "Zed Preview.app"]),
    ("codium", &["VSCodium.app"]),
    (
        "idea",
        &[
            "IntelliJ IDEA.app",
            "IntelliJ IDEA Ultimate.app",
            "IntelliJ IDEA CE.app",
            "IntelliJ IDEA Community Edition.app",
        ],
    ),
    ("mvim", &["MacVim.app"]),
    ("mate", &["TextMate.app"]),
];

/// Whether the editor `command` starts is installed: the command is on
/// `PATH`, or, on macOS, its app is in `/Applications` or `~/Applications`.
pub fn installed(command: &str) -> bool {
    let mut apps = Vec::new();
    if cfg!(target_os = "macos") {
        apps.push(std::path::PathBuf::from("/Applications"));
        apps.extend(
            std::env::var_os("HOME")
                .filter(|h| !h.is_empty())
                .map(|h| std::path::Path::new(&h).join("Applications")),
        );
    }
    installed_in(command, std::env::var_os("PATH").as_deref(), &apps)
}

/// [`installed`] over a given `PATH` and app directories.
fn installed_in(
    command: &str,
    path: Option<&std::ffi::OsStr>,
    apps: &[std::path::PathBuf],
) -> bool {
    use std::os::unix::fs::PermissionsExt;
    let on_path = path.is_some_and(|path| {
        std::env::split_paths(path).any(|dir| {
            std::fs::metadata(dir.join(command))
                .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        })
    });
    on_path
        || APPS
            .iter()
            .find(|(c, _)| *c == command)
            .is_some_and(|(_, names)| {
                apps.iter()
                    .any(|dir| names.iter().any(|name| dir.join(name).is_dir()))
            })
}

/// How links to files are made: on what host, in what [`LinkFormat`], and
/// whether each link's URL is also written beside it (`text`), for a
/// terminal that shows no OSC 8 link but opens a URL written out
/// (Terminal.app, by Cmd+double-click).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileLinks {
    pub host: String,
    pub format: LinkFormat,
    pub text: bool,
    /// How a URL written out, and a URL's own link, are styled as links,
    /// where colour is shown; None leaves them plain.
    pub styled: Option<LinkStyle>,
    /// The URLs written out beside these links ([`FileLinks::counted`]).
    pub written: WrittenCount,
}

/// The escapes that style links, from the theme's roles: the text of a link
/// to a web page in `link`, of a link to a file in `link.file`, and a URL
/// written beside a file's link in `link.quiet` between `muted` brackets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkStyle {
    pub web: String,
    pub file: String,
    pub muted: String,
    pub quiet: String,
}

impl LinkStyle {
    pub fn of(palette: &aspect_theme::Palette) -> LinkStyle {
        LinkStyle {
            web: palette.sgr("link"),
            file: palette.sgr("link.file"),
            muted: palette.sgr("muted"),
            quiet: palette.sgr("link.quiet"),
        }
    }

    /// The style of a link to `url`.
    fn of_url(&self, url: &str) -> &str {
        if is_web(url) { &self.web } else { &self.file }
    }
}

impl FileLinks {
    /// No file links, for a caller that does not choose.
    pub fn none() -> FileLinks {
        FileLinks::new(LinkFormat::None)
    }

    pub fn new(format: LinkFormat) -> FileLinks {
        FileLinks {
            host: hostname(),
            format,
            text: false,
            styled: None,
            written: WrittenCount::default(),
        }
    }

    /// These links with each URL written beside its link too, when `text`.
    pub fn written(mut self, text: bool) -> FileLinks {
        self.text = text;
        self
    }

    /// These links' written URLs styled as `styled` says.
    pub fn styled(mut self, styled: Option<LinkStyle>) -> FileLinks {
        self.styled = styled;
        self
    }

    /// These links counting each URL they write out in `written`, which a
    /// pipeline's links share.
    pub fn counted(mut self, written: WrittenCount) -> FileLinks {
        self.written = written;
        self
    }

    /// A link to `url` showing `shown`, in its style when these links are
    /// styled, then, when written out, ` <url>`; `restore`, the style around
    /// it, is taken up again after each style.
    pub fn link(&self, url: &str, shown: &[u8], restore: &[u8]) -> Vec<u8> {
        let mut out = match self.styled.as_ref().map(|s| s.of_url(url)) {
            Some(style) if !style.is_empty() => {
                let mut text = style.as_bytes().to_vec();
                text.extend_from_slice(shown);
                text.extend_from_slice(b"\x1b[0m");
                text.extend_from_slice(restore);
                osc8(url, &text)
            }
            _ => osc8(url, shown),
        };
        if self.text {
            self.written.add();
            out.extend(written_url(url, self.styled.as_ref(), restore));
        }
        out
    }

    /// `record` with each link to a file's URL written beside it, counted
    /// ([`written_urls`]).
    pub fn write_urls(&self, record: &[u8]) -> Vec<u8> {
        let (out, n) = urls_written(record, self.styled.as_ref());
        (0..n).for_each(|_| self.written.add());
        out
    }

    /// The URL a link to `path` opens in an editor, at `at` (line, column)
    /// when the text says, or None when files are not linked, for a
    /// directory, which an editor would open as a folder, and for a path
    /// never linked ([`never_linked`]).
    pub fn url(&self, path: &Path, at: (Option<u32>, Option<u32>)) -> Option<String> {
        let LinkFormat::Template(template) = &self.format else {
            return None;
        };
        if path.is_dir() || never_linked(path) {
            return None;
        }
        Some(
            template
                .replace("{host}", &self.host)
                .replace("{path}", &encoded_path(path))
                .replace("{line}", &at.0.unwrap_or(1).to_string())
                .replace("{column}", &at.1.unwrap_or(1).to_string()),
        )
    }
}

/// The system's own directories, whose files a console names as commands
/// (`/bin/bash` in a genrule's command line), never to open.
const SYSTEM_DIRS: [&str; 9] = [
    "/bin",
    "/sbin",
    "/usr/bin",
    "/usr/sbin",
    "/usr/libexec",
    "/dev",
    "/proc",
    "/sys",
    "/System",
];

/// How long a path's [`never_linked`] answer holds: a busy console names
/// the same files again and again, and a file changed since is seen soon.
const VERDICT_FOR: std::time::Duration = std::time::Duration::from_secs(1);

static VERDICTS: LazyLock<std::sync::Mutex<HashMap<PathBuf, (bool, std::time::Instant)>>> =
    LazyLock::new(Default::default);

/// Whether `path` is never linked: a binary file ([`binary`], after its
/// symlinks), a FIFO, socket or device file, or anything in or under
/// [`SYSTEM_DIRS`], as written or after its symlinks. Remembered for
/// [`VERDICT_FOR`].
fn never_linked(path: &Path) -> bool {
    if let Ok(verdicts) = VERDICTS.lock()
        && let Some((verdict, at)) = verdicts.get(path)
        && at.elapsed() < VERDICT_FOR
    {
        return *verdict;
    }
    let verdict = looked_up(path);
    if let Ok(mut verdicts) = VERDICTS.lock() {
        if verdicts.len() >= REMEMBERED {
            verdicts.clear();
        }
        verdicts.insert(path.to_path_buf(), (verdict, std::time::Instant::now()));
    }
    verdict
}

fn looked_up(path: &Path) -> bool {
    let in_system = |p: &Path| SYSTEM_DIRS.iter().any(|d| p.starts_with(d));
    let real = std::fs::canonicalize(path).ok();
    let meta = std::fs::metadata(path).ok();
    let file = meta.as_ref().is_some_and(|m| m.is_file());
    let special = meta.as_ref().is_some_and(|m| !m.is_file() && !m.is_dir());
    in_system(path) || real.as_deref().is_some_and(in_system) || special || file && binary(path)
}

/// How much of a file [`binary`] reads.
const SNIFFED: usize = 8192;

/// Whether the file at `path` is not text, as git judges: a NUL in its
/// first [`SNIFFED`] bytes (a compiled program, an archive, an image).
/// An unreadable file is not text to show either, nor one that is no
/// longer a regular file when opened (non-blocking, so a FIFO swapped in
/// never stalls the console).
fn binary(path: &Path) -> bool {
    use std::io::Read as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    let mut head = Vec::with_capacity(SNIFFED);
    let read = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
        .and_then(|f| {
            if !f.metadata()?.is_file() {
                return Err(std::io::ErrorKind::InvalidInput.into());
            }
            f.take(SNIFFED as u64).read_to_end(&mut head)
        });
    match read {
        Ok(_) => head.contains(&0),
        Err(_) => true,
    }
}

/// Where in a file the text after its path, escapes removed, points:
/// `:12:3`, `:12`, `(12,3)`, `(12, 3)`, `(12)`, or a Starlark traceback's
/// `", line 12, column 3`, a number not running on into a word (`:12abc`).
pub fn position(after: &[u8]) -> (Option<u32>, Option<u32>) {
    located(after).map_or((None, None), |(line, column, _)| (line, column))
}

/// [`position`], and how many bytes of `after` say it.
fn located(after: &[u8]) -> Option<(Option<u32>, Option<u32>, usize)> {
    static AT: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"^(?::(\d+)(?::(\d+))?|\((\d+)(?:, ?(\d+))?\)",
            r#"|", line (\d+)(?:, column (\d+))?)"#,
        ))
        .unwrap()
    });
    let c = AT.captures(after)?;
    let end = c.get(0).unwrap().end();
    if after.get(end).is_some_and(u8::is_ascii_alphanumeric) {
        return None;
    }
    let num = |i: usize| {
        c.get(i)
            .and_then(|m| std::str::from_utf8(m.as_bytes()).ok()?.parse().ok())
    };
    Some((
        num(1).or(num(3)).or(num(5)),
        num(2).or(num(4)).or(num(6)),
        end,
    ))
}

/// Links what a console record names; see the module docs.
pub struct Linker {
    /// Where a relative path may be from, in the order tried.
    bases: Vec<PathBuf>,
    /// How files are linked.
    pub(crate) files: FileLinks,
    /// What each path looked up names, by the path as written: the file, or
    /// None for nothing as of when it was looked up.
    resolved: HashMap<Vec<u8>, (Option<PathBuf>, std::time::Instant)>,
}

impl Linker {
    /// A linker resolving a relative path from the first of `bases` it
    /// exists under.
    pub fn new(bases: Vec<PathBuf>) -> Self {
        Self {
            bases,
            files: FileLinks::none(),
            resolved: HashMap::new(),
        }
    }

    /// This linker making its files' links as `files` says.
    pub fn with_files(mut self, files: FileLinks) -> Self {
        self.files = files;
        self
    }

    /// Make files' links in `format` from now on.
    pub fn set_format(&mut self, format: LinkFormat) {
        self.files.format = format;
    }

    /// Style links as `styled` says from now on.
    pub fn set_style(&mut self, styled: Option<LinkStyle>) {
        self.files.styled = styled;
    }

    /// Write each link's URL beside it from now on when `text`
    /// ([`FileLinks::written`]).
    pub fn set_written(&mut self, text: bool) {
        self.files.text = text;
    }

    /// A link this linker made ([`styled_osc8`]). A link the record already
    /// had is never restyled: it is a tool's, as the tool wrote it.
    fn made(&self, url: &str, shown: &[u8], restore: &[u8]) -> Vec<u8> {
        styled_osc8(&self.files, url, shown, restore)
    }

    /// [`Linker::link`], and where its files say so (Terminal.app), each
    /// link's URL written beside it ([`written_urls`]).
    pub fn link_written(&mut self, record: &[u8]) -> Vec<u8> {
        let linked = self.link(record);
        self.urls_beside(linked)
    }

    /// [`Linker::link_written`] with [`UNLINKED_START`] and [`UNLINKED_END`]
    /// kept where they were: for a copy that is linked again later and must
    /// leave the same text unlinked. [`strip_unlinked`] of it is
    /// [`Linker::link_written`]'s.
    pub fn link_written_marked(&mut self, record: &[u8]) -> Vec<u8> {
        let linked = self.link_marked(record, &[], true);
        self.urls_beside(linked)
    }

    /// `linked` with each link's URL written beside it where its files say
    /// so (Terminal.app, [`written_urls`]).
    fn urls_beside(&self, linked: Vec<u8>) -> Vec<u8> {
        if self.files.text {
            self.files.write_urls(&linked)
        } else {
            linked
        }
    }

    /// `record` with each URL and each path to something that exists
    /// linked, but what [`FileLinks::url`] refuses; escape sequences, and
    /// text already linked, kept as they are, but for [`UNLINKED_START`] and
    /// [`UNLINKED_END`], which go, the text between them left unlinked, and
    /// a tool's own `file:` link, which becomes its file's link or none.
    pub fn link(&mut self, record: &[u8]) -> Vec<u8> {
        self.link_with(record, &[])
    }

    /// `shown` linked to the file `path` names ([`Linker::link`]): the URL
    /// of the one link `path` gets, when it starts `path` (an absolute
    /// `path:line:col`, its path linked), in this linker's style, so a
    /// shorter name of a file opens it as its whole path does; None where
    /// `path` gets no such link, and for a relative `path`, which would
    /// name whatever file it reaches from this linker's directories.
    pub fn link_to(&mut self, shown: &[u8], path: &[u8]) -> Option<Vec<u8>> {
        if !path.starts_with(b"/") {
            return None;
        }
        match links_in(&self.link(path)).as_slice() {
            [one] if one.at == 0 => Some(self.made(&one.url, shown, b"")),
            _ => None,
        }
    }

    /// [`Linker::link`], with `known` links put back where they were: each
    /// at its byte offset among `record`'s text (its escapes not counted),
    /// whatever its text would otherwise link to, but a `file:` one,
    /// judged as a tool's own.
    pub fn link_with(&mut self, record: &[u8], known: &[Known]) -> Vec<u8> {
        self.link_marked(record, known, false)
    }

    /// [`Linker::link_with`], [`UNLINKED_START`] and [`UNLINKED_END`] kept
    /// in place with `keep`. The text is unlinked while more of them have
    /// started than ended, so an unlinked span holding another stays
    /// unlinked to its own end.
    fn link_marked(&mut self, record: &[u8], known: &[Known], keep: bool) -> Vec<u8> {
        // Too long, or naming no path, only a tool's own links are judged.
        let linking = record.len() <= MAX_RECORD
            && (!known.is_empty() || contains(record, b"/") || contains(record, b"."));
        if !linking && !contains(record, b"\x1b]") {
            return if keep {
                record.to_vec()
            } else {
                strip_unlinked(record).into_owned()
            };
        }
        // The record's text, escapes removed, where a path's line is read
        // though colour sets it apart (`src/a.ts` `:` `12`).
        let plain = ansi::strip(record);
        let mut out = Vec::with_capacity(record.len());
        let mut inside = false;
        let mut dropped = false;
        let mut unlinked = 0usize;
        let mut at = 0;
        // The last segment written was a lone ESC.
        let mut lone = false;
        for (escape, seg) in ansi::segments(record) {
            if escape && (seg == UNLINKED_START || seg == UNLINKED_END) {
                unlinked = match seg == UNLINKED_START {
                    true => unlinked + 1,
                    false => unlinked.saturating_sub(1),
                };
                if keep {
                    out.extend_from_slice(seg);
                }
                continue;
            }
            if escape {
                if let Some(url) = osc8_url(seg) {
                    let open = std::mem::replace(&mut inside, !url.is_empty());
                    // In a tmux passthrough its ESC is doubled; the one
                    // before it goes with it, and what replaces it is
                    // doubled.
                    let doubled = std::mem::take(&mut lone);
                    let judged = |out: &mut Vec<u8>, seq: &[u8]| {
                        if doubled {
                            out.pop();
                        }
                        for &b in seq {
                            if b == 0x1b && doubled {
                                out.push(b);
                            }
                            out.push(b);
                        }
                    };
                    // A tool's own file link: its file in the editor, or
                    // no link, never one the system opens.
                    if std::mem::take(&mut dropped) && url.is_empty() {
                        judged(&mut out, b"");
                        continue;
                    }
                    if let Some(to) = self.instead_of_file_url(url) {
                        match to {
                            Some(to) => judged(&mut out, format!("\x1b]8;;{to}\x1b\\").as_bytes()),
                            None => {
                                // A link switched to this one ends here.
                                judged(&mut out, if open { b"\x1b]8;;\x1b\\" } else { b"" });
                                inside = false;
                                dropped = true;
                            }
                        }
                        continue;
                    }
                }
                lone = seg == b"\x1b";
                out.extend_from_slice(seg);
                continue;
            }
            lone = false;
            if inside || unlinked > 0 || !linking {
                out.extend_from_slice(seg);
            } else {
                let restore = active_style(&out);
                out.extend(self.text(seg, at, known, &plain, &restore));
            }
            at += seg.len();
        }
        out
    }

    /// What a tool's own `file:` link (`url`) becomes: Some of its file's
    /// link in this linker's editor, or Some(None), no link, where there is
    /// none to make; None for any other URL, kept. The URL is judged as a
    /// terminal reads it: without the control bytes its parser skips inside
    /// an OSC string, or a URL parser removes, and its leading spaces.
    fn instead_of_file_url(&self, url: &[u8]) -> Option<Option<String>> {
        let url: std::borrow::Cow<[u8]> = if url.iter().any(u8::is_ascii_control) {
            std::borrow::Cow::Owned(
                url.iter()
                    .copied()
                    .filter(|b| !b.is_ascii_control())
                    .collect(),
            )
        } else {
            std::borrow::Cow::Borrowed(url)
        };
        let url = url.trim_ascii_start();
        if !url
            .get(..5)
            .is_some_and(|s| s.eq_ignore_ascii_case(b"file:"))
        {
            return None;
        }
        let Ok(url) = std::str::from_utf8(url) else {
            return Some(None);
        };
        let rest = &url[5..];
        let path = rest
            .strip_prefix("//")
            .map_or(rest, |r| r.find('/').map_or("", |i| &r[i..]));
        let path = crate::bes::percent_decode(path.split(['#', '?']).next().unwrap_or_default());
        let path = Path::new(&path);
        Some(
            path.is_absolute()
                .then(|| self.files.url(path, (None, None)))
                .flatten(),
        )
    }

    /// `text`, at byte `base` among its record's text, linked.
    fn text(
        &mut self,
        text: &[u8],
        base: usize,
        known: &[Known],
        plain: &[u8],
        restore: &[u8],
    ) -> Vec<u8> {
        let mut out = Vec::with_capacity(text.len());
        let mut at = 0;
        let mut urls = URL.find_iter(text).peekable();
        while at < text.len() {
            let next_url = urls.peek().map(|m| m.start());
            let stop = next_url.unwrap_or(text.len());
            self.paths(&text[at..stop], base + at, known, plain, restore, &mut out);
            at = stop;
            if let Some(m) = urls.next() {
                let end = m.start() + url_end(m.as_bytes());
                out.extend(self.made(
                    &url_target(&text[m.start()..end]),
                    &text[m.start()..end],
                    restore,
                ));
                // What was trimmed from the URL's end is text again.
                self.paths(
                    &text[end..m.end()],
                    base + end,
                    known,
                    plain,
                    restore,
                    &mut out,
                );
                at = m.end();
            }
        }
        out
    }

    /// `text`, at byte `base` among its record's text and holding no URL,
    /// onto `out` with its paths linked.
    fn paths(
        &mut self,
        text: &[u8],
        base: usize,
        known: &[Known],
        plain: &[u8],
        restore: &[u8],
        out: &mut Vec<u8>,
    ) {
        let mut at = 0;
        for m in PATH.find_iter(text) {
            if m.start() < at {
                continue;
            }
            // A link put back here, or after a response file's `@`.
            let put = [m.start(), m.start() + 1].into_iter().find_map(|start| {
                let k = known.iter().find(|k| k.at == base + start)?;
                text[start..].starts_with(&k.shown).then_some((start, k))
            });
            if let Some((start, k)) = put {
                out.extend_from_slice(&text[at..start]);
                match self.instead_of_file_url(k.url.as_bytes()) {
                    None => out.extend(self.made(&k.url, &k.shown, restore)),
                    Some(Some(to)) => out.extend(self.made(&to, &k.shown, restore)),
                    Some(None) => out.extend_from_slice(&k.shown),
                }
                at = start + k.shown.len();
                continue;
            }
            let (mut start, mut end) = (m.start(), m.end());
            // A sentence's full stop, or `..` after a path, is not part of it.
            while end > start && text[end - 1] == b'.' {
                end -= 1;
            }
            // After a `:` it is a label's target (`//pkg:BUILD`) or a URL's
            // rest, not a path of its own.
            if start > 0 && text[start - 1] == b':' {
                continue;
            }
            // Cut short, it names some other file, if any.
            if text[end..].starts_with(ELLIPSIS) || end == start {
                continue;
            }
            let mut file = self.resolve(&text[start..end]);
            // A response file (`@pkg/x.params`), not a scoped package's
            // directory (`@types/x`) or a label (`@repo//pkg`).
            if file.is_none()
                && text[start] == b'@'
                && !text[start..end].windows(2).any(|w| w == b"//")
            {
                file = self.resolve(&text[start + 1..end]);
                if file.is_some() {
                    start += 1;
                }
            }
            let after = plain.get(base + end..).unwrap_or_default();
            let Some(url) = file.and_then(|f| self.files.url(&f, position(after))) else {
                continue;
            };
            out.extend_from_slice(&text[at..start]);
            out.extend(self.made(&url, &text[start..end], restore));
            at = end;
        }
        out.extend_from_slice(&text[at..]);
    }

    /// The file `path` names, when it could name one and does: it has a `/`
    /// or a `.` past its first byte and a letter, is not a label (`//pkg`),
    /// and exists, as written when absolute, else under one of the bases.
    fn resolve(&mut self, path: &[u8]) -> Option<PathBuf> {
        let shaped = path.len() > 1
            && path[1..].iter().any(|&b| b == b'/' || b == b'.')
            && path.iter().any(u8::is_ascii_alphabetic)
            && !path.starts_with(b"//");
        if !shaped {
            return None;
        }
        if let Some((known, at)) = self.resolved.get(path)
            && (known.is_some() || at.elapsed() < MISS_FOR)
        {
            return known.clone();
        }
        if self.resolved.len() >= REMEMBERED {
            self.resolved.clear();
        }
        use std::os::unix::ffi::OsStrExt;
        let written = Path::new(std::ffi::OsStr::from_bytes(path));
        let found = if written.is_absolute() {
            written.exists().then(|| written.to_path_buf())
        } else {
            self.bases
                .iter()
                .map(|b| b.join(written))
                .find(|p| p.exists())
        };
        self.resolved
            .insert(path.to_vec(), (found.clone(), std::time::Instant::now()));
        found
    }
}

/// The stage that links what Bazel's records name, last before the
/// reports, for a terminal.
pub struct Links {
    pub linker: Linker,
    /// See [`Links::under_pty`].
    pty: bool,
    /// Whether the record going by is a row curses draws.
    drawn: bool,
}

impl Links {
    pub fn new(linker: Linker) -> Self {
        Links {
            linker,
            pty: false,
            drawn: false,
        }
    }

    /// For a PTY capture: a row of Bazel's progress area gets no URL
    /// written beside its links, which would widen a row curses redraws.
    pub fn under_pty(mut self, pty: bool) -> Self {
        self.pty = pty;
        self
    }
}

impl LineProcessor for Links {
    fn see(&mut self, line: &crate::console::line::Line) {
        self.drawn = line.drawn;
    }

    fn process(&mut self, record: &[u8]) -> Option<Vec<u8>> {
        let linked = self.linker.link(record);
        // A row curses redraws keeps its width: no URL is written into it.
        if self.linker.files.text && !(self.pty && self.drawn) {
            return Some(self.linker.files.write_urls(&linked));
        }
        Some(linked)
    }
}

/// `record` with each link to a file's URL written beside it too, after the
/// path and the position said after it, as the text reads with its escapes
/// removed (`src/a.ts` `:9:4` <url>): for a terminal that shows no OSC 8 link
/// but opens a URL written out. A web page's link (`https://…`) shows its URL
/// already, and a tool's own `file:` link is not written out, as the
/// terminal would have the system open it. When `styled`, each written URL
/// is a quiet link ([`written_url`]), the record's own style taken up again
/// after it; the links themselves are as they came.
pub fn written_urls(record: &[u8], styled: Option<&LinkStyle>) -> Vec<u8> {
    urls_written(record, styled).0
}

/// [`written_urls`], and how many URLs it wrote.
fn urls_written(record: &[u8], styled: Option<&LinkStyle>) -> (Vec<u8>, usize) {
    if !contains(record, b"\x1b]") {
        return (record.to_vec(), 0);
    }
    let plain = ansi::strip(record);
    // Where in `record` each byte of `plain` starts.
    let mut starts = Vec::with_capacity(plain.len() + 1);
    let mut ends = Vec::new();
    let mut open: Option<String> = None;
    let mut at = 0;
    for (escape, seg) in ansi::segments(record) {
        if escape {
            if let Some(url) = osc8_url(seg) {
                ends.extend(open.take().map(|url| (starts.len(), url)));
                if !url.is_empty() {
                    open = Some(String::from_utf8_lossy(url).into_owned());
                }
            }
        } else {
            starts.extend(at..at + seg.len());
        }
        at += seg.len();
    }
    ends.extend(open.map(|url| (starts.len(), url)));
    let mut inserts: Vec<(usize, Vec<u8>)> = ends
        .into_iter()
        .filter(|(_, url)| !is_web(url) && !is_file(url))
        .map(|(end, url)| {
            let said = located(&plain[end..]).map_or(0, |(.., len)| len);
            let at = starts.get(end + said).copied().unwrap_or(record.len());
            (at, written_url(&url, styled, &active_style(&record[..at])))
        })
        .collect();
    let written = inserts.len();
    inserts.sort_by_key(|(at, _)| *at);
    if inserts.is_empty() {
        return (record.to_vec(), 0);
    }
    let mut out = Vec::with_capacity(record.len() + inserts.len() * 64);
    let mut from = 0;
    for (at, bytes) in inserts {
        out.extend_from_slice(&record[from..at]);
        out.extend_from_slice(&bytes);
        from = at;
    }
    out.extend_from_slice(&record[from..]);
    (out, written)
}

fn is_web(url: &str) -> bool {
    url.starts_with("http://") || url.starts_with("https://")
}

fn is_file(url: &str) -> bool {
    url.get(..5)
        .is_some_and(|s| s.eq_ignore_ascii_case("file:"))
}

/// ` <url>`, a URL written beside its link; when `styled`, the brackets in
/// `muted` and the URL in `link.quiet`, then `restore` to take up the style
/// around it again.
fn written_url(url: &str, styled: Option<&LinkStyle>, restore: &[u8]) -> Vec<u8> {
    let Some(LinkStyle { muted, quiet, .. }) = styled else {
        return format!(" <{url}>").into_bytes();
    };
    let mut out = format!(" {muted}<\x1b[0m{quiet}{url}\x1b[0m{muted}>\x1b[0m").into_bytes();
    out.extend_from_slice(restore);
    out
}

/// The SGR sequences that set the style `text` ends in: those since the
/// last that resets it all, which said again after a reset set it again.
pub(crate) fn active_style(text: &[u8]) -> Vec<u8> {
    let mut style = Vec::new();
    for (escape, seg) in ansi::segments(text) {
        let Some(params) = seg
            .strip_prefix(b"\x1b[")
            .and_then(|p| p.strip_suffix(b"m"))
            .filter(|_| escape)
        else {
            continue;
        };
        if params.is_empty() || params == b"0" {
            style.clear();
            continue;
        }
        if params.starts_with(b"0;") {
            style.clear();
        }
        style.extend_from_slice(seg);
    }
    style
}

/// The URL an OSC 8 sequence links to, empty for the one that ends a link,
/// or None for another escape. Its number is read as a terminal reads it:
/// without leading zeros or the control bytes its parser skips (`ESC ]08;`).
fn osc8_url(seq: &[u8]) -> Option<&[u8]> {
    let body = seq.strip_prefix(b"\x1b]")?;
    let semi = body.iter().position(|&b| b == b';')?;
    let mut code = body[..semi].iter().filter(|b| !b.is_ascii_control());
    if !code
        .by_ref()
        .find(|&&b| b != b'0')
        .is_some_and(|&b| b == b'8')
        || code.next().is_some()
    {
        return None;
    }
    let rest = &body[semi + 1..];
    let uri = &rest[rest.iter().position(|&b| b == b';')? + 1..];
    let end = uri
        .iter()
        .position(|&b| b == 0x07 || b == 0x1b)
        .unwrap_or(uri.len());
    Some(&uri[..end])
}

/// A link in a record: its URL and the text it shows, at a byte offset
/// among the record's text (escapes not counted).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Known {
    pub at: usize,
    pub shown: Vec<u8>,
    pub url: String,
}

/// Each link in `record`, for a stage that quotes its text without its
/// escapes and links it again where it was.
pub fn links_in(record: &[u8]) -> Vec<Known> {
    let mut found = Vec::new();
    let mut open: Option<Known> = None;
    let mut at = 0;
    for (escape, seg) in ansi::segments(record) {
        if escape {
            if let Some(url) = osc8_url(seg) {
                found.extend(open.take().filter(|k| !k.shown.is_empty()));
                if !url.is_empty() {
                    open = Some(Known {
                        at,
                        shown: Vec::new(),
                        url: String::from_utf8_lossy(url).into_owned(),
                    });
                }
            }
            continue;
        }
        if let Some(k) = &mut open {
            k.shown.extend_from_slice(seg);
        }
        at += seg.len();
    }
    found.extend(open.filter(|k| !k.shown.is_empty()));
    found
}

/// Where a URL found by [`URL`] ends: at a `…` that marks it cut, then
/// before trailing punctuation and before a `)`, `]` or `}` that closes none
/// of its own.
fn url_end(url: &[u8]) -> usize {
    let mut end = url
        .windows(ELLIPSIS.len())
        .position(|w| w == ELLIPSIS)
        .unwrap_or(url.len());
    loop {
        match url[..end].last() {
            Some(b'.' | b',' | b';' | b':' | b'!' | b'?') => end -= 1,
            Some(&close @ (b')' | b']' | b'}')) => {
                let open = match close {
                    b')' => b'(',
                    b']' => b'[',
                    _ => b'{',
                };
                let opened = url[..end].iter().filter(|&&b| b == open).count();
                let closed = url[..end].iter().filter(|&&b| b == close).count();
                if closed > opened {
                    end -= 1;
                } else {
                    return end;
                }
            }
            _ => return end,
        }
    }
}

/// `…`, which a quoted line ends with when it was cut.
const ELLIPSIS: &[u8] = "…".as_bytes();

/// A URL as an OSC 8 target, which takes printable ASCII only: any other
/// byte percent-encoded.
fn url_target(url: &[u8]) -> String {
    let mut out = String::with_capacity(url.len());
    for &b in url {
        if (0x21..0x7f).contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

/// A link the CLI makes, to `url` showing `shown`: its text in the link's
/// style when `files` are styled (`link` for a web page, `link.file` for a
/// file), then `restore`, the style of the text around it.
pub fn styled_osc8(files: &FileLinks, url: &str, shown: &[u8], restore: &[u8]) -> Vec<u8> {
    match files.styled.as_ref().map(|s| s.of_url(url)) {
        Some(style) if !style.is_empty() => {
            let mut text = style.as_bytes().to_vec();
            text.extend_from_slice(shown);
            text.extend_from_slice(b"\x1b[0m");
            text.extend_from_slice(restore);
            osc8(url, &text)
        }
        _ => osc8(url, shown),
    }
}

/// `shown` as an OSC 8 hyperlink to `url`.
pub fn osc8(url: &str, shown: &[u8]) -> Vec<u8> {
    let mut out = format!("\x1b]8;;{url}\x1b\\").into_bytes();
    out.extend_from_slice(shown);
    out.extend_from_slice(b"\x1b]8;;\x1b\\");
    out
}

/// `path`, percent-encoded for a URL.
fn encoded_path(path: &Path) -> String {
    use std::os::unix::ffi::OsStrExt;
    let mut url = String::new();
    for &b in path.as_os_str().as_bytes() {
        if b.is_ascii_alphanumeric() || b"/-._~".contains(&b) {
            url.push(b as char);
        } else {
            url.push_str(&format!("%{b:02X}"));
        }
    }
    url
}

/// `path` as an OSC 8 hyperlink to it as `files` says, its text the path
/// itself; just the path when files are not linked or this one never is
/// ([`FileLinks::url`]). `restore` is the style
/// of the text around it, taken up again after a styled written URL.
pub fn file_link(files: &FileLinks, path: &Path, restore: &str) -> String {
    let shown = path.display().to_string();
    match files.url(path, (None, None)) {
        Some(url) => String::from_utf8(files.link(&url, shown.as_bytes(), restore.as_bytes()))
            .unwrap_or(shown),
        None => shown,
    }
}

pub(crate) fn hostname() -> String {
    let mut buf = [0u8; 256];
    // SAFETY: `buf` is valid for its length; gethostname NUL-terminates what
    // fits, and a failure leaves the name empty, a link to the local host.
    let ok = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) } == 0;
    let end = buf.iter().position(|&c| c == 0).unwrap_or(0);
    if ok {
        String::from_utf8_lossy(&buf[..end]).into_owned()
    } else {
        String::new()
    }
}

#[cfg(test)]
mod tests {

    /// Every editor `auto` may pick is an alias with a name for a person.
    #[test]
    fn every_editor_has_a_name() {
        for (_, alias) in LinkFormat::EDITORS {
            assert!(LinkFormat::editor_name(alias).is_some(), "{alias}");
        }
        assert_eq!(LinkFormat::editor_name("cursor"), Some("Cursor"));
        assert_eq!(LinkFormat::editor_name("file"), None);
    }
    use super::*;

    fn linker() -> (tempfile::TempDir, Linker) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src/a.cc"), "").unwrap();
        std::fs::write(dir.path().join("BUILD.bazel"), "").unwrap();
        let mut l = Linker::new(vec![dir.path().to_path_buf()])
            .with_files(FileLinks::new(LinkFormat::parse(EDIT).unwrap()));
        l.files.host = String::new();
        (dir, l)
    }

    /// An editor's format with no line, so a test's expected link is the
    /// path alone.
    const EDIT: &str = "edit://{path}";

    fn link(l: &mut Linker, s: &str) -> String {
        String::from_utf8(l.link(s.as_bytes())).unwrap()
    }

    fn file(dir: &Path, rel: &str, shown: &str) -> String {
        format!(
            "\x1b]8;;edit://{}/{rel}\x1b\\{shown}\x1b]8;;\x1b\\",
            dir.display()
        )
    }

    #[test]
    fn a_shorter_name_links_where_its_whole_path_does() {
        let (dir, mut l) = linker();
        let target = format!("{}/src/a.cc:3:4", dir.path().display());
        let linked = l.link_to(b"external/r/src/a.cc:3:4", target.as_bytes());
        assert_eq!(
            linked.map(|b| String::from_utf8(b).unwrap()),
            Some(format!(
                "\x1b]8;;edit://{}/src/a.cc\x1b\\external/r/src/a.cc:3:4\x1b]8;;\x1b\\",
                dir.path().display()
            )),
            "the whole text, to the whole path's URL"
        );
        let gone = format!("{}/src/gone.cc:3:4", dir.path().display());
        assert_eq!(
            l.link_to(b"src/gone.cc:3:4", gone.as_bytes()),
            None,
            "nothing to open"
        );
        assert_eq!(
            l.link_to(b"external/r/src/a.cc:3:4", b"src/a.cc:3:4"),
            None,
            "a relative path, though it reaches a file from the linker's directory"
        );
        l.set_format(LinkFormat::None);
        assert_eq!(
            l.link_to(b"src/a.cc:3:4", target.as_bytes()),
            None,
            "files not linked"
        );
    }

    #[test]
    fn a_path_that_exists_links_to_its_file_without_its_line() {
        let (dir, mut l) = linker();
        assert_eq!(
            link(&mut l, "ERROR: src/a.cc:3:4: expected ';'"),
            format!(
                "ERROR: {}:3:4: expected ';'",
                file(dir.path(), "src/a.cc", "src/a.cc")
            )
        );
        assert_eq!(
            link(&mut l, "DEBUG: BUILD.bazel:6:6: noisy."),
            format!(
                "DEBUG: {}:6:6: noisy.",
                file(dir.path(), "BUILD.bazel", "BUILD.bazel")
            )
        );
        let abs = format!("{}/src/a.cc", dir.path().display());
        assert_eq!(
            link(&mut l, &format!("see {abs}.")),
            format!("see {}.", file(dir.path(), "src/a.cc", &abs))
        );
    }

    /// A binary file, a symlink to one, a FIFO and anything under the
    /// system's own directories are never linked; a repository's script is.
    #[test]
    fn a_binary_or_a_system_path_is_never_linked() {
        use std::os::unix::fs::PermissionsExt;
        let (dir, mut l) = linker();
        let script = dir.path().join("src/run.sh");
        std::fs::write(&script, "#!/bin/sh\necho hi\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let program = dir.path().join("src/prog");
        std::fs::write(&program, b"\x7fELF\x02\x01\x01\0\0\0").unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::os::unix::fs::symlink(&program, dir.path().join("src/run")).unwrap();
        let cmd = "ERROR: x: /bin/bash -c 'src/run.sh; src/prog; src/run; src/a.cc'";
        assert_eq!(
            link(&mut l, cmd),
            format!(
                "ERROR: x: /bin/bash -c '{}; src/prog; src/run; {}'",
                file(dir.path(), "src/run.sh", "src/run.sh"),
                file(dir.path(), "src/a.cc", "src/a.cc")
            )
        );
        for path in ["/bin/bash", "/usr/bin/env", "/bin", "/dev/null"] {
            assert!(super::never_linked(Path::new(path)), "{path}");
        }
        assert!(super::never_linked(&program));
        let fifo = dir.path().join("src/pipe");
        nix::unistd::mkfifo(&fifo, nix::sys::stat::Mode::S_IRWXU).unwrap();
        assert!(
            super::never_linked(&fifo),
            "a FIFO, and its check never blocks"
        );
        assert!(!super::never_linked(&script));
        assert!(!super::never_linked(&dir.path().join("src/a.cc")));
    }

    #[test]
    fn unlinked_text_is_never_linked_and_its_markers_go() {
        let (_dir, mut l) = linker();
        let mark = |s: &str| {
            let mut v = super::UNLINKED_START.to_vec();
            v.extend_from_slice(s.as_bytes());
            v.extend_from_slice(super::UNLINKED_END);
            String::from_utf8(v).unwrap()
        };
        let record = format!(
            "edit {} or src/a.cc, see https://x.test/a",
            mark("src/a.cc https://x.test/b")
        );
        let out = String::from_utf8(l.link(record.as_bytes())).unwrap();
        assert!(
            out.starts_with("edit src/a.cc https://x.test/b or "),
            "{out:?}"
        );
        assert_eq!(out.matches("\x1b]8;;edit://").count(), 1, "{out:?}");
        assert!(out.contains("\x1b]8;;https://x.test/a"), "{out:?}");
        assert!(!out.contains("\x1b]8;;https://x.test/b"), "{out:?}");
        assert!(!out.contains("aspect:"), "the markers go: {out:?}");
        assert_eq!(
            String::from_utf8(l.link(mark("none").as_bytes())).unwrap(),
            "none"
        );
        assert_eq!(&*super::strip_unlinked(mark("a.b").as_bytes()), b"a.b");
    }

    /// An unlinked span inside another ends where its own end marker is,
    /// not the inner one's: `b` after the inner span stays unlinked.
    #[test]
    fn nested_unlinked_text_stays_unlinked_to_the_outer_end() {
        let (_dir, mut l) = linker();
        let mark = |s: &str| {
            let mut v = super::UNLINKED_START.to_vec();
            v.extend_from_slice(s.as_bytes());
            v.extend_from_slice(super::UNLINKED_END);
            String::from_utf8(v).unwrap()
        };
        let record = mark(&format!("{} then src/a.cc", mark("src/a.cc"))) + " and src/a.cc";
        let out = String::from_utf8(l.link(record.as_bytes())).unwrap();
        assert!(out.starts_with("src/a.cc then src/a.cc and "), "{out:?}");
        assert_eq!(out.matches("\x1b]8;;edit://").count(), 1, "{out:?}");
        let mut stray = super::UNLINKED_END.to_vec();
        stray.extend_from_slice(b" src/a.cc");
        let out = String::from_utf8(l.link(&stray)).unwrap();
        assert_eq!(
            out.matches("\x1b]8;;edit://").count(),
            1,
            "a stray end leaves the text after it linked: {out:?}"
        );
    }

    /// The marked link keeps the markers where they were, and is the plain
    /// one once they are stripped, URLs written beside it or not.
    #[test]
    fn a_marked_link_keeps_the_markers_and_strips_to_the_plain_one() {
        let (_dir, mut l) = linker();
        let mut record = b"src/a.cc ".to_vec();
        record.extend_from_slice(super::UNLINKED_START);
        record.extend_from_slice(b"src/a.cc");
        record.extend_from_slice(super::UNLINKED_END);
        let marked = l.link_written_marked(&record);
        let plain = l.link_written(&record);
        assert_eq!(super::strip_unlinked(&marked).into_owned(), plain);
        let text = String::from_utf8(marked).unwrap();
        let start = text.find("aspect:unlinked").expect("start kept");
        assert!(text[..start].contains("\x1b]8;;edit://"), "{text:?}");
        assert!(!text[start..].contains("\x1b]8;;edit://"), "{text:?}");
        assert!(text.contains("aspect:/unlinked"), "end kept: {text:?}");
        // With URLs written beside links (Terminal.app) too.
        l.files.text = true;
        let marked = l.link_written_marked(&record);
        assert_eq!(
            super::strip_unlinked(&marked).into_owned(),
            l.link_written(&record)
        );
        assert_eq!(String::from_utf8(marked).unwrap().matches("<").count(), 1);
    }

    /// A tool's own `file:` link opens its file in the editor, or is no
    /// link at all: never one the system opens.
    #[test]
    fn a_tools_file_link_opens_in_the_editor_or_not_at_all() {
        let (dir, mut l) = linker();
        let a = format!("file://{}/src/a.cc", dir.path().display());
        let record = format!(
            "see \x1b]8;;{a}\x1b\\a.cc\x1b]8;;\x1b\\ and \x1b]8;;FILE:///bin/ls\x1b\\ls\x1b]8;;\x1b\\ now"
        );
        let out = link(&mut l, &record);
        assert_eq!(
            out,
            format!("see {} and ls now", file(dir.path(), "src/a.cc", "a.cc")),
            "{out:?}"
        );
        l.set_format(LinkFormat::None);
        assert_eq!(link(&mut l, &record), "see a.cc and ls now");
        let known = [Known {
            at: 4,
            shown: b"src/a.cc".to_vec(),
            url: "file:///bin/ls".into(),
        }];
        assert_eq!(
            String::from_utf8(l.link_with(b"see src/a.cc", &known)).unwrap(),
            "see src/a.cc",
            "a link put back is judged too"
        );
        assert!(LinkFormat::parse(" file://{path}").is_err());
    }

    /// A tool's own `file:` link in a tmux passthrough, its ESCs doubled,
    /// is judged with the ESC doubling it, so the passthrough still ends at
    /// its ST and a link put in its place has its ESCs doubled too.
    #[test]
    fn a_tools_file_link_in_a_tmux_passthrough_keeps_it_whole() {
        let (dir, mut l) = linker();
        let pass = |s: &str| format!("\x1bPtmux;\x1b\x1b{s}\x07\x1b\\");
        let dropped = format!("x {}ls{} y", pass("]8;;file:///bin/ls"), pass("]8;;"));
        assert_eq!(
            link(&mut l, &dropped),
            "x \x1bPtmux;\x1b\\ls\x1bPtmux;\x1b\\ y"
        );
        let a = format!("file://{}/src/a.cc", dir.path().display());
        let kept = format!("x {}a.cc{} y", pass(&format!("]8;;{a}")), pass("]8;;"));
        assert_eq!(
            link(&mut l, &kept),
            format!(
                "x \x1bPtmux;\x1b\x1b]8;;edit://{}/src/a.cc\x1b\x1b\\\x1b\\a.cc{} y",
                dir.path().display(),
                pass("]8;;")
            )
        );
    }

    /// A link dropped, then another opened before its end, keeps that
    /// one's end; one switched to a dropped link ends there; and a record
    /// too long to link, or naming no path, still has its own `file:` links
    /// judged, one whose URL is not UTF-8, is one only once control bytes
    /// and leading spaces are skipped, follows an OSC that its ESC ends, or
    /// opens with a number a terminal reads as 8, dropped.
    #[test]
    fn a_tools_file_link_dropped_keeps_the_next_links_end() {
        let (dir, mut l) = linker();
        let a = format!("file://{}/src/a.cc", dir.path().display());
        for next in ["https://x.test/", a.as_str()] {
            let out = link(
                &mut l,
                &format!("x \x1b]8;;file:///bin/ls\x1b\\ls\x1b]8;;{next}\x1b\\N\x1b]8;;\x1b\\ y"),
            );
            assert!(out.ends_with("N\x1b]8;;\x1b\\ y"), "{out:?}");
        }
        assert_eq!(
            link(
                &mut l,
                "x \x1b]8;;https://x.test/\x1b\\X\x1b]8;;file:///bin/ls\x1b\\ls\x1b]8;;\x1b\\ y"
            ),
            "x \x1b]8;;https://x.test/\x1b\\X\x1b]8;;\x1b\\ls y"
        );
        let long = format!(
            "{} \x1b]8;;{a}\x1b\\A\x1b]8;;\x1b\\",
            "z".repeat(MAX_RECORD)
        );
        assert_eq!(
            link(&mut l, &long),
            format!(
                "{} \x1b]8;;edit://{}/src/a.cc\x1b\\A\x1b]8;;\x1b\\",
                "z".repeat(MAX_RECORD),
                dir.path().display()
            )
        );
        assert_eq!(
            link(&mut l, "x \x1b]8;;file:x\x1b\\x\x1b]8;;\x1b\\ y"),
            "x x y"
        );
        assert_eq!(
            l.link(b"x \x1b]8;;file:///bin/ls#\xff\x1b\\ls\x1b]8;;\x1b\\ y"),
            b"x ls y"
        );
        assert_eq!(
            link(&mut l, "x \x1b]8;; file:///bin/ls\x1b\\ls\x1b]8;;\x1b\\ y"),
            "x ls y",
            "a file: URL after spaces is a file link too"
        );
        for url in [
            "\x01file:///bin/ls",
            "\tfi\x00le:///bin/ls",
            "\x0bfile:///bin/ls",
        ] {
            assert_eq!(
                link(&mut l, &format!("x \x1b]8;;{url}\x1b\\ls\x1b]8;;\x1b\\ y")),
                "x ls y",
                "{url:?}: a terminal skips the control bytes"
            );
        }
        assert_eq!(
            link(
                &mut l,
                "x \x1b]8;;\x1b]8;;file:///bin/ls\x1b\\ls\x1b]8;;\x1b\\ y"
            ),
            "x \x1b]8;;ls y",
            "an OSC ended by the next one's ESC is its own"
        );
        let tmux = link(
            &mut l,
            "x \x1bPtmux;\x1b\x1b]8;;file:///bin/ls\x07\x1b\\ls y",
        );
        assert!(!tmux.contains("file:"), "tmux passes it on: {tmux:?}");
        for open in ["\x1b]08;;", "\x1b]\x008;;", "\x1b]8\x01;;"] {
            assert_eq!(
                link(
                    &mut l,
                    &format!("x {open}file:///bin/ls\x1b\\ls\x1b]8;;\x1b\\ y")
                ),
                "x ls y",
                "{open:?}: a terminal reads OSC 8"
            );
        }
        let title = "x \x1b]0;8;file:///bin/ls\x07 y";
        assert_eq!(link(&mut l, title), title, "a title is no link");
    }

    #[test]
    fn what_names_nothing_is_left_alone() {
        let (_dir, mut l) = linker();
        for s in [
            "ERROR: src/gone.cc:1: missing",
            "//src:a.cc and @repo//pkg:t and //:BUILD.bazel",
            "version 1.2.3, e.g. this",
            "/tmp/_bazel_u/h/sandbox/linux-sandbox/7/execroot/_main/src/a.cc",
            "no paths here",
        ] {
            assert_eq!(link(&mut l, s), s);
        }
    }

    #[test]
    fn a_url_links_to_itself_without_trailing_punctuation() {
        let (_dir, mut l) = linker();
        let u = |s: &str| format!("\x1b]8;;{s}\x1b\\{s}\x1b]8;;\x1b\\");
        assert_eq!(
            link(
                &mut l,
                "INFO: Streaming build results to: https://app.aspect.build/inv/1a2b"
            ),
            format!(
                "INFO: Streaming build results to: {}",
                u("https://app.aspect.build/inv/1a2b")
            )
        );
        assert_eq!(
            link(&mut l, "(see http://x.test/a_(b).) next"),
            format!("(see {}.) next", u("http://x.test/a_(b)"))
        );
        assert_eq!(
            link(&mut l, "at https://x.test/src/a.cc, then"),
            format!("at {}, then", u("https://x.test/src/a.cc"))
        );
    }

    #[test]
    fn colour_and_existing_links_are_kept() {
        let (dir, mut l) = linker();
        assert_eq!(
            link(&mut l, "\x1b[31mERROR: \x1b[0msrc/a.cc:1: bad"),
            format!(
                "\x1b[31mERROR: \x1b[0m{}:1: bad",
                file(dir.path(), "src/a.cc", "src/a.cc")
            )
        );
        let linked = "\x1b]8;;vscode://file/x:1:1\x1b\\src/a.cc\x1b]8;;\x1b\\";
        assert_eq!(
            link(&mut l, &format!("{linked} https://x.test")),
            format!("{linked} \x1b]8;;https://x.test\x1b\\https://x.test\x1b]8;;\x1b\\"),
            "text already linked is left alone, the rest linked"
        );
    }

    #[test]
    fn a_link_takes_no_columns() {
        let (_dir, mut l) = linker();
        let row = "    Compiling src/a.cc; 3s local, see https://x.test";
        assert_eq!(
            ansi::width(&l.link(row.as_bytes())),
            ansi::width(row.as_bytes())
        );
    }

    #[test]
    fn a_url_ends_at_an_unmatched_bracket_or_a_cut() {
        let (_dir, mut l) = linker();
        let u = |s: &str| format!("\x1b]8;;{s}\x1b\\{s}\x1b]8;;\x1b\\");
        assert_eq!(
            link(
                &mut l,
                "Error downloading [https://a.test/x.tar.gz, https://b.test/x.tar.gz] to y"
            ),
            format!(
                "Error downloading [{}, {}] to y",
                u("https://a.test/x.tar.gz"),
                u("https://b.test/x.tar.gz")
            )
        );
        assert_eq!(
            link(&mut l, "see https://a.test/w[1]"),
            format!("see {}", u("https://a.test/w[1]"))
        );
        assert_eq!(
            link(&mut l, "{https://a.test/x}"),
            format!("{{{}}}", u("https://a.test/x"))
        );
        assert_eq!(
            link(&mut l, "see https://a.test/inv/1a2…"),
            format!("see {}…", u("https://a.test/inv/1a2"))
        );
    }

    #[test]
    fn a_urls_target_is_printable_ascii() {
        let (_dir, mut l) = linker();
        assert_eq!(
            link(&mut l, "https://a.test/café"),
            "\x1b]8;;https://a.test/caf%C3%A9\x1b\\https://a.test/café\x1b]8;;\x1b\\"
        );
    }

    #[test]
    fn a_relative_path_resolves_from_the_first_base_it_is_under() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("src")).unwrap();
        std::fs::create_dir_all(root.path().join("pkg/src")).unwrap();
        std::fs::write(root.path().join("src/a.ts"), "").unwrap();
        std::fs::write(root.path().join("pkg/src/a.ts"), "").unwrap();
        std::fs::write(root.path().join("pkg/only.ts"), "").unwrap();
        let mut l = Linker::new(vec![root.path().to_path_buf(), root.path().join("pkg")])
            .with_files(FileLinks::new(LinkFormat::parse(EDIT).unwrap()));
        l.files.host = String::new();
        assert_eq!(
            link(&mut l, "src/a.ts:3"),
            format!("{}:3", file(root.path(), "src/a.ts", "src/a.ts")),
            "the workspace's, as Bazel writes it"
        );
        assert_eq!(
            link(&mut l, "only.ts:1"),
            format!("{}:1", file(root.path(), "pkg/only.ts", "only.ts")),
            "else the directory paths are relative to"
        );
    }

    #[test]
    fn a_path_made_after_it_was_named_is_linked() {
        let (dir, mut l) = linker();
        assert_eq!(link(&mut l, "made.txt here"), "made.txt here");
        std::fs::write(dir.path().join("made.txt"), "").unwrap();
        l.resolved.get_mut(b"made.txt".as_slice()).unwrap().1 -= MISS_FOR;
        assert_eq!(
            link(&mut l, "made.txt here"),
            format!("{} here", file(dir.path(), "made.txt", "made.txt"))
        );
    }

    /// A workspace of `files` under a temp dir, and what Bazel's console
    /// passes through: `stages` of `relativize_paths` (root, cwd), each
    /// linking with the workspace `build` (else the temp dir) as the build's,
    /// then the link stage with `bases`.
    fn console(
        files: &[&str],
        stages: &[(&str, Option<&str>)],
        build: Option<&str>,
    ) -> (tempfile::TempDir, impl FnMut(&str) -> String) {
        use crate::console::filters::{LinkTo, RelativizePaths};
        use crate::console::forward::LineProcessor as _;
        let dir = tempfile::tempdir().unwrap();
        for f in files {
            let at = dir.path().join(f);
            std::fs::create_dir_all(at.parent().unwrap()).unwrap();
            std::fs::write(at, "").unwrap();
        }
        let top = dir.path().display().to_string();
        let ws = build.map_or(dir.path().to_path_buf(), |b| dir.path().join(b));
        let mut rels: Vec<RelativizePaths> = stages
            .iter()
            .map(|(root, cwd)| {
                RelativizePaths::new(
                    Some(root.replace("$T", &top)),
                    cwd.map(|c| c.replace("$T", &top)),
                )
                .linking(Some(LinkTo {
                    files: FileLinks {
                        host: String::new(),
                        format: LinkFormat::parse(EDIT).unwrap(),
                        text: false,
                        styled: None,
                        written: WrittenCount::default(),
                    },
                    workspace: ws.clone(),
                }))
            })
            .collect();
        let mut linker = Linker::new(vec![ws.clone(), dir.path().to_path_buf()])
            .with_files(FileLinks::new(LinkFormat::parse(EDIT).unwrap()));
        linker.files.host = String::new();
        let mut links = Links::new(linker);
        let run = move |line: &str| {
            let mut record = line.replace("$T", &top).into_bytes();
            for r in &mut rels {
                record = r.process(&record).unwrap();
            }
            String::from_utf8(links.process(&record).unwrap()).unwrap()
        };
        (dir, run)
    }

    #[test]
    fn a_path_made_relative_links_to_the_file_it_named() {
        let (dir, mut run) = console(
            &["BUILD.bazel", "pkg/BUILD.bazel", "src/a.ts"],
            &[("$T", Some("$T/pkg"))],
            None,
        );
        assert_eq!(
            run("ERROR: $T/pkg/BUILD.bazel:3:1: x; src/a.ts:1"),
            format!(
                "ERROR: {}:3:1: x; {}:1",
                file(dir.path(), "pkg/BUILD.bazel", "BUILD.bazel"),
                file(dir.path(), "src/a.ts", "src/a.ts")
            ),
            "the package's BUILD.bazel, though the workspace has one; a tool's path the workspace's"
        );
    }

    #[test]
    fn a_shortened_path_and_a_literal_one_shown_alike_each_link_their_own() {
        let (dir, mut run) = console(
            &["BUILD.bazel", "pkg/BUILD.bazel"],
            &[("$T", Some("$T/pkg"))],
            None,
        );
        assert_eq!(
            run("ERROR: BUILD.bazel:9: stale; see $T/pkg/BUILD.bazel:1:1"),
            format!(
                "ERROR: {}:9: stale; see {}:1:1",
                file(dir.path(), "BUILD.bazel", "BUILD.bazel"),
                file(dir.path(), "pkg/BUILD.bazel", "BUILD.bazel")
            )
        );
    }

    #[test]
    fn an_execroot_path_links_in_the_builds_workspace_and_dots_link_nothing() {
        let (dir, mut run) = console(
            &["src/a.ts", "other/src/a.ts", "other/src/b.ts"],
            &[("$T", None)],
            Some("other"),
        );
        let other = dir.path().join("other");
        assert_eq!(
            run(
                "/o/execroot/_main/src/b.ts:1 and /o/sandbox/x/3/execroot/_main/src/a.ts:2; $T/... retry ..."
            ),
            format!(
                "{}:1 and {}:2; ... retry ...",
                file(&other, "src/b.ts", "src/b.ts"),
                file(&other, "src/a.ts", "src/a.ts")
            )
        );
    }

    #[test]
    fn a_scoped_package_path_links_its_own_file() {
        let (dir, mut run) = console(
            &[
                "node_modules/@types/x/index.d.ts",
                "pkg/node_modules/@types/x/index.d.ts",
            ],
            &[("$T", Some("$T/pkg"))],
            None,
        );
        let out = run("ERROR: $T/pkg/node_modules/@types/x/index.d.ts:1:1: bad");
        assert_eq!(
            out,
            format!(
                "ERROR: {}:1:1: bad",
                file(
                    dir.path(),
                    "pkg/node_modules/%40types/x/index.d.ts",
                    "node_modules/@types/x/index.d.ts"
                )
            )
        );
    }

    #[test]
    fn stacked_stages_link_each_path_to_its_own_file_in_any_order() {
        let (dir, mut run) = console(
            &[
                "ws/BUILD.bazel",
                "ws/pkg/BUILD.bazel",
                "ws/pkg/@scope/foo/index.ts",
                "vend/BUILD.bazel",
            ],
            &[("$T/ws", Some("$T/ws/pkg")), ("$T/vend", None)],
            Some("ws"),
        );
        let pkg = file(dir.path(), "ws/pkg/BUILD.bazel", "BUILD.bazel");
        let vend = file(dir.path(), "vend/BUILD.bazel", "BUILD.bazel");
        assert_eq!(
            run("ERROR: $T/ws/pkg/BUILD.bazel:1:1: x; see $T/vend/BUILD.bazel:2"),
            format!("ERROR: {pkg}:1:1: x; see {vend}:2")
        );
        assert_eq!(
            run("ERROR: $T/vend/BUILD.bazel:2: x; see $T/ws/pkg/BUILD.bazel:1:1"),
            format!("ERROR: {vend}:2: x; see {pkg}:1:1")
        );
        assert_eq!(
            run("at $T/ws/pkg/@scope/foo/index.ts:2"),
            format!(
                "at {}:2",
                file(
                    dir.path(),
                    "ws/pkg/%40scope/foo/index.ts",
                    "@scope/foo/index.ts"
                )
            ),
            "not `.@scope`"
        );
    }

    #[test]
    fn a_response_files_path_links_after_its_at() {
        let (dir, mut run) = console(&["MODULE.bazel", "pkg/x.params"], &[("$T", None)], None);
        assert_eq!(
            run("argfile @$T/pkg/x.params and @MODULE.bazel, not @repo//pkg"),
            format!(
                "argfile @{} and @{}, not @repo//pkg",
                file(dir.path(), "pkg/x.params", "pkg/x.params"),
                file(dir.path(), "MODULE.bazel", "MODULE.bazel")
            )
        );
    }

    #[test]
    fn a_quoted_lines_links_carry_over() {
        let (dir, mut run) = console(
            &["BUILD.bazel", "pkg/BUILD.bazel"],
            &[("$T", Some("$T/pkg"))],
            None,
        );
        let shown = run("ERROR: $T/pkg/BUILD.bazel:1: x");
        let known = links_in(shown.as_bytes());
        let mut l = Linker::new(vec![dir.path().to_path_buf()])
            .with_files(FileLinks::new(LinkFormat::parse(EDIT).unwrap()));
        l.files.host = String::new();
        let quoted = String::from_utf8(l.link_with(b"ERROR: BUILD.bazel:1: x", &known)).unwrap();
        assert_eq!(
            quoted,
            format!(
                "ERROR: {}:1: x",
                file(dir.path(), "pkg/BUILD.bazel", "BUILD.bazel")
            )
        );
    }

    #[test]
    fn a_shortened_path_to_nothing_links_the_file_it_named_not_anothers() {
        let (dir, mut run) = console(&["MODULE.bazel"], &[("$T", Some("$T/pkg"))], None);
        assert_eq!(
            run("ERROR: $T/pkg/MODULE.bazel:1:1: no such file"),
            format!(
                "ERROR: {}:1:1: no such file",
                file(dir.path(), "pkg/MODULE.bazel", "MODULE.bazel")
            )
        );
    }

    #[test]
    fn a_known_link_goes_back_in_a_line_with_no_path_of_its_own() {
        let (_dir, mut l) = linker();
        let known = [Known {
            at: 7,
            shown: b"packages".to_vec(),
            url: "edit:///ws/packages".into(),
        }];
        assert_eq!(
            String::from_utf8(l.link_with(b"ERROR: packages: bad", &known)).unwrap(),
            "ERROR: \x1b]8;;edit:///ws/packages\x1b\\packages\x1b]8;;\x1b\\: bad"
        );
    }

    #[test]
    fn a_path_cut_short_is_left_alone() {
        let (_dir, mut l) = linker();
        assert_eq!(link(&mut l, "see src/a.c…"), "see src/a.c…");
        assert_eq!(link(&mut l, "see src…"), "see src…");
    }

    #[test]
    fn a_file_hyperlink_format_is_an_alias_a_template_or_none() {
        let url = |f: &str, at| {
            FileLinks {
                host: "h".into(),
                format: LinkFormat::parse(f).unwrap(),
                text: false,
                styled: None,
                written: WrittenCount::default(),
            }
            .url(Path::new("/w/a b.ts"), at)
        };
        assert_eq!(
            url("vscode", (Some(3), Some(4))).as_deref(),
            Some("vscode://file/w/a%20b.ts:3:4")
        );
        assert_eq!(
            url("cursor", (Some(3), None)).as_deref(),
            Some("cursor://file/w/a%20b.ts:3:1")
        );
        for f in ["file", "kitty", "file://{host}{path}", "FILE:///{path}"] {
            let err = LinkFormat::parse(f).unwrap_err();
            assert!(err.contains("may run it"), "{f}: {err}");
        }
        assert_eq!(
            url("txmt://open?url=file://{path}", (None, None)).as_deref(),
            Some("txmt://open?url=file:///w/a%20b.ts"),
            "an editor's own scheme may carry a file URL"
        );
        assert_eq!(
            url("idea://open?file={path}&line={line}", (Some(9), None)).as_deref(),
            Some("idea://open?file=/w/a%20b.ts&line=9")
        );
        assert_eq!(url("none", (None, None)), None);
        assert!(
            LinkFormat::parse("vscod")
                .unwrap_err()
                .contains("expected auto, none, vscode")
        );
    }

    #[test]
    fn auto_is_the_editor_whose_terminal_this_is() {
        let auto = |vars: &[(&str, &str)]| {
            let vars: Vec<(String, String)> = vars
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect();
            LinkFormat::auto(
                |k| vars.iter().find(|(n, _)| n == k).map(|(_, v)| v.into()),
                |_| false,
            )
        };
        assert_eq!(
            auto(&[("TERM_PROGRAM", "Apple_Terminal")]),
            LinkFormat::None
        );
        assert_eq!(
            auto(&[("TERM_PROGRAM", "vscode")]),
            LinkFormat::parse("vscode").unwrap()
        );
        assert_eq!(
            auto(&[
                ("TERM_PROGRAM", "vscode"),
                (
                    "VSCODE_GIT_ASKPASS_NODE",
                    "/Applications/Cursor.app/Contents/Frameworks/Cursor Helper (Plugin).app/x"
                )
            ]),
            LinkFormat::parse("cursor").unwrap()
        );
        assert_eq!(
            auto(&[
                ("TERM_PROGRAM", "vscode"),
                ("TERM_PROGRAM_VERSION", "1.96.0-insider")
            ]),
            LinkFormat::parse("vscode-insiders").unwrap()
        );
    }

    #[test]
    fn a_path_links_at_the_line_after_it() {
        assert_eq!(position(b":12:3: error"), (Some(12), Some(3)));
        assert_eq!(position(b":12: x"), (Some(12), None));
        assert_eq!(position(b"(12,3): error TS1"), (Some(12), Some(3)));
        assert_eq!(position(b" at 12"), (None, None));
        let (_dir, mut l) = linker();
        l.set_format(LinkFormat::parse("vscode").unwrap());
        let out = String::from_utf8(l.link(b"src/a.cc:3:4: bad")).unwrap();
        assert!(
            out.starts_with("\x1b]8;;vscode://file/")
                && out.contains("/src/a.cc:3:4\x1b\\src/a.cc\x1b]8;;"),
            "{out:?}"
        );
        l.set_format(LinkFormat::None);
        assert_eq!(
            String::from_utf8(l.link(b"src/a.cc:3:4 at https://x.test")).unwrap(),
            "src/a.cc:3:4 at \x1b]8;;https://x.test\x1b\\https://x.test\x1b]8;;\x1b\\",
            "URLs linked whatever it says"
        );
    }

    #[test]
    fn auto_names_vs_code_and_forks_it_knows_on_this_machine() {
        let auto = |vars: &[(&str, &str)]| {
            let vars: Vec<(String, String)> = vars
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect();
            LinkFormat::auto(
                |k| vars.iter().find(|(n, _)| n == k).map(|(_, v)| v.into()),
                |_| false,
            )
        };
        let code =
            "/Applications/Visual Studio Code.app/Contents/Frameworks/Code Helper (Plugin).app/x";
        assert_eq!(
            auto(&[
                ("TERM_PROGRAM", "vscode"),
                ("VSCODE_GIT_ASKPASS_NODE", code)
            ]),
            LinkFormat::parse("vscode").unwrap()
        );
        assert_eq!(
            auto(&[
                ("TERM_PROGRAM", "vscode"),
                (
                    "VSCODE_GIT_ASKPASS_NODE",
                    "/Applications/VSCodium.app/Contents/Frameworks/x"
                )
            ]),
            LinkFormat::parse("vscodium").unwrap()
        );
        assert_eq!(
            auto(&[
                ("TERM_PROGRAM", "vscode"),
                ("VSCODE_GIT_ASKPASS_NODE", "/Applications/SomeFork.app/x")
            ]),
            LinkFormat::None,
            "a fork not known links no files"
        );
        assert_eq!(
            auto(&[
                ("TERM_PROGRAM", "vscode"),
                ("VSCODE_GIT_ASKPASS_NODE", code),
                ("SSH_CONNECTION", "1 2 3 4")
            ]),
            LinkFormat::None,
            "a remote machine's paths are not this one's"
        );
        assert!(
            LinkFormat::parse("{path}").is_err(),
            "a template names a scheme"
        );
    }

    #[test]
    fn a_line_is_read_through_colour_and_a_directory_is_no_editor_link() {
        assert_eq!(position(b"(12, 3): error"), (Some(12), Some(3)));
        assert_eq!(position(b":12abc"), (None, None));
        let (_dir, mut l) = linker();
        l.set_format(LinkFormat::parse("vscode").unwrap());
        let pretty = String::from_utf8(
            l.link(b"\x1b[96msrc/a.cc\x1b[0m:\x1b[93m12\x1b[0m:\x1b[93m3\x1b[0m - error"),
        )
        .unwrap();
        assert!(
            pretty.contains("/src/a.cc:12:3\x1b\\"),
            "a line in its own colour: {pretty:?}"
        );
        assert!(
            !String::from_utf8(l.link(b"see src/ there"))
                .unwrap()
                .contains("\x1b]8"),
            "no editor link to a directory"
        );
    }

    fn auto_in(vars: &[(&str, &str)], installed: &[&str]) -> LinkFormat {
        let vars: Vec<(String, String)> = vars
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        LinkFormat::auto(
            |k| vars.iter().find(|(n, _)| n == k).map(|(_, v)| v.into()),
            |c| installed.contains(&c),
        )
    }

    #[test]
    fn an_editor_is_installed_by_its_command_or_its_app() {
        let root = tempfile::tempdir().unwrap();
        let (bin, apps) = (root.path().join("bin"), root.path().join("Applications"));
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(apps.join("Cursor.app/Contents")).unwrap();
        std::fs::create_dir_all(apps.join("IntelliJ IDEA CE.app")).unwrap();
        std::fs::write(bin.join("code"), "").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(bin.join("code"), std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(bin.join("zed"), "").unwrap();
        std::fs::write(apps.join("Zed.app"), "").unwrap();
        let path = bin.as_os_str();
        let dirs = [apps.clone()];
        assert!(installed_in("code", Some(path), &[]), "on PATH");
        assert!(
            installed_in("cursor", Some(path), &dirs),
            "its app, not on PATH"
        );
        assert!(installed_in("idea", None, &dirs), "an edition's app");
        assert!(!installed_in("cursor", Some(path), &[]), "no app directory");
        assert!(
            !installed_in("zed", Some(path), &dirs),
            "neither executable nor an app"
        );
        assert!(!installed_in("agent", Some(path), &dirs));
        let found = |c: &str| installed_in(c, Some(path), &dirs);
        assert_eq!(
            LinkFormat::auto(|_| None, found),
            LinkFormat::parse("cursor").unwrap(),
            "Cursor's app outranks code on PATH"
        );
    }

    #[test]
    fn auto_tells_editors_by_the_program_their_terminal_names() {
        let vscode = LinkFormat::parse("vscode").unwrap();
        assert_eq!(
            auto_in(&[("TERM_PROGRAM", "vscode")], &[]),
            vscode,
            "its git extension off"
        );
        assert_eq!(
            auto_in(
                &[
                    ("TERM_PROGRAM", "vscode"),
                    ("VSCODE_IPC_HOOK_CLI", "/var/folders/x/T/vscode-ipc-1.sock")
                ],
                &[]
            ),
            vscode,
            "an IPC socket names no app"
        );
        assert_eq!(
            auto_in(
                &[
                    ("TERM_PROGRAM", "vscode"),
                    ("VSCODE_GIT_ASKPASS_NODE", "/usr/share/code/code")
                ],
                &[]
            ),
            vscode
        );
        assert_eq!(
            auto_in(
                &[
                    ("TERM_PROGRAM", "vscode"),
                    ("VSCODE_GIT_ASKPASS_NODE", "/usr/share/codium/codium")
                ],
                &[]
            ),
            LinkFormat::parse("vscodium").unwrap()
        );
        for server in [
            "/usr/lib/code-server/lib/node",
            "/home/code/.vscode-server/bin/x/node",
        ] {
            assert_eq!(
                auto_in(
                    &[
                        ("TERM_PROGRAM", "vscode"),
                        ("VSCODE_GIT_ASKPASS_NODE", server)
                    ],
                    &["code"]
                ),
                LinkFormat::None,
                "{server}: the paths are a server's"
            );
        }
    }

    #[test]
    fn auto_outside_an_editor_takes_the_one_chosen_else_installed() {
        let plain = [("TERM_PROGRAM", "iTerm.app")];
        assert_eq!(auto_in(&plain, &[]), LinkFormat::None);
        assert_eq!(
            auto_in(&plain, &["code"]),
            LinkFormat::parse("vscode").unwrap()
        );
        assert_eq!(
            auto_in(&plain, &["code", "cursor"]),
            LinkFormat::parse("cursor").unwrap(),
            "cursor first"
        );
        assert_eq!(
            auto_in(
                &[
                    ("TERM_PROGRAM", "iTerm.app"),
                    ("EDITOR", "/usr/local/bin/code --wait")
                ],
                &["cursor"]
            ),
            LinkFormat::parse("vscode").unwrap(),
            "the editor chosen beats the one installed"
        );
        assert_eq!(
            auto_in(
                &[
                    ("TERM_PROGRAM", "iTerm.app"),
                    ("VISUAL", "zed"),
                    ("EDITOR", "code")
                ],
                &[]
            ),
            LinkFormat::parse("zed").unwrap()
        );
        assert_eq!(
            auto_in(
                &[("TERM_PROGRAM", "iTerm.app"), ("EDITOR", "vim")],
                &["code"]
            ),
            LinkFormat::parse("vscode").unwrap(),
            "a terminal editor no click can open"
        );
        assert_eq!(
            auto_in(&[("SSH_CONNECTION", "1 2 3 4")], &["code"]),
            LinkFormat::None
        );
    }

    #[test]
    fn a_traceback_line_is_placed() {
        assert_eq!(
            position(b"\", line 12, column 3, in f"),
            (Some(12), Some(3))
        );
        assert_eq!(position(b"\", line 7"), (Some(7), None));
    }

    /// The final stage in Terminal.app, `format` its files' links.
    fn written(format: &str) -> (tempfile::TempDir, Links) {
        let (dir, mut l) = linker();
        l.files.format = LinkFormat::parse(format).unwrap();
        l.files.text = true;
        (dir, Links::new(l).under_pty(true))
    }

    fn url_in(out: &str) -> String {
        out.split("\x1b]8;;")
            .nth(1)
            .unwrap()
            .split('\x1b')
            .next()
            .unwrap()
            .to_string()
    }

    #[test]
    fn a_written_url_goes_after_the_position_however_coloured() {
        use crate::console::forward::LineProcessor as _;
        let (_dir, mut links) = written("vscode");
        let out = String::from_utf8(links.process(b"ERROR: src/a.cc:3:4: bad").unwrap()).unwrap();
        assert!(
            out.ends_with(&format!(
                "src/a.cc\x1b]8;;\x1b\\:3:4 <{}>: bad",
                url_in(&out)
            )),
            "{out:?}"
        );
        let out =
            String::from_utf8(links.process(b"x src/a.cc\x1b[2m:\x1b[0m9:4 q").unwrap()).unwrap();
        assert!(
            out.ends_with(&format!("\x1b[2m:\x1b[0m9:4 <{}> q", url_in(&out))),
            "{out:?}"
        );
    }

    /// The `dark` theme's link styles at 256 colours.
    fn dark() -> LinkStyle {
        LinkStyle::of(&aspect_theme::Palette::new(
            aspect_theme::Theme::aspect_dark(),
            Some(aspect_theme::Depth::Ansi256),
            true,
        ))
    }

    #[test]
    fn a_styled_written_url_is_a_quiet_link_and_the_line_keeps_its_colour() {
        let url = "vscode://file/w/src/a.cc:3:4";
        let record =
            format!("\x1b[31mERROR: \x1b]8;;{url}\x1b\\src/a.cc\x1b]8;;\x1b\\:3:4: bad\x1b[0m");
        let out = String::from_utf8(written_urls(record.as_bytes(), Some(&dark()))).unwrap();
        assert!(
            out.contains(&format!(
                ":3:4 \x1b[38;5;247m<\x1b[0m\x1b[4;38;5;247m{url}\x1b[0m\x1b[38;5;247m>\x1b[0m\x1b[31m: bad"
            )),
            "{out:?}"
        );
        let plain = String::from_utf8(written_urls(record.as_bytes(), None)).unwrap();
        assert!(plain.contains(&format!(":3:4 <{url}>: bad")), "{plain:?}");
    }

    #[test]
    fn a_styled_file_link_takes_up_the_style_around_it_again() {
        let files = FileLinks::new(LinkFormat::parse(EDIT).unwrap())
            .written(true)
            .styled(Some(dark()));
        let link = file_link(&files, Path::new("/tmp/a.log"), "\x1b[38;5;244m");
        assert!(
            link.ends_with("\x1b[38;5;247m>\x1b[0m\x1b[38;5;244m"),
            "{link:?}"
        );
        let plain = file_link(
            &FileLinks::new(LinkFormat::parse(EDIT).unwrap()).written(true),
            Path::new("/tmp/a.log"),
            "\x1b[2m",
        );
        assert!(plain.ends_with("/tmp/a.log>"), "{plain:?}");
    }

    #[test]
    fn a_web_link_is_a_link_and_a_file_link_is_quieter() {
        let (dir, mut l) = linker();
        l.set_style(Some(dark()));
        let out = link(&mut l, "\x1b[31msee https://x.test/a and src/a.cc now");
        assert!(
            out.contains(
                "\x1b]8;;https://x.test/a\x1b\\\x1b[4;38;5;75mhttps://x.test/a\x1b[0m\x1b[31m\x1b]8;;\x1b\\"
            ),
            "`link`, then the line's colour again: {out:?}"
        );
        let file = file(dir.path(), "src/a.cc", "src/a.cc");
        let file_url = file
            .split("\x1b]8;;")
            .nth(1)
            .unwrap()
            .split('\x1b')
            .next()
            .unwrap();
        assert!(
            out.contains(&format!(
                "\x1b]8;;{file_url}\x1b\\\x1b[4msrc/a.cc\x1b[0m\x1b[31m\x1b]8;;\x1b\\"
            )),
            "`link.file`: {out:?}"
        );
        let no_hyperlinks = LinkStyle::of(&aspect_theme::Palette::aspect_dark(
            aspect_theme::Depth::Ansi256,
        ));
        assert_eq!(no_hyperlinks.file, "", "a terminal not known to open them");
        assert_eq!(no_hyperlinks.web, "\x1b[4;38;5;75m");
        l.set_style(None);
        assert!(
            !link(&mut l, "see https://x.test/a").contains("\x1b[4"),
            "unstyled"
        );
    }

    /// A link a tool wrote itself (gcc's link to a warning's option) is the
    /// tool's: never restyled.
    #[test]
    fn a_tools_own_link_is_left_as_written() {
        let (_dir, mut l) = linker();
        l.set_style(Some(dark()));
        let tool = "a.cc:1: warning: x [\x1b]8;;https://gcc.gnu.org/onlinedocs/gcc/Warning-Options.html#index-Wfoo\x1b\\-Wfoo\x1b]8;;\x1b\\]";
        assert_eq!(link(&mut l, tool), tool);
        let written = String::from_utf8(written_urls(tool.as_bytes(), Some(&dark()))).unwrap();
        assert_eq!(written, tool, "a web page's link writes nothing beside it");
    }

    /// `link` reads as a link in every theme and on any background; `mono`
    /// keeps the underline.
    #[test]
    fn link_is_a_link_in_every_theme() {
        for (name, want) in [
            ("ansi", "\x1b[4;36m"),
            ("mono", "\x1b[4m"),
            ("aspect-light", "\x1b[4;38;5;26m"),
        ] {
            let theme = aspect_theme::Theme::builtin(name).unwrap();
            let p = aspect_theme::Palette::new(theme, Some(aspect_theme::Depth::Ansi256), false);
            assert_eq!(LinkStyle::of(&p).web, want, "{name}");
        }
        let unknown = aspect_theme::Theme::aspect_dark().following_terminal();
        let p = aspect_theme::Palette::new(unknown, Some(aspect_theme::Depth::Ansi256), false);
        assert_eq!(
            LinkStyle::of(&p).web,
            "\x1b[4;38;5;75m",
            "background unknown"
        );
    }

    #[test]
    fn the_active_style_starts_again_at_each_reset() {
        assert_eq!(
            active_style(b"\x1b[1mA\x1b[0m\x1b[31mB\x1b[2m"),
            b"\x1b[31m\x1b[2m"
        );
        assert_eq!(active_style(b"\x1b[1m\x1b[0;33mB"), b"\x1b[0;33m");
        assert_eq!(active_style(b"plain"), b"");
    }

    #[test]
    fn a_progress_row_gets_no_written_url_under_a_pty() {
        use crate::console::forward::LineProcessor as _;
        let (_dir, mut links) = written("vscode");
        let row = b"\x1b[32m[3 / 10]\x1b[0m Compiling src/a.cc; 2s darwin-sandbox";
        let line = crate::console::line::Line {
            kind: crate::console::line::Kind::Progress,
            text: String::new(),
            fresh: false,
            coloured: true,
            indented: false,
            opens_output: false,
            drawn: true,
            returns: false,
            crlf: false,
            note: false,
            in_output: false,
            streamed: false,
            tail: false,
        };
        links.see(&line);
        let out = links.process(row).unwrap();
        assert_eq!(
            ansi::width(&out),
            ansi::width(row),
            "{:?}",
            String::from_utf8_lossy(&out)
        );
    }

    #[test]
    fn a_written_url_is_not_linked_again() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("src")).unwrap();
        std::fs::write(root.path().join("src/a.ts"), "").unwrap();
        let ws = root.path().display().to_string();
        use crate::console::filters::{LinkTo, RelativizePaths};
        use crate::console::forward::LineProcessor as _;
        let files = FileLinks {
            host: String::new(),
            format: LinkFormat::parse("idea").unwrap(),
            text: true,
            styled: None,
            written: WrittenCount::default(),
        };
        let mut rel = RelativizePaths::new(Some(ws.clone()), None).linking(Some(LinkTo {
            files: files.clone(),
            workspace: root.path().to_path_buf(),
        }));
        let mut linker = Linker::new(vec![root.path().to_path_buf()])
            .with_files(FileLinks::new(LinkFormat::parse(EDIT).unwrap()));
        linker.files = files;
        let mut links = Links::new(linker);
        let shown = rel
            .process(format!("ERROR: {ws}/src/a.ts:3:4: bad").as_bytes())
            .unwrap();
        let out = String::from_utf8(links.process(&shown).unwrap()).unwrap();
        assert_eq!(out.matches("\x1b]8;;idea:").count(), 1, "{out:?}");
        assert_eq!(out.matches(" <idea://").count(), 1, "{out:?}");
    }

    #[test]
    fn a_backslash_keeps_a_space_in_an_editor_path() {
        assert_eq!(
            editor_command(
                "/Applications/Visual\\ Studio\\ Code.app/Contents/Resources/app/bin/code --wait"
            )
            .as_deref(),
            Some("code")
        );
        assert_eq!(
            editor_command("'/a\\ b/zed'").as_deref(),
            Some("zed"),
            "kept in single quotes"
        );
    }

    #[test]
    fn links_count_the_urls_they_write_out_together() {
        let file = "\x1b]8;;cursor://file/a.cc:1:1\x1b\\a.cc\x1b]8;;\x1b\\";
        let web = "\x1b]8;;https://x.test\x1b\\https://x.test\x1b]8;;\x1b\\";
        let files = FileLinks::new(LinkFormat::parse(EDIT).unwrap()).written(true);
        let summary = files.clone();
        files.write_urls(format!("{file} and {web}").as_bytes());
        assert_eq!(
            files.written.get(),
            1,
            "a console line's file URL, not its web one"
        );
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("console.log");
        std::fs::write(&log, "").unwrap();
        file_link(&summary, &log, "");
        assert_eq!(
            files.written.get(),
            2,
            "a summary path's, counted with the line's"
        );
        assert_eq!(
            FileLinks::none().written.get(),
            0,
            "another pipeline's links count apart"
        );
        // A web link's URL is never written out, so nothing to count.
        assert_eq!(written_urls(web.as_bytes(), None), web.as_bytes());
        let theirs = "\x1b]8;;FILE:///bin/ls\x1b\\ls\x1b]8;;\x1b\\";
        let before = files.written.get();
        assert_eq!(
            files.write_urls(theirs.as_bytes()),
            theirs.as_bytes(),
            "a tool's own file: link is not written out for the system to open"
        );
        assert_eq!(files.written.get(), before, "nor counted");
    }

    #[test]
    fn a_linker_writes_urls_beside_its_links_where_its_files_say() {
        let (_dir, mut l) = linker();
        l.files.format = LinkFormat::parse("vscode").unwrap();
        assert!(
            !String::from_utf8(l.link_written(b"src/a.cc:3:4 bad"))
                .unwrap()
                .contains(" <vscode://")
        );
        l.files.text = true;
        let out = String::from_utf8(l.link_written(b"src/a.cc:3:4 bad")).unwrap();
        assert!(
            out.contains(":3:4 <vscode://file/") && out.ends_with("> bad"),
            "{out:?}"
        );
    }

    #[test]
    fn an_editor_is_read_as_a_shell_would() {
        assert_eq!(editor_command("code --wait").as_deref(), Some("code"));
        assert_eq!(
            editor_command(
                "\"/Applications/Visual Studio Code.app/Contents/Resources/app/bin/code\" --wait"
            )
            .as_deref(),
            Some("code")
        );
        assert_eq!(editor_command("env FOO=1 zed").as_deref(), Some("zed"));
        assert_eq!(editor_command("  ").as_deref(), None);
    }
}
