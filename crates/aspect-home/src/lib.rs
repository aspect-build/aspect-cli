//! The home directories, whose `.aspect` holds a user's own files and never
//! marks a repository: `$HOME`, and the account's home from the password
//! database, which differs when `$HOME` is set elsewhere (a scratch `HOME`).
//!
//! The CLI (`axl_runtime::project_root`) and the launcher both find a
//! project's root by walking up past the homes ([`find_ancestor_past`]), and
//! the CLI's settings never read or write a home's `.aspect/config.json` as
//! a repository's ([`Homes`]). One crate, so the two can't disagree on which
//! directories are homes.
//!
//! The account's home costs a password-database lookup, which can wait on a
//! directory service. It is made at most once a process, and only when a
//! caller asks whether a directory that is not `$HOME` is a home.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// The variable a test sets to a folder of its own, which counts as an
/// account's home beside the real one ([`account_homes`]).
pub const TEST_ACCOUNT_HOME_VAR: &str = "ASPECT_TEST_ACCOUNT_HOME";

/// One home directory, as given and with its symbolic links resolved, since
/// a path walked up from the current directory spells it physically: a
/// directory that is either is this home.
#[derive(Clone, Debug)]
struct HomeDir {
    given: PathBuf,
    resolved: Option<PathBuf>,
}

impl HomeDir {
    fn of(home: &Path) -> HomeDir {
        HomeDir {
            given: home.to_path_buf(),
            resolved: std::fs::canonicalize(home).ok(),
        }
    }

    fn is(&self, dir: &Path) -> bool {
        self.given == dir || self.resolved.as_deref() == Some(dir)
    }
}

/// The account homes: the process's, looked up once when first asked, or
/// the ones given.
#[derive(Clone, Debug)]
enum Accounts {
    Process,
    Given(Vec<HomeDir>),
}

/// The home directories: `$HOME`, and the account homes ([`account_homes`]).
/// A home's `.aspect` is a user's own: it marks no project root, and its
/// `config.json` is never a repository's.
#[derive(Clone, Debug)]
pub struct Homes {
    env: Option<HomeDir>,
    accounts: Accounts,
}

impl Homes {
    /// The process's: `$HOME` as it is now, and the account homes, looked up
    /// the first time a directory other than `$HOME` is asked about. Where
    /// the lookup fails (no entry for the user), only `$HOME` and a test's
    /// folder are homes.
    pub fn of_process() -> Homes {
        Homes {
            env: dirs::home_dir().as_deref().map(HomeDir::of),
            accounts: Accounts::Process,
        }
    }

    /// `env` as `$HOME` and each of `accounts` as an account's home.
    pub fn of(env: Option<&Path>, accounts: &[&Path]) -> Homes {
        Homes {
            env: env.map(HomeDir::of),
            accounts: Accounts::Given(accounts.iter().map(|home| HomeDir::of(home)).collect()),
        }
    }

    /// No homes, for a walk that passes over none.
    pub fn none() -> Homes {
        Homes::of(None, &[])
    }

    /// Whether `dir` is any home. `$HOME` is asked first, so the account
    /// homes are looked up only for another directory.
    pub fn is(&self, dir: &Path) -> bool {
        self.is_env(dir) || self.is_account(dir)
    }

    /// Whether `dir` is `$HOME`.
    pub fn is_env(&self, dir: &Path) -> bool {
        self.env.as_ref().is_some_and(|home| home.is(dir))
    }

    /// Whether `dir` is an account's home.
    pub fn is_account(&self, dir: &Path) -> bool {
        let accounts = match &self.accounts {
            Accounts::Process => process_accounts(),
            Accounts::Given(accounts) => accounts.as_slice(),
        };
        accounts.iter().any(|home| home.is(dir))
    }
}

/// The process's account homes, looked up once.
fn process_accounts() -> &'static [HomeDir] {
    static ACCOUNTS: OnceLock<Vec<HomeDir>> = OnceLock::new();
    ACCOUNTS.get_or_init(|| {
        account_homes(account_home(), std::env::var_os(TEST_ACCOUNT_HOME_VAR))
            .iter()
            .map(|home| HomeDir::of(home))
            .collect()
    })
}

/// The account homes: `real`, the password database's, and `test`, the
/// [`TEST_ACCOUNT_HOME_VAR`] folder a test adds to it, when set. The test's
/// folder never stands in for the real home, which stays a home with it set.
pub fn account_homes(real: Option<PathBuf>, test: Option<OsString>) -> Vec<PathBuf> {
    real.into_iter()
        .chain(test.filter(|home| !home.is_empty()).map(PathBuf::from))
        .collect()
}

/// The deepest ancestor of `start` (itself included) that is `marked` and
/// not `home` (as [`Homes::is`]). Each ancestor is tested for its marker
/// first, so `home` is asked only of a marked one.
pub fn find_ancestor_past(
    start: &Path,
    marked: impl Fn(&Path) -> bool,
    home: impl Fn(&Path) -> bool,
) -> Option<PathBuf> {
    start
        .ancestors()
        .find(|ancestor| marked(ancestor) && !home(ancestor))
        .map(Path::to_path_buf)
}

/// The current user's home directory from the password database, whatever
/// `$HOME` says; `None` where the lookup fails.
#[cfg(unix)]
pub fn account_home() -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    let mut size = 16 * 1024;
    loop {
        let mut buf = vec![0 as libc::c_char; size];
        // SAFETY: an all-zero `passwd` is a valid value for `getpwuid_r` to fill.
        let mut entry: libc::passwd = unsafe { std::mem::zeroed() };
        let mut found = std::ptr::null_mut();
        // SAFETY: every pointer is to a live local, and `buf.len()` is its size.
        let status = unsafe {
            libc::getpwuid_r(
                libc::getuid(),
                &mut entry,
                buf.as_mut_ptr(),
                buf.len(),
                &mut found,
            )
        };
        if status == libc::ERANGE && size < 1024 * 1024 {
            size *= 4;
            continue;
        }
        if status != 0 || found.is_null() || entry.pw_dir.is_null() {
            return None;
        }
        // SAFETY: `pw_dir` points into `buf`, NUL-terminated by `getpwuid_r`.
        let dir = unsafe { std::ffi::CStr::from_ptr(entry.pw_dir) };
        return Some(PathBuf::from(std::ffi::OsStr::from_bytes(dir.to_bytes())));
    }
}

#[cfg(not(unix))]
pub fn account_home() -> Option<PathBuf> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    /// Either home is a home, and neither a folder under one nor another
    /// folder is; the account's home is a home whatever `$HOME` says.
    #[test]
    fn homes_are_env_and_account() {
        let dir = tempfile::tempdir().unwrap();
        let env = dir.path().join("scratch");
        let account = dir.path().join("account");
        let homes = Homes::of(Some(&env), &[&account]);
        assert!(homes.is(&env) && homes.is_env(&env) && !homes.is_account(&env));
        assert!(homes.is(&account), "the account's home under another $HOME");
        assert!(!homes.is_env(&account));
        assert!(!homes.is(&account.join("plain")));
        assert!(!homes.is(dir.path()));
        assert!(!Homes::none().is(&env));
    }

    /// A home given through a symbolic link is still that home, though a
    /// walk spells it physically.
    #[cfg(unix)]
    #[test]
    fn a_home_through_a_link_is_a_home() {
        let dir = tempfile::tempdir().unwrap();
        let physical = std::fs::canonicalize(dir.path()).unwrap().join("home");
        std::fs::create_dir_all(&physical).unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&physical, &link).unwrap();
        assert!(Homes::of(Some(&link), &[]).is(&physical));
        assert!(Homes::of(None, &[&link]).is(&physical));
    }

    /// A test's folder is an account home besides the real one, never in
    /// its place; an empty one is none.
    #[test]
    fn a_test_account_home_adds_to_the_real_one() {
        let (real, test) = (PathBuf::from("/real"), PathBuf::from("/test"));
        assert_eq!(
            account_homes(Some(real.clone()), Some(test.clone().into())),
            [real.clone(), test.clone()]
        );
        assert_eq!(account_homes(None, Some(test.clone().into())), [test]);
        assert_eq!(account_homes(Some(real.clone()), Some("".into())), [real]);
        assert_eq!(account_homes(None, None), Vec::<PathBuf>::new());
    }

    /// The process's account home is the password database's. Skipped
    /// where it has no entry for the test's user.
    #[test]
    fn the_process_account_home_is_a_home() {
        let Some(account) = account_home() else {
            return;
        };
        assert!(account.is_absolute(), "{account:?}");
        assert!(Homes::of_process().is_account(&account));
    }

    /// The walk passes over a marked home to the next marked ancestor, and
    /// asks whether an ancestor is a home only of the marked ones.
    #[test]
    fn the_walk_passes_over_homes() {
        let outer = PathBuf::from("/outer");
        let home = outer.join("home");
        let start = home.join("a/b");
        let marked = |d: &Path| d == outer || d == home;
        let asked = Cell::new(Vec::new());
        let homes = Homes::of(None, &[&home]);
        let is_home = |d: &Path| {
            let mut seen = asked.take();
            seen.push(d.to_path_buf());
            asked.set(seen);
            homes.is(d)
        };
        assert_eq!(
            find_ancestor_past(&start, marked, is_home),
            Some(outer.clone())
        );
        assert_eq!(asked.take(), [home.clone(), outer]);
        assert_eq!(
            find_ancestor_past(&start, |d| d == home, |_| false),
            Some(home.clone())
        );
        assert_eq!(
            find_ancestor_past(&start, |d| d == home, |d| homes.is(d)),
            None
        );
    }
}
