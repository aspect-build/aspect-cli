//! The colour theme, end to end: `aspect feature`'s own lines under a theme
//! chosen by `config.json`, `ASPECT_THEME` and the background, the
//! background asked of a terminal that does not say it, and a theme warning
//! printed without hanging the process.
//!
//! Spawns the real CLI in a scratch workspace with a `HOME` of its own and no
//! ambient colour variables.

mod common;
#[cfg(unix)]
mod pty;

use common::base_env;
use std::process::{Output, Stdio};
use std::time::{Duration, Instant};

/// `aspect feature` under `vars`, with `config` as the user's
/// `~/.aspect/config.json` when given; killed after a minute.
fn feature_list(config: Option<&str>, vars: &[(&str, &str)]) -> Output {
    feature_list_with(config, None, vars)
}

/// [`feature_list`] with `config_axl` as the repository's
/// `.aspect/config.axl` when given.
fn feature_list_with(
    config: Option<&str>,
    config_axl: Option<&str>,
    vars: &[(&str, &str)],
) -> Output {
    let files: Vec<(&str, &str)> = config_axl
        .map(|a| (".aspect/config.axl", a))
        .into_iter()
        .collect();
    let output = aspect(&["feature"], "", &files, config, vars);
    assert!(output.status.success(), "{output:?}");
    output
}

/// `aspect <args>` in a scratch workspace whose `MODULE.aspect` is `module`,
/// with `files` written (each relative to the workspace) and `config` as the
/// user's `~/.aspect/config.json`, under `vars`; killed after a minute.
fn aspect(
    args: &[&str],
    module: &str,
    files: &[(&str, &str)],
    config: Option<&str>,
    vars: &[(&str, &str)],
) -> Output {
    let dir = tempfile::tempdir().expect("temp dir");
    std::fs::write(dir.path().join("MODULE.aspect"), module).expect("MODULE.aspect");
    for (path, content) in files {
        let path = dir.path().join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }
    let home = dir.path().join("home");
    if let Some(config) = config {
        std::fs::create_dir_all(home.join(".aspect")).unwrap();
        std::fs::write(home.join(".aspect/config.json"), config).unwrap();
    }
    let mut child = common::aspect_command()
        .args(args)
        .current_dir(dir.path())
        .env_clear()
        .envs(base_env())
        .env("ASPECT_CLI_CACHE", dir.path().join("cache"))
        .env("HOME", &home)
        .env("CLICOLOR_FORCE", "1")
        .envs(vars.iter().copied())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("running the CLI");
    let deadline = Instant::now() + Duration::from_secs(60);
    while child.try_wait().unwrap().is_none() {
        if Instant::now() > deadline {
            child.kill().ok();
            panic!("aspect {args:?} did not finish");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    child.wait_with_output().unwrap()
}

/// A run that ends before its configs run (a `MODULE.aspect` that does not
/// parse) still prints the theme's warnings, once.
#[test]
fn theme_warnings_print_when_the_run_ends_early() {
    let output = aspect(
        &["feature"],
        "this is not (axl",
        &[],
        Some(r#"{"settings": {"theme": "drak"}}"#),
        &[("BUILDKITE", "true")],
    );
    assert!(!output.status.success(), "{output:?}");
    let err = text(&output.stderr);
    assert_eq!(
        err.matches("~/.aspect/config.json \"settings\".\"theme\"")
            .count(),
        1,
        "{err:?}"
    );
}

/// With colour forced, a bad `theme.*` value warns while the palette
/// resolves, and a key no reader reads warns once it has: each once, and
/// the run ends, on a terminal's environment and on CI's. Reading
/// `config.json` asks for no theme (a reader that printed from there once
/// waited forever on the theme it was resolving). With colour off, the
/// theme reads no `config.json`, and the key no reader reads still warns
/// once.
#[test]
fn config_warnings_with_colour_forced_end_and_print_once() {
    let config =
        r#"{"tui": "auto", "settings": {"theme": {"appearance": "dim"}, "editor": "zed"}}"#;
    for vars in [
        &[("TERM", "xterm-256color")][..],
        &[("BUILDKITE", "true"), ("CI", "true")],
    ] {
        let output = aspect(&["version"], "", &[], Some(config), vars);
        assert!(output.status.success(), "{vars:?}: {output:?}");
        let err = text(&output.stderr);
        for said in [
            r#"~/.aspect/config.json "settings"."theme"."appearance": "dim" is not auto, light or dark; ignoring it"#,
            r#"~/.aspect/config.json "settings"."editor" is not a setting; did you mean "settings"."console"."editor"?"#,
        ] {
            assert_eq!(err.matches(said).count(), 1, "{vars:?} {said}: {err:?}");
        }
        assert!(err.contains("\x1b["), "coloured: {err:?}");
    }
    for vars in [
        &[("NO_COLOR", "1")][..],
        &[("NO_COLOR", "1"), ("BUILDKITE", "true"), ("CI", "true")],
    ] {
        let output = aspect(&["version"], "", &[], Some(config), vars);
        assert!(output.status.success(), "{vars:?}: {output:?}");
        let err = text(&output.stderr);
        let said = r#"~/.aspect/config.json "settings"."editor" is not a setting; did you mean "settings"."console"."editor"?"#;
        assert_eq!(err.matches(said).count(), 1, "{vars:?}: {err:?}");
        assert!(!err.contains("\x1b["), "plain: {err:?}");
    }
}

/// `testonly_pin` is for tests: a task calling it fails, naming its file.
#[test]
fn testonly_pin_refuses_a_task() {
    let task = "def _impl(ctx):\n    ctx.std.theme.testonly_pin(\"ansi\")\n    return 0\n\npin = task(implementation = _impl)\n";
    let output = aspect(&["pin"], "", &[(".aspect/pin.axl", task)], None, &[]);
    assert!(!output.status.success(), "{output:?}");
    let err = text(&output.stderr);
    assert!(err.contains("theme.testonly_pin is for tests"), "{err:?}");
    assert!(err.contains("pin.axl"), "{err:?}");
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

#[test]
fn a_known_dark_background_gets_the_fixed_colours() {
    let out = text(&feature_list(None, &[("BUILDKITE", "true")]).stdout);
    assert!(out.contains("\x1b[1;4;38;5;75mFeatures:"), "{out:?}");
    assert!(out.contains("\x1b[38;5;247mAspect CLI"), "{out:?}");
}

#[test]
fn a_light_background_gets_the_light_variant() {
    let out = text(&feature_list(None, &[("COLORFGBG", "0;15")]).stdout);
    assert!(out.contains("\x1b[1;4;38;5;26mFeatures:"), "{out:?}");
}

#[test]
fn config_json_and_aspect_theme_choose_the_theme() {
    let config = r#"{"settings": {"theme": {"name": "colorblind", "appearance": "dark"}}}"#;
    let out = text(&feature_list(Some(config), &[]).stdout);
    assert!(
        out.contains("\x1b[1;4;38;5;43mFeatures:"),
        "colorblind accent: {out:?}"
    );
    let out = text(&feature_list(Some(config), &[("ASPECT_THEME", "mono")]).stdout);
    assert!(out.contains("\x1b[1;4mFeatures:"), "mono: {out:?}");
    assert!(!out.contains("38;"), "mono has no colour: {out:?}");
}

/// On December 25th the default theme is christmas, and naming one, `aspect`
/// included, keeps it.
#[test]
fn christmas_day_unless_a_theme_is_named() {
    let christmas = [("ASPECT_TEST_TODAY", "12-25")];
    let out = text(&feature_list(None, &christmas).stdout);
    assert!(out.contains("\x1b[1;4;38;5;221mFeatures:"), "{out:?}");
    let config = r#"{"settings": {"theme": "aspect"}}"#;
    let out = text(&feature_list(Some(config), &christmas).stdout);
    assert!(out.contains("\x1b[1;4;38;5;75mFeatures:"), "{out:?}");
    let repo = [(".aspect/config.json", config)];
    let output = aspect(&["feature"], "", &repo, None, &christmas);
    let out = text(&output.stdout);
    assert!(
        out.contains("\x1b[1;4;38;5;75mFeatures:"),
        "the repository's names one: {out:?}"
    );
}

/// The repository's `config.json` sets the theme for everyone, and each
/// person's own `config.json` wins over it.
#[test]
fn the_repositorys_config_json_sets_the_theme_below_the_users() {
    let colorblind = r#"{"settings": {"theme": {"name": "colorblind", "appearance": "dark"}}}"#;
    let repo = [(".aspect/config.json", colorblind)];
    let out = text(&aspect(&["feature"], "", &repo, None, &[]).stdout);
    assert!(
        out.contains("\x1b[1;4;38;5;43mFeatures:"),
        "the repository's colorblind: {out:?}"
    );
    let mono = r#"{"settings": {"theme": "mono"}}"#;
    let out = text(&aspect(&["feature"], "", &repo, Some(mono), &[]).stdout);
    assert!(
        out.contains("\x1b[1;4mFeatures:"),
        "the user's mono: {out:?}"
    );
}

#[test]
fn no_color_is_plain_text() {
    let output = feature_list(None, &[("NO_COLOR", "1"), ("BUILDKITE", "true")]);
    assert!(!output.stdout.contains(&0x1b), "{:?}", text(&output.stdout));
}

/// A family `config.json` names that only the repository's `config.axl`
/// defines is found, with no warning from before the configs ran.
#[test]
fn a_config_json_name_a_config_axl_defines_needs_no_warning() {
    let axl = r#"
def config(ctx):
    ctx.theme.define("team-dark", {"extends": "aspect-dark", "roles": {"accent": 208}})
    ctx.theme.define("team-light", {"extends": "aspect-light", "roles": {"accent": 166}})
"#;
    let output = feature_list_with(
        Some(
            r#"{"settings": {"theme": "team", "themes": {"mine-dark": {"extends": "team-dark"}}}}"#,
        ),
        Some(axl),
        &[("BUILDKITE", "true")],
    );
    let err = text(&output.stderr);
    assert!(!err.contains("theme:"), "no theme warning: {err:?}");
    assert!(
        text(&output.stdout).contains("\x1b[1;4;38;5;208mFeatures:"),
        "{output:?}"
    );
}

/// The theme's own warnings are printed in the theme being resolved: asking
/// for it again from inside its resolution would hang the process.
#[test]
fn a_bad_theme_warns_once_and_falls_back() {
    let output = feature_list(
        Some(r#"{"settings": {"theme": "drak"}}"#),
        &[("BUILDKITE", "true")],
    );
    let err = text(&output.stderr);
    assert_eq!(
        err.matches("~/.aspect/config.json \"settings\".\"theme\"")
            .count(),
        1,
        "{err:?}"
    );
    assert!(
        err.contains("\x1b[1;38;5;221mWARNING\x1b[0m: ~/.aspect/config.json"),
        "{err:?}"
    );
    assert!(
        err.contains("did you mean \"dark\"") || err.contains("using \"aspect\""),
        "{err:?}"
    );
    assert!(text(&output.stdout).contains("\x1b[1;4;38;5;75mFeatures:"));
}

/// What `aspect feature` on a pty left: what it wrote, and the pty's local
/// modes before and after it, its Ctrl+\ character after it, and the bytes
/// left unread in its input.
#[cfg(unix)]
struct PtyRun {
    screen: String,
    before: libc::tcflag_t,
    after: libc::tcflag_t,
    quit: libc::cc_t,
    unread: libc::c_int,
}

/// The pty's modes, read on `fd`.
#[cfg(unix)]
fn pty_modes(fd: i32) -> libc::termios {
    // SAFETY: tcgetattr into a zeroed termios, on our pty.
    unsafe {
        let mut t: libc::termios = std::mem::zeroed();
        assert_eq!(libc::tcgetattr(fd, &mut t), 0);
        t
    }
}

/// `aspect feature` in a scratch workspace on a pty with no `COLORFGBG` and
/// a `TERM_PROGRAM` known to answer (unless `env` sets another), whose
/// terminal answers the background query at once, dark. The CLI runs under
/// a shell that leads the pty's session and outlives it, so its exit
/// neither revokes the pty nor flushes its input: the modes and what is
/// left unread are read once the shell says the CLI ended. With
/// `stdin_elsewhere`, its stdin is a second pty, not the controlling one.
/// Nothing here depends on how fast the CLI starts. Fails after a minute.
#[cfg(unix)]
fn feature_on_a_pty(stdin_elsewhere: bool, env: &[(&str, &str)]) -> PtyRun {
    feature_on_a_pty_with(None, None, stdin_elsewhere, env)
}

/// [`feature_on_a_pty`] with `config` as the user's `~/.aspect/config.json`
/// and `repo_config` as the repository's `.aspect/config.json`, each when
/// given.
#[cfg(unix)]
fn feature_on_a_pty_with(
    config: Option<&str>,
    repo_config: Option<&str>,
    stdin_elsewhere: bool,
    env: &[(&str, &str)],
) -> PtyRun {
    use std::io::{Read, Write};
    use std::os::fd::AsRawFd;
    use std::os::unix::process::CommandExt;
    use std::sync::{Arc, Mutex};

    let dir = tempfile::tempdir().expect("temp dir");
    std::fs::write(dir.path().join("MODULE.aspect"), "").expect("MODULE.aspect");
    if let Some(config) = config {
        std::fs::create_dir_all(dir.path().join("home/.aspect")).unwrap();
        std::fs::write(dir.path().join("home/.aspect/config.json"), config).unwrap();
    }
    if let Some(config) = repo_config {
        std::fs::create_dir_all(dir.path().join(".aspect")).unwrap();
        std::fs::write(dir.path().join(".aspect/config.json"), config).unwrap();
    }
    let (master, slave) = pty::openpty_cloexec();
    let tty = slave.as_raw_fd();
    // A size the TUI could open at, so only the run decides whether it does.
    let winsize = libc::winsize {
        ws_row: 30,
        ws_col: 120,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: TIOCSWINSZ from a live winsize, on our pty.
    assert_eq!(
        unsafe { libc::ioctl(tty, libc::TIOCSWINSZ as _, &winsize) },
        0
    );
    let before = pty_modes(tty).c_lflag;
    let elsewhere = stdin_elsewhere.then(pty::openpty_cloexec);
    let stdio = |fd: &std::os::fd::OwnedFd| Stdio::from(fd.try_clone().expect("dup"));
    let cli = common::aspect_command().get_program().to_owned();
    let mut cmd = std::process::Command::new("sh");
    cmd.arg("-c")
        .arg(r#""$0" feature; echo "exit:$?:"; exec sleep 120"#)
        .arg(cli)
        .current_dir(dir.path())
        .env_clear()
        .envs(base_env())
        .env_remove("COLORFGBG")
        .env("TERM_PROGRAM", "iTerm.app")
        .env("ASPECT_CLI_CACHE", dir.path().join("cache"))
        .env("HOME", dir.path().join("home"))
        .envs(env.iter().copied())
        .stdin(stdio(elsewhere.as_ref().map_or(&slave, |(_, s)| s)))
        .stdout(stdio(&slave))
        .stderr(stdio(&slave));
    // SAFETY: setsid, ioctl and signal are async-signal-safe.
    unsafe {
        cmd.pre_exec(move || {
            libc::signal(libc::SIGINT, libc::SIG_DFL);
            libc::signal(libc::SIGQUIT, libc::SIG_DFL);
            if libc::setsid() < 0 || libc::ioctl(tty, libc::TIOCSCTTY as _, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut shell = cmd.spawn().expect("running the CLI");
    drop(cmd);
    let screen = Arc::new(Mutex::new(Vec::new()));
    let mut reader = std::fs::File::from(master);
    let mut answerer = reader.try_clone().expect("dup");
    let seen = screen.clone();
    std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        let mut answered = false;
        while let Ok(n @ 1..) = reader.read(&mut buf) {
            let asked = {
                let mut seen = seen.lock().unwrap();
                seen.extend_from_slice(&buf[..n]);
                seen.windows(5).any(|w| w == b"\x1b]11;")
            };
            if asked && !answered {
                answered = true;
                let _ = answerer.write_all(DARK);
            }
        }
    });
    let deadline = Instant::now() + Duration::from_secs(60);
    let shown = |what: &str| text(&screen.lock().unwrap()).contains(what);
    while !(shown("exit:") && shown("Features:")) {
        if Instant::now() > deadline {
            shell.kill().ok();
            panic!(
                "aspect feature did not finish: {}",
                text(&screen.lock().unwrap())
            );
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(shown("exit:0:"), "{}", text(&screen.lock().unwrap()));
    let mut left = pty_modes(tty);
    let after = left.c_lflag;
    let quit = left.c_cc[libc::VQUIT];
    // SAFETY: on our pty, from a termios read from it.
    let unread = unsafe {
        libc::cfmakeraw(&mut left);
        assert_eq!(libc::tcsetattr(tty, libc::TCSANOW, &left), 0);
        let mut waiting: libc::c_int = 0;
        assert_eq!(libc::ioctl(tty, libc::FIONREAD, &mut waiting), 0);
        waiting
    };
    shell.kill().ok();
    shell.wait().ok();
    let screen = text(&screen.lock().unwrap());
    PtyRun {
        screen,
        before,
        after,
        quit,
        unread,
    }
}

/// The pty's line mode and Ctrl+\ back as they were, PENDIN aside (the
/// kernel's own, set on going back to line mode).
#[cfg(unix)]
fn assert_line_mode_back(run: &PtyRun) {
    let line = libc::ICANON | libc::ECHO;
    assert_eq!(run.after & line, line, "line mode back");
    assert_eq!(run.after & !libc::PENDIN, run.before & !libc::PENDIN);
    assert_ne!(
        run.quit,
        libc::_POSIX_VDISABLE as libc::cc_t,
        "Ctrl+\\ back"
    );
}

/// The banner in the dark variant's fixed colour (`subtle` at 256 colours),
/// which a background left unknown draws in the terminal's own instead.
const FIXED_BANNER: &str = "\x1b[38;5;247mAspect CLI";

/// The banner in the terminal's own colour (`subtle` as ANSI bright black):
/// the background was not learnt.
#[cfg(unix)]
fn assert_terminals_colours(run: &PtyRun) {
    assert!(
        run.screen.contains("\x1b[90mAspect CLI"),
        "{:?}",
        run.screen
    );
    assert!(!run.screen.contains("38;5;247"), "{:?}", run.screen);
}

/// The answer to the background query, dark, arriving whole.
const DARK: &[u8] = b"\x1b]11;rgb:1e1e/1e1e/1e1e\x1b\\\x1b[?62;22c";

/// A plain run on a terminal that sets no `COLORFGBG` asks it its background
/// (OSC 11): a dark answer gets the fixed colours, and the terminal is left
/// in its line mode with nothing of the answer in its input.
#[cfg(unix)]
#[test]
fn a_plain_run_asks_the_terminal_its_background() {
    let run = feature_on_a_pty(false, &[]);
    assert!(run.screen.contains("\x1b]11;?"), "asked: {:?}", run.screen);
    assert!(
        run.screen.contains(FIXED_BANNER),
        "the banner's fixed colour: {:?}",
        run.screen
    );
    assert_line_mode_back(&run);
    assert_eq!(run.unread, 0, "nothing of the answer left in the input");
}

/// A terminal not known to answer at once is not asked.
#[cfg(unix)]
#[test]
fn an_unknown_terminal_is_not_asked() {
    let run = feature_on_a_pty(false, &[("TERM_PROGRAM", "SomeTerminal")]);
    assert!(!run.screen.contains("\x1b]11;?"), "asked: {:?}", run.screen);
    assert_terminals_colours(&run);
    assert_line_mode_back(&run);
}

/// Stdin on a terminal that is not the controlling one: nothing is asked.
#[cfg(unix)]
#[test]
fn nothing_is_asked_when_stdin_is_another_terminal() {
    let run = feature_on_a_pty(true, &[]);
    assert!(!run.screen.contains("\x1b]11;?"), "asked: {:?}", run.screen);
    assert_terminals_colours(&run);
    assert_line_mode_back(&run);
}

/// With the user's `console.tui` set to `auto`, a command the TUI does not
/// take still asks as a plain run.
#[cfg(unix)]
#[test]
fn a_plain_run_asks_under_tui_auto() {
    let auto = r#"{"settings": {"console": {"tui": "auto"}}}"#;
    let run = feature_on_a_pty_with(Some(auto), None, false, &[]);
    assert!(
        !run.screen.contains("\x1b[?1049h"),
        "the TUI took it: {:?}",
        run.screen
    );
    assert!(run.screen.contains("\x1b]11;?"), "asked: {:?}", run.screen);
    assert!(run.screen.contains(FIXED_BANNER), "{:?}", run.screen);
    assert_line_mode_back(&run);
}

/// What settles the variant before the first theme lookup stops the
/// question, and the variant's fixed colours apply: an `ASPECT_THEME`
/// naming a variant, or an appearance or a variant in the user's or the
/// repository's `config.json`.
#[cfg(unix)]
#[test]
fn a_variant_settled_beforehand_is_not_asked() {
    let dark = r#"{"settings": {"theme": {"appearance": "dark"}}}"#;
    let variant = r#"{"settings": {"theme": "aspect-dark"}}"#;
    for (config, repo_config, env) in [
        (None, None, &[("ASPECT_THEME", "aspect-dark")][..]),
        (Some(dark), None, &[][..]),
        (None, Some(dark), &[][..]),
        (None, Some(variant), &[][..]),
    ] {
        let run = feature_on_a_pty_with(config, repo_config, false, env);
        assert!(
            !run.screen.contains("\x1b]11;?"),
            "{config:?} {repo_config:?} {env:?}: {:?}",
            run.screen
        );
        assert!(
            run.screen.contains(FIXED_BANNER),
            "{config:?} {repo_config:?} {env:?}: {:?}",
            run.screen
        );
        assert_line_mode_back(&run);
    }
}
