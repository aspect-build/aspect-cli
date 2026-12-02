//! Detection of an SSH session, beside [`crate::ci`] and [`crate::agent`]:
//! what a dialog or browser window on the machine's own screen means for
//! someone working over SSH.

/// Whether the CLI runs in an SSH session: one of SSH's variables is set to a
/// non-empty value, where `get` reads one.
pub(crate) fn in_ssh_session(get: impl Fn(&str) -> Option<std::ffi::OsString>) -> bool {
    let set = |key: &str| get(key).is_some_and(|value| !value.is_empty());
    set("SSH_CONNECTION") || set("SSH_CLIENT") || set("SSH_TTY")
}
