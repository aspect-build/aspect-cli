//! Falls back from the current archive to the previous one, then to a cold
//! runner, with the exit codes the runner bootstrap maps:
//!
//! | Code | Meaning |
//! | -- | -- |
//! | 0 | Restored the current archive. |
//! | 10 | The current archive failed; restored the previous one. |
//! | 11 | The current pointer was unreadable; restored the previous one. |
//! | 20 | Both pointers were unreadable. |
//! | 21 | The current archive failed and the previous pointer was unreadable. |
//! | 23 | The current pointer was unreadable and the previous archive failed. |
//! | 24 | Both archives failed. |
//!
//! [`Fallback`] decides the next step from what has happened so far, without
//! doing any I/O; [`restore_with_fallback`] carries the steps out.

use std::sync::Arc;

use serde::Serialize;

use crate::layout::{CACHE_POINTER, CACHE_POINTER_PREV, WarmingLayout, parse_version};
use crate::restore::{RestoreOptions, RestoreReport, clear_warming_paths, restore_version};
use crate::store::{MAX_SMALL_OBJECT, Store};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Pointer {
    Current,
    Previous,
}

impl Pointer {
    pub fn key(self) -> &'static str {
        match self {
            Pointer::Current => CACHE_POINTER,
            Pointer::Previous => CACHE_POINTER_PREV,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    FetchPointer(Pointer),
    Restore(Pointer),
    Finish(Outcome),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct Outcome {
    pub exit_code: u8,
    pub restored: Option<Pointer>,
    /// A failed restore may have left a partial tree that must be cleared
    /// before the runner starts cold.
    pub clear: bool,
}

/// What has happened so far: `None` until a step has run, then whether it
/// succeeded.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Fallback {
    pub current_pointer: Option<bool>,
    pub current_restore: Option<bool>,
    pub previous_pointer: Option<bool>,
    pub previous_restore: Option<bool>,
}

impl Fallback {
    pub fn next_step(&self) -> Step {
        let finish = |exit_code, restored, clear| {
            Step::Finish(Outcome {
                exit_code,
                restored,
                clear,
            })
        };
        let current_ok = match (self.current_pointer, self.current_restore) {
            (None, _) => return Step::FetchPointer(Pointer::Current),
            (Some(true), None) => return Step::Restore(Pointer::Current),
            (Some(true), Some(true)) => return finish(0, Some(Pointer::Current), false),
            (Some(pointer), _) => pointer,
        };
        match (self.previous_pointer, self.previous_restore) {
            (None, _) => Step::FetchPointer(Pointer::Previous),
            (Some(false), _) if current_ok => finish(21, None, true),
            (Some(false), _) => finish(20, None, false),
            (Some(true), None) => Step::Restore(Pointer::Previous),
            (Some(true), Some(true)) if current_ok => finish(10, Some(Pointer::Previous), false),
            (Some(true), Some(true)) => finish(11, Some(Pointer::Previous), false),
            (Some(true), Some(false)) if current_ok => finish(24, None, true),
            (Some(true), Some(false)) => finish(23, None, true),
        }
    }

    fn record(&mut self, step: Step, ok: bool) {
        let slot = match step {
            Step::FetchPointer(Pointer::Current) => &mut self.current_pointer,
            Step::Restore(Pointer::Current) => &mut self.current_restore,
            Step::FetchPointer(Pointer::Previous) => &mut self.previous_pointer,
            Step::Restore(Pointer::Previous) => &mut self.previous_restore,
            Step::Finish(_) => return,
        };
        *slot = Some(ok);
    }
}

/// One pointer read or restore that failed.
#[derive(Clone, Debug, Serialize)]
pub struct Failure {
    pub pointer: Pointer,
    pub version: Option<String>,
    pub error: String,
}

#[derive(Debug, Serialize)]
pub struct WarmingResult {
    pub outcome: Outcome,
    /// The version restored, when one was.
    pub version: Option<String>,
    pub report: Option<RestoreReport>,
    pub failures: Vec<Failure>,
    /// Clearing a partial restore failed: the runner must not start on it.
    pub clear_error: Option<String>,
}

/// Restores the current archive, falling back as the module docs describe.
pub async fn restore_with_fallback<S: Store>(
    store: &Arc<S>,
    layout: &WarmingLayout,
    options: &RestoreOptions,
) -> WarmingResult {
    let mut state = Fallback::default();
    let mut versions: [Option<String>; 2] = [None, None];
    let mut failures = Vec::new();
    let mut report = None;
    loop {
        let step = state.next_step();
        let ok = match step {
            Step::FetchPointer(pointer) => {
                let read = store.get_at_most(pointer.key(), MAX_SMALL_OBJECT).await;
                let version = read
                    .as_ref()
                    .ok()
                    .and_then(|b| b.as_deref().and_then(parse_version));
                let ok = version.is_some();
                if !ok {
                    failures.push(Failure {
                        pointer,
                        version: None,
                        error: match read {
                            Ok(Some(_)) => format!("{} does not hold a version", pointer.key()),
                            Ok(None) => format!("{} does not exist", pointer.key()),
                            Err(e) => e.to_string(),
                        },
                    });
                }
                versions[pointer as usize] = version;
                ok
            }
            Step::Restore(pointer) => {
                let version = versions[pointer as usize]
                    .clone()
                    .expect("a restore follows a successful pointer read");
                match restore_version(store, layout, &version, options).await {
                    Ok(done) => {
                        report = Some(done);
                        true
                    }
                    Err(e) => {
                        failures.push(Failure {
                            pointer,
                            version: Some(version),
                            error: e.to_string(),
                        });
                        false
                    }
                }
            }
            Step::Finish(outcome) => {
                let clear_error = if outcome.clear {
                    clear_warming_paths(layout).err().map(|e| e.to_string())
                } else {
                    None
                };
                return WarmingResult {
                    outcome,
                    version: outcome.restored.and_then(|p| versions[p as usize].clone()),
                    report,
                    failures,
                    clear_error,
                };
            }
        };
        state.record(step, ok);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs the state machine against scripted results, returning the steps
    /// taken and the outcome.
    fn run(results: &[bool]) -> (Vec<Step>, Outcome) {
        let mut state = Fallback::default();
        let mut steps = Vec::new();
        let mut results = results.iter();
        loop {
            match state.next_step() {
                Step::Finish(outcome) => {
                    assert!(results.next().is_none(), "unused results");
                    return (steps, outcome);
                }
                step => {
                    steps.push(step);
                    state.record(step, *results.next().expect("a result per step"));
                }
            }
        }
    }

    /// Step results, the steps taken, then the outcome's exit code, restored
    /// pointer and whether it clears.
    type Case = (&'static [bool], &'static [Step], u8, Option<Pointer>, bool);

    #[test]
    fn decision_table_matches_restore_sh() {
        use Pointer::*;
        use Step::*;
        let cases: &[Case] = &[
            (
                &[true, true],
                &[FetchPointer(Current), Restore(Current)],
                0,
                Some(Current),
                false,
            ),
            (
                &[true, false, true, true],
                &[
                    FetchPointer(Current),
                    Restore(Current),
                    FetchPointer(Previous),
                    Restore(Previous),
                ],
                10,
                Some(Previous),
                false,
            ),
            (
                &[false, true, true],
                &[
                    FetchPointer(Current),
                    FetchPointer(Previous),
                    Restore(Previous),
                ],
                11,
                Some(Previous),
                false,
            ),
            (
                &[false, false],
                &[FetchPointer(Current), FetchPointer(Previous)],
                20,
                None,
                false,
            ),
            (
                &[true, false, false],
                &[
                    FetchPointer(Current),
                    Restore(Current),
                    FetchPointer(Previous),
                ],
                21,
                None,
                true,
            ),
            (
                &[false, true, false],
                &[
                    FetchPointer(Current),
                    FetchPointer(Previous),
                    Restore(Previous),
                ],
                23,
                None,
                true,
            ),
            (
                &[true, false, true, false],
                &[
                    FetchPointer(Current),
                    Restore(Current),
                    FetchPointer(Previous),
                    Restore(Previous),
                ],
                24,
                None,
                true,
            ),
        ];
        for (results, steps, exit_code, restored, clear) in cases {
            let (taken, outcome) = run(results);
            assert_eq!(&taken, steps, "results {results:?}");
            assert_eq!(
                outcome,
                Outcome {
                    exit_code: *exit_code,
                    restored: *restored,
                    clear: *clear
                },
                "results {results:?}"
            );
        }
    }
}
