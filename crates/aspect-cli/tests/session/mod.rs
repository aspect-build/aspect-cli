//! A CLI process a test drives while it runs: its stderr as it comes, waits
//! bounded by [`WITHIN`], signals, and its end. A test that fails or gives up
//! kills the CLI and every process under it, so none outlives the test.
//!
//! The including test crate declares `mod common;` too.

#![allow(dead_code)]

use std::io::{BufRead, BufReader};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

use crate::common::{descendants, describe};

/// How long one wait on the CLI, or its end, may take.
pub const WITHIN: Duration = Duration::from_secs(120);

/// How long to keep reading stderr after the CLI exits, for its last lines.
const AFTER_EXIT: Duration = Duration::from_secs(5);

pub struct Cli {
    child: Child,
    lines: Receiver<String>,
    /// Everything read from stderr so far.
    pub stderr: String,
}

impl Cli {
    /// Spawn `cmd` with stderr piped and read on a thread.
    pub fn spawn(cmd: &mut Command) -> Self {
        let mut child = cmd
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn aspect-cli");
        let mut pipe = BufReader::new(child.stderr.take().expect("piped stderr"));
        let (send, lines) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut line = String::new();
            while matches!(pipe.read_line(&mut line), Ok(n) if n > 0) {
                if send.send(std::mem::take(&mut line)).is_err() {
                    break;
                }
            }
        });
        Self {
            child,
            lines,
            stderr: String::new(),
        }
    }

    /// Read stderr until `done` holds of it, giving up after [`WITHIN`] or
    /// when the CLI ends first. What this call read.
    pub fn wait_until(&mut self, what: &str, mut done: impl FnMut(&str) -> bool) -> String {
        let from = self.stderr.len();
        let started = Instant::now();
        loop {
            while let Ok(line) = self.lines.try_recv() {
                self.stderr.push_str(&line);
            }
            if done(&self.stderr) {
                return self.stderr[from..].to_owned();
            }
            if started.elapsed() > WITHIN {
                self.give_up(&format!("{what}: not within {WITHIN:?}"));
            }
            if matches!(self.child.try_wait(), Ok(Some(_))) {
                let deadline = Instant::now() + AFTER_EXIT;
                while let Ok(line) = self
                    .lines
                    .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                {
                    self.stderr.push_str(&line);
                }
                if done(&self.stderr) {
                    return self.stderr[from..].to_owned();
                }
                self.give_up(&format!("{what}: the CLI ended first"));
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Send `signal` to the CLI process only.
    pub fn signal(&self, signal: libc::c_int) {
        let rc = unsafe { libc::kill(self.child.id() as libc::pid_t, signal) };
        assert_eq!(rc, 0, "signalling aspect-cli");
    }

    /// The rest of stderr and the exit status, once the CLI ends.
    pub fn finish(&mut self) -> (ExitStatus, String) {
        let started = Instant::now();
        loop {
            match self
                .lines
                .recv_timeout(WITHIN.saturating_sub(started.elapsed()))
            {
                Ok(line) => self.stderr.push_str(&line),
                Err(RecvTimeoutError::Disconnected) => break,
                Err(RecvTimeoutError::Timeout) => {
                    self.give_up(&format!("the CLI did not end within {WITHIN:?}"))
                }
            }
        }
        let status = self.child.wait().expect("reaping aspect-cli");
        (status, std::mem::take(&mut self.stderr))
    }

    /// Say what the CLI and its children were doing, kill them, and fail.
    pub fn give_up(&mut self, why: &str) -> ! {
        while let Ok(line) = self.lines.try_recv() {
            self.stderr.push_str(&line);
        }
        let doing = describe(self.child.id());
        self.kill();
        panic!("{why}:\n{}\n{doing}", self.stderr);
    }

    fn kill(&mut self) {
        for p in descendants(self.child.id()).into_iter().rev() {
            unsafe { libc::kill(p as libc::pid_t, libc::SIGKILL) };
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for Cli {
    /// Kill a CLI a failed assertion left running, and its children.
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            self.kill();
        }
    }
}
