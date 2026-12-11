//! Wall and CPU time of the phases of an archive or a restore.

use std::time::Instant;

use serde::Serialize;

/// One phase. `cpu_seconds` is the whole process's user and system time
/// during the phase, so it is only meaningful because phases run one at a
/// time.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize)]
pub struct Phase {
    pub seconds: f64,
    pub cpu_seconds: f64,
    pub bytes: u64,
}

pub(crate) struct Clock {
    wall: Instant,
    cpu: f64,
}

impl Clock {
    pub(crate) fn start() -> Self {
        Self {
            wall: Instant::now(),
            cpu: process_cpu_seconds(),
        }
    }

    pub(crate) fn stop(self, bytes: u64) -> Phase {
        Phase {
            seconds: self.wall.elapsed().as_secs_f64(),
            cpu_seconds: (process_cpu_seconds() - self.cpu).max(0.0),
            bytes,
        }
    }
}

fn process_cpu_seconds() -> f64 {
    // SAFETY: getrusage writes only into the zeroed struct it is given.
    let usage = unsafe {
        let mut usage: libc::rusage = std::mem::zeroed();
        if libc::getrusage(libc::RUSAGE_SELF, &mut usage) != 0 {
            return 0.0;
        }
        usage
    };
    let seconds = |t: libc::timeval| t.tv_sec as f64 + t.tv_usec as f64 / 1e6;
    seconds(usage.ru_utime) + seconds(usage.ru_stime)
}
