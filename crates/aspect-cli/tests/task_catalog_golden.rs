//! The embedded task catalog (`src/builtins/task_catalog.json`) is what
//! evaluating every builtin task file gives, so a build that defers to it
//! shows the CLI what the files define. `UPDATE_GOLDEN=1`, which
//! `tools/gen_task_catalog.sh` sets, writes it instead.
//!
//! Its own target, so CI and the release workflow run exactly this check.

use std::path::{Path, PathBuf};

use axl_runtime::eval::{Loader, ModuleEnv, MultiPhaseEval, TaskCatalog};
use axl_runtime::module::{AXL_BUILTIN_MODULE_NAME, AXL_ROOT_MODULE_NAME, Mod, ModEvaluator};
use include_dir::{Dir, include_dir};

static BUILTINS: Dir<'_> = include_dir!("$CARGO_MANIFEST_DIR/src/builtins/aspect");

const TASK_CATALOG: &[u8] = include_bytes!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/src/builtins/task_catalog.json"
));

/// Where `UPDATE_GOLDEN=1` writes the catalog, under the crate.
const TASK_CATALOG_PATH: &str = "src/builtins/task_catalog.json";

/// The catalog of the builtin tree, from evaluating every builtin task file
/// as a run that defers nothing does.
fn evaluated_catalog() -> TaskCatalog {
    let tmp = tempfile::tempdir().unwrap();
    let root_dir: PathBuf = tmp.path().join("aspect");
    std::fs::create_dir_all(&root_dir).expect("make the builtin root");
    BUILTINS
        .extract(&root_dir)
        .expect("extract the builtin tree");
    let modules = vec![
        ModEvaluator::new(root_dir.clone())
            .evaluate(AXL_BUILTIN_MODULE_NAME.to_string(), root_dir.clone())
            .expect("builtin MODULE.aspect"),
    ];
    let root = Mod::new(
        tmp.path().to_path_buf(),
        AXL_ROOT_MODULE_NAME.to_string(),
        tmp.path().to_path_buf(),
    );
    let rt = tokio::runtime::Runtime::new().unwrap();
    let _g = rt.enter();
    ModuleEnv::with(|env| -> anyhow::Result<TaskCatalog> {
        let loader = Loader::new(
            "test".to_string(),
            tmp.path().to_path_buf(),
            tmp.path().to_path_buf(),
            None,
            &modules,
        );
        let mut mpe = MultiPhaseEval::new(env, &loader);
        mpe.load_internal_tasks(false);
        let failures = mpe.eval(&[], &root, &modules);
        assert!(failures.is_empty(), "{failures:?}");
        Ok(mpe.task_catalog())
    })
    .unwrap()
}

#[test]
fn the_task_catalog_is_what_the_builtin_tree_evaluates_to() {
    let evaluated = evaluated_catalog();
    if std::env::var_os("UPDATE_GOLDEN").is_some() {
        let manifest = std::env::var("CARGO_MANIFEST_DIR").expect("UPDATE_GOLDEN runs under cargo");
        std::fs::write(
            Path::new(&manifest).join(TASK_CATALOG_PATH),
            evaluated.to_json(),
        )
        .expect("write the task catalog");
        return;
    }
    let embedded = TaskCatalog::from_json(TASK_CATALOG)
        .unwrap_or_else(|e| panic!("{TASK_CATALOG_PATH} does not read: {e}"));
    assert!(
        embedded == evaluated,
        "{TASK_CATALOG_PATH} is out of date with the builtin tree or the runtime; \
         regenerate it with tools/gen_task_catalog.sh. First difference (embedded, then \
         evaluated): {}",
        embedded
            .difference(&evaluated)
            .unwrap_or_else(|| "none found".to_owned())
    );
    assert_eq!(
        String::from_utf8_lossy(TASK_CATALOG),
        evaluated.to_json(),
        "{TASK_CATALOG_PATH} reads as the evaluated catalog but is not stored as \
         tools/gen_task_catalog.sh writes it; regenerate it"
    );
}
