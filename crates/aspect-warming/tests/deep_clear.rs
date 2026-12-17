//! Lowers the process's open-file limit, so it runs alone in its own binary.

use std::fs;

use aspect_warming::WarmingLayout;
use aspect_warming::restore::clear_warming_paths;

#[test]
fn clearing_a_tree_deeper_than_the_open_file_limit_and_wider_than_a_batch() {
    let scratch = tempfile::tempdir().unwrap();
    let mut deep = scratch.path().join("mnt/ephemeral/bazel");
    for _ in 0..200 {
        deep.push("a");
    }
    fs::create_dir_all(&deep).unwrap();
    // More entries per level than one batch of names.
    for dir in [scratch.path().join("mnt/ephemeral/bazel/a"), deep.clone()] {
        for i in 0..150 {
            fs::write(dir.join(format!("f{i}")), b"").unwrap();
        }
    }
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: plain syscalls on a valid struct.
    unsafe {
        assert_eq!(libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit), 0);
        let low = libc::rlimit {
            rlim_cur: 64,
            rlim_max: limit.rlim_max,
        };
        assert_eq!(libc::setrlimit(libc::RLIMIT_NOFILE, &low), 0);
    }
    let layout = WarmingLayout::new("/mnt/ephemeral", "/mnt/ephemeral/bazel", "")
        .unwrap()
        .with_root(scratch.path());
    let result = clear_warming_paths(&layout);
    // SAFETY: as above.
    unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) };
    result.unwrap();
    assert!(!scratch.path().join("mnt/ephemeral/bazel/a").exists());
}
