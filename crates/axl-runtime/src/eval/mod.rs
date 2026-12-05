pub mod api;
mod config;
mod error;
mod exit;
mod load;
mod load_path;
mod multi_phase;
mod outcome;
mod prefetch;
pub mod task;
mod task_catalog;

pub use api::get_globals;
pub use error::EvalError;
pub use exit::TaskExit;
pub use load::AxlLoader as Loader;
pub(crate) use load_path::join_confined;
pub(crate) use load_path::validate_module_name;
pub use multi_phase::{
    AxlFileFailure, AxlFileRole, FinishedEval, ModuleEnv, MultiPhaseEval, PhaseFailures, TimingMode,
};
pub use task::FrozenTaskModuleLike;
pub use task_catalog::{CatalogFile, TaskCatalog};
