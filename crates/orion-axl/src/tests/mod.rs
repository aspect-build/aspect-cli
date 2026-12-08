//! Tests that load extension files from a temporary module root.

/// The allocator the CLI ships with, so the throughput numbers are the CLI's.
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

mod context;
mod data_file;
mod example;
mod library;
mod namespace;
mod parallel;
mod values;

use std::path::PathBuf;

use crate::loader::{ExtensionRef, Extensions, load};

/// A module root in a temporary directory, holding the files a test writes.
pub(crate) struct Fixture {
    dir: tempfile::TempDir,
}

impl Fixture {
    pub(crate) fn new(files: &[(&str, &str)]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        for (path, content) in files {
            let path = dir.path().join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, content).unwrap();
        }
        Fixture { dir }
    }

    pub(crate) fn root(&self) -> PathBuf {
        self.dir.path().to_path_buf()
    }

    /// Load the languages `symbols` of `file`.
    pub(crate) fn load(&self, file: &str, symbols: &[&str]) -> anyhow::Result<Extensions> {
        load(&[ExtensionRef {
            module: "fixture".to_owned(),
            root: self.root(),
            file: PathBuf::from(file),
            symbols: symbols.iter().map(|s| s.to_string()).collect(),
        }])
    }

    /// The error loading `file` fails with.
    pub(crate) fn load_err(&self, file: &str, symbols: &[&str]) -> String {
        match self.load(file, symbols) {
            Ok(_) => panic!("{file} loaded"),
            Err(e) => format!("{e:#}"),
        }
    }
}

/// The source of a file exporting `lang`, an `generate.language` named "lang"
/// with `kwargs` besides its name, after `preamble`.
pub(crate) fn language_file(preamble: &str, kwargs: &str) -> String {
    format!(
        "load(\"@aspect//generate/api.axl\", \"generate\")\n{preamble}\nlang = generate.language(name = \"lang\", {kwargs})\n"
    )
}

/// A diamond of loads: `lang.axl` loads `l.axl` and `r.axl`, which both load
/// `base.axl`; with `prints`, each file prints its name.
pub(crate) fn diamond(prints: bool) -> Fixture {
    let print = |name: &str| {
        if prints {
            format!("print(\"{name}\")\n")
        } else {
            String::new()
        }
    };
    Fixture::new(&[
        ("base.axl", &format!("{}BASE = [1]\n", print("base"))),
        (
            "l.axl",
            &format!(
                "load(\"./base.axl\", \"BASE\")\n{}L = BASE + [2]\n",
                print("l")
            ),
        ),
        (
            "r.axl",
            &format!(
                "load(\"base.axl\", \"BASE\")\n{}R = BASE + [3]\n",
                print("r")
            ),
        ),
        (
            "lang.axl",
            &language_file(
                &format!(
                    "load(\"./l.axl\", \"L\")\nload(\"./r.axl\", \"R\")\n{}_ALL = L + R\n",
                    print("lang")
                ),
                "api = 0, directives = {\"d%d\" % i: generate.directive.string() for i in _ALL}",
            ),
        ),
    ])
}
