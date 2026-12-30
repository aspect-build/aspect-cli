//! The tier-2 repository cache and per-case working copies.
//!
//! Each repository is fetched once, at its pinned commit, into
//! `<cache>/<id>/<commit>/`, where `<cache>` is [`cache_root`]: `git init`, then
//! `git fetch --depth 1` of exactly that commit, then a detached checkout. The
//! fetch runs in a staging directory that is renamed into place only after `HEAD`
//! is verified to be the pinned commit, and the whole tree is then made read-only,
//! so a cache directory is either absent or complete and untouched. Git runs with
//! no system or global configuration and no prompts.
//!
//! A case never works in the cache: [`working_copy`] copies the tree, without
//! `.git`, into the case's temporary directory with `std::fs::copy`, which clones
//! files on APFS (`clonefile`) and reflinks them on Linux filesystems that support
//! it (`copy_file_range`), and makes the copies writable.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Instant;

use anyhow::{Context, Result, bail};

use crate::repos::Repo;

/// The environment variable that overrides [`cache_root`].
pub const CACHE_ENV: &str = "ORION_CORPUS_CACHE";

/// `$ORION_CORPUS_CACHE`, else `${XDG_CACHE_HOME:-$HOME/.cache}/aspect/orion-corpus`.
pub fn cache_root() -> Result<PathBuf> {
    if let Some(dir) = std::env::var_os(CACHE_ENV).filter(|d| !d.is_empty()) {
        return Ok(PathBuf::from(dir));
    }
    let base = match std::env::var_os("XDG_CACHE_HOME").filter(|d| !d.is_empty()) {
        Some(dir) => PathBuf::from(dir),
        None => PathBuf::from(
            std::env::var_os("HOME").context("neither XDG_CACHE_HOME nor HOME is set")?,
        )
        .join(".cache"),
    };
    Ok(base.join("aspect/orion-corpus"))
}

/// Where `repo` is checked out in the cache rooted at `cache`.
pub fn repo_dir(cache: &Path, repo: &Repo) -> PathBuf {
    cache.join(&repo.id).join(&repo.commit)
}

/// What [`fetch`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fetched {
    pub dir: PathBuf,
    /// False when the cache already held the commit.
    pub fetched: bool,
    pub millis: u64,
}

/// Makes sure `repo` is in the cache at its pinned commit, fetching it if absent.
/// Idempotent: a present directory is only verified.
pub fn fetch(cache: &Path, repo: &Repo) -> Result<Fetched> {
    let start = Instant::now();
    let dir = repo_dir(cache, repo);
    if dir.exists() {
        verify(&dir, &repo.commit)?;
        return Ok(Fetched {
            dir,
            fetched: false,
            millis: start.elapsed().as_millis() as u64,
        });
    }
    let parent = dir.parent().expect("repo_dir has a parent");
    fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    let staging = parent.join(format!(".{}.staging-{}", repo.commit, std::process::id()));
    if staging.exists() {
        remove_tree(&staging)?;
    }
    fs::create_dir(&staging)?;
    let result = (|| -> Result<()> {
        git(&staging, &["init", "-q"])?;
        git(&staging, &["remote", "add", "origin", &repo.url])?;
        git(
            &staging,
            &[
                "fetch",
                "-q",
                "--depth",
                "1",
                "--no-tags",
                "origin",
                &repo.commit,
            ],
        )?;
        git(&staging, &["checkout", "-q", "--detach", "FETCH_HEAD"])?;
        verify(&staging, &repo.commit)?;
        set_read_only(&staging, true)?;
        Ok(())
    })();
    if let Err(e) = result {
        let _ = remove_tree(&staging);
        return Err(e.context(format!("fetching {} at {}", repo.url, repo.commit)));
    }
    if let Err(e) = fs::rename(&staging, &dir) {
        // A concurrent fetch filled the cache first; its copy is the same commit.
        remove_tree(&staging)?;
        if !dir.exists() {
            return Err(e).with_context(|| format!("renaming into {}", dir.display()));
        }
        verify(&dir, &repo.commit)?;
    }
    Ok(Fetched {
        dir,
        fetched: true,
        millis: start.elapsed().as_millis() as u64,
    })
}

/// Checks that `dir`'s detached `HEAD` is `commit`, reading `.git/HEAD` directly.
pub fn verify(dir: &Path, commit: &str) -> Result<()> {
    let head = fs::read_to_string(dir.join(".git/HEAD"))
        .with_context(|| format!("{} is not a fetched repository", dir.display()))?;
    if head.trim() != commit {
        bail!(
            "{} is at {:?}, not the pinned commit {commit}; delete it to refetch",
            dir.display(),
            head.trim()
        );
    }
    Ok(())
}

fn git(dir: &Path, args: &[&str]) -> Result<()> {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_LFS_SKIP_SMUDGE", "1")
        .stdin(Stdio::null())
        .output()
        .context("running git")?;
    if !out.status.success() {
        bail!(
            "git {} failed ({}): {}",
            args.join(" "),
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

/// Sets or clears the write bits of every file and directory under `root`,
/// without following symlinks.
fn set_read_only(root: &Path, read_only: bool) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let meta = fs::symlink_metadata(root)?;
    if meta.file_type().is_symlink() {
        return Ok(());
    }
    if meta.is_dir() && !read_only {
        set_mode(root, meta.permissions().mode() | 0o200)?;
    }
    if meta.is_dir() {
        for entry in fs::read_dir(root)? {
            set_read_only(&entry?.path(), read_only)?;
        }
    }
    if read_only || !meta.is_dir() {
        let mode = meta.permissions().mode();
        set_mode(
            root,
            if read_only {
                mode & !0o222
            } else {
                mode | 0o200
            },
        )?;
    }
    Ok(())
}

fn set_mode(path: &Path, mode: u32) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
        .with_context(|| format!("chmod {}", path.display()))
}

/// Removes a tree that [`fetch`] may have made read-only.
pub fn remove_tree(root: &Path) -> Result<()> {
    set_read_only(root, false)?;
    fs::remove_dir_all(root).with_context(|| format!("removing {}", root.display()))
}

/// Copies the checkout at `src` to the new directory `dst`, leaving out `.git`;
/// files are cloned where the filesystem supports it and made writable.
pub fn working_copy(src: &Path, dst: &Path) -> Result<()> {
    fs::create_dir(dst).with_context(|| format!("creating {}", dst.display()))?;
    copy_dir(src, dst, true)
}

fn copy_dir(src: &Path, dst: &Path, top: bool) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    for entry in fs::read_dir(src).with_context(|| format!("reading {}", src.display()))? {
        let entry = entry?;
        let name = entry.file_name();
        if top && name == ".git" {
            continue;
        }
        let from = entry.path();
        let to = dst.join(&name);
        let ty = entry.file_type()?;
        if ty.is_symlink() {
            std::os::unix::fs::symlink(fs::read_link(&from)?, &to)?;
        } else if ty.is_dir() {
            fs::create_dir(&to)?;
            copy_dir(&from, &to, false)?;
        } else {
            fs::copy(&from, &to).with_context(|| format!("copying {}", from.display()))?;
            let mode = fs::symlink_metadata(&to)?.permissions().mode();
            if mode & 0o200 == 0 {
                set_mode(&to, mode | 0o200)?;
            }
        }
    }
    Ok(())
}

/// Total size in bytes of the regular files under `root`, without following
/// symlinks.
pub fn tree_size(root: &Path) -> Result<u64> {
    let mut total = 0;
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let ty = entry.file_type()?;
        if ty.is_dir() {
            total += tree_size(&entry.path())?;
        } else if ty.is_file() {
            total += entry.metadata()?.len();
        }
    }
    Ok(total)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.com")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.com")
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap()
    }

    fn repo(url: String, commit: String) -> Repo {
        serde_json::from_value(serde_json::json!({
            "id": "r", "url": url, "commit": commit, "languages": ["go"],
            "generator": {"reference": "gazelle", "version": "1", "command": "c"},
            "evidence": {"workflow": "w", "job": "j", "run_url": "https://x", "check_conclusion": "success"},
            "size": {"build_files": 1, "source_files": 1}
        }))
        .unwrap()
    }

    #[test]
    fn fetches_once_read_only_and_copies_writable() {
        let tmp = tempfile::tempdir().unwrap();
        let upstream = tmp.path().join("upstream");
        fs::create_dir_all(upstream.join("pkg")).unwrap();
        fs::write(upstream.join("pkg/BUILD.bazel"), "x()\n").unwrap();
        std::os::unix::fs::symlink("pkg", upstream.join("link")).unwrap();
        run(&upstream, &["init", "-q"]);
        run(&upstream, &["add", "."]);
        run(&upstream, &["commit", "-q", "-m", "one"]);
        let first = run(&upstream, &["rev-parse", "HEAD"]).trim().to_string();
        fs::write(upstream.join("pkg/BUILD.bazel"), "y()\n").unwrap();
        run(&upstream, &["commit", "-q", "-am", "two"]);
        run(
            &upstream,
            &["config", "uploadpack.allowAnySHA1InWant", "true"],
        );

        let cache = tmp.path().join("cache");
        let r = repo(format!("file://{}", upstream.display()), first.clone());
        let got = fetch(&cache, &r).unwrap();
        assert!(got.fetched);
        assert_eq!(
            fs::read_to_string(got.dir.join("pkg/BUILD.bazel")).unwrap(),
            "x()\n"
        );
        assert!(fs::write(got.dir.join("pkg/BUILD.bazel"), "z").is_err());
        assert!(!fetch(&cache, &r).unwrap().fetched);

        let copy = tmp.path().join("copy");
        working_copy(&got.dir, &copy).unwrap();
        assert!(!copy.join(".git").exists());
        assert_eq!(
            fs::read_link(copy.join("link")).unwrap(),
            PathBuf::from("pkg")
        );
        fs::write(copy.join("pkg/BUILD.bazel"), "edited\n").unwrap();
        assert_eq!(
            fs::read_to_string(got.dir.join("pkg/BUILD.bazel")).unwrap(),
            "x()\n"
        );

        let wrong = repo(r.url.clone(), "0".repeat(40));
        fs::create_dir_all(repo_dir(&cache, &wrong).join(".git")).unwrap();
        fs::write(
            repo_dir(&cache, &wrong).join(".git/HEAD"),
            format!("{first}\n"),
        )
        .unwrap();
        assert!(
            fetch(&cache, &wrong)
                .unwrap_err()
                .to_string()
                .contains("not the pinned")
        );

        remove_tree(&cache).unwrap();
        assert!(!cache.exists());
    }
}
