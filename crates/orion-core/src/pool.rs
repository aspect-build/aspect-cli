//! Running jobs with dependencies on worker threads, each thread calling
//! extension callbacks on an orion-axl [`Worker`].
//!
//! A job runs once every job it depends on has finished; jobs with no
//! ordering between them run concurrently. Results come back in job order,
//! whatever order the jobs ran in, so a run's output does not depend on
//! scheduling. A thread serves a bounded batch of jobs on one worker and
//! then starts a new one, since a worker's heap keeps everything its calls
//! allocated until it ends (see `docs/orion/spikes/parallel-axl.md`).

use std::sync::{Condvar, Mutex, OnceLock};

use orion_axl::{Worker, with_worker};

/// Jobs one worker serves before it is replaced. A job is a directory, whose
/// callbacks can allocate megabytes that only the worker's end frees, so a
/// small batch bounds the run's peak memory; creating a worker costs
/// microseconds.
pub const BATCH: usize = 4;

struct State {
    ready: Vec<usize>,
    /// Unfinished prerequisites of each job.
    waiting: Vec<usize>,
    remaining: usize,
}

/// The job body: job index, the results finished so far (every prerequisite
/// of the job among them), and the thread's worker.
pub type Job<'f, R> =
    dyn for<'v, 'a, 'e> Fn(usize, &[OnceLock<R>], &mut Worker<'v, 'a, 'e>) -> R + Sync + 'f;

/// Runs `n` jobs on `threads` threads (inline for one), job `i` after every
/// job in `deps[i]`. Returns the results in job order.
pub fn run<R: Send + Sync>(
    n: usize,
    deps: &[Vec<usize>],
    threads: usize,
    job: &Job<'_, R>,
) -> Vec<R> {
    let results: Vec<OnceLock<R>> = (0..n).map(|_| OnceLock::new()).collect();
    let mut dependents = vec![Vec::new(); n];
    let mut waiting = vec![0; n];
    for (i, ds) in deps.iter().enumerate() {
        waiting[i] = ds.len();
        for &d in ds {
            dependents[d].push(i);
        }
    }
    let ready: Vec<usize> = (0..n).rev().filter(|&i| waiting[i] == 0).collect();
    let state = Mutex::new(State {
        ready,
        waiting,
        remaining: n,
    });
    let cond = Condvar::new();

    let next = || -> Option<usize> {
        let mut s = state.lock().unwrap();
        loop {
            if let Some(i) = s.ready.pop() {
                return Some(i);
            }
            if s.remaining == 0 {
                return None;
            }
            s = cond.wait(s).unwrap();
        }
    };
    let done = |i: usize| {
        let mut s = state.lock().unwrap();
        s.remaining -= 1;
        for &d in &dependents[i] {
            s.waiting[d] -= 1;
            if s.waiting[d] == 0 {
                s.ready.push(d);
            }
        }
        cond.notify_all();
    };
    let serve = || {
        loop {
            let finished = with_worker(|worker| {
                for _ in 0..BATCH {
                    let Some(i) = next() else { return true };
                    let r = job(i, &results, worker);
                    if results[i].set(r).is_err() {
                        unreachable!("job {i} ran twice");
                    }
                    done(i);
                }
                false
            });
            if finished {
                break;
            }
        }
    };
    if threads <= 1 || n <= 1 {
        serve();
    } else {
        std::thread::scope(|scope| {
            for _ in 0..threads.min(n) {
                scope.spawn(serve);
            }
        });
    }
    results
        .into_iter()
        .map(|r| r.into_inner().expect("every job ran"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn dependencies_finish_first_and_results_keep_job_order() {
        let n = 500;
        let deps: Vec<Vec<usize>> = (0..n)
            .map(|i| {
                if i % 10 == 9 {
                    (i - 9..i).collect()
                } else {
                    Vec::new()
                }
            })
            .collect();
        let clock = AtomicUsize::new(0);
        for threads in [1, 2, 8] {
            let out = run(
                n,
                &deps,
                threads,
                &|i, results: &[OnceLock<(usize, usize)>], _w| {
                    for &d in &deps[i] {
                        assert!(results[d].get().is_some(), "{d} before {i}");
                    }
                    (i, clock.fetch_add(1, Ordering::SeqCst))
                },
            );
            assert_eq!(
                out.iter().map(|r| r.0).collect::<Vec<_>>(),
                (0..n).collect::<Vec<_>>()
            );
            for i in (9..n).step_by(10) {
                for d in &deps[i] {
                    assert!(out[*d].1 < out[i].1);
                }
            }
        }
    }
}
