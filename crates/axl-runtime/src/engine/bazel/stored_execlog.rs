//! `bazel.execution_log.read(path)`: a compact execution log kept on disk,
//! such as a build's `execlog.zstd` in the task history or a file Bazel
//! wrote for `--execution_log_compact_file`, iterated as the same
//! `ExecLogEntry` values a live build's `bazel.execution_log.iterator()`
//! yields, so code written for a build's log reads an earlier build's.

use std::collections::HashSet;
use std::path::Path;
use std::sync::{Arc, Mutex};

use allocative::Allocative;
use bazel::execlog::compact::CompactLog;
use derive_more::Display;
use starlark::values::{
    AllocValue, Heap, NoSerialize, ProvidesStaticType, StarlarkValue, Trace, Value, starlark_value,
};

use super::iter::execlog::entry_kind_in;

/// The entries of a compact log kept on disk, read as they are iterated: one
/// pass, every loop over it going on from where the last stopped.
#[derive(Clone, Display, ProvidesStaticType, Trace, NoSerialize, Allocative)]
#[display("<bazel.execution_log.StoredExecLog>")]
pub struct StoredExecLog {
    #[allocative(skip)]
    log: Arc<Mutex<CompactLog>>,
    #[allocative(skip)]
    kinds: Option<Arc<HashSet<i32>>>,
}

impl std::fmt::Debug for StoredExecLog {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StoredExecLog").finish_non_exhaustive()
    }
}

impl StoredExecLog {
    /// Open the compact log at `path`, yielding only entries of `kinds`
    /// (every kind when None). A file that cannot be opened, or that is not
    /// a compact log, fails here.
    pub fn open(path: &Path, kinds: Option<HashSet<i32>>) -> anyhow::Result<Self> {
        let log = CompactLog::open(path).map_err(|e| {
            anyhow::anyhow!("cannot read the execution log at {}: {e}", path.display())
        })?;
        Ok(Self {
            log: Arc::new(Mutex::new(log)),
            kinds: kinds.map(Arc::new),
        })
    }
}

impl<'v> AllocValue<'v> for StoredExecLog {
    fn alloc_value(self, heap: Heap<'v>) -> Value<'v> {
        heap.alloc_complex_no_freeze(self)
    }
}

#[starlark_value(type = "bazel.execution_log.StoredExecLog")]
impl<'v> StarlarkValue<'v> for StoredExecLog {
    fn get_attr(&self, attribute: &str, heap: Heap<'v>) -> Option<Value<'v>> {
        let log = self.log.lock().unwrap();
        match attribute {
            "complete" => Some(heap.alloc(log.complete())),
            "error" => Some(match log.error() {
                Some(e) => heap.alloc(e),
                None => Value::new_none(),
            }),
            _ => None,
        }
    }

    fn has_attr(&self, attribute: &str, _heap: Heap<'v>) -> bool {
        matches!(attribute, "complete" | "error")
    }

    unsafe fn iterate(&self, me: Value<'v>, _heap: Heap<'v>) -> starlark::Result<Value<'v>> {
        Ok(me)
    }

    unsafe fn iter_next(&self, _i: usize, heap: Heap<'v>) -> Option<Value<'v>> {
        let mut log = self.log.lock().unwrap();
        for entry in log.by_ref() {
            let wanted = self
                .kinds
                .as_ref()
                .is_none_or(|kinds| entry_kind_in(&entry, kinds));
            if wanted {
                return Some(entry.alloc_value(heap));
            }
        }
        None
    }

    unsafe fn iter_stop(&self) {}
}
