//! The invocation ID each attempt of a build is streamed under.
//!
//! Bazel runs a build again inside the same invocation when a remote cache
//! eviction failed it. Like Bazel's own BES upload, a gRPC sink streams each
//! attempt as an invocation of its own, under a new invocation ID and the
//! first attempt's as the build ID, so a backend shows each attempt on its own
//! page. Every gRPC sink of a build streams an attempt under the same ID, so
//! the backends agree on it; [`InvocationIds`] is where they meet.
//!
//! A sink streams an attempt only while its upload has not failed, so one
//! backend can lack the page of an attempt another backend has.

use std::sync::Mutex;

/// The invocation IDs of a build's attempts, shared by its gRPC sinks and the
/// host that reports them. An attempt's ID is minted the first time a sink
/// starts to upload it, and listed once a backend has acknowledged one of its
/// events: a link to it then names a page the backend has. The first
/// attempt's is listed from the start, so its link can show while the build
/// runs.
#[derive(Debug)]
pub struct InvocationIds(Mutex<Vec<Attempt>>);

#[derive(Debug)]
struct Attempt {
    id: String,
    acked: bool,
}

impl InvocationIds {
    /// IDs whose first attempt streams under `first`.
    pub fn new(first: String) -> Self {
        Self(Mutex::new(vec![Attempt {
            id: first,
            acked: true,
        }]))
    }

    /// The ID of `attempt`, counted from 1, minted when no sink asked yet.
    pub fn get(&self, attempt: u32) -> String {
        debug_assert!(attempt >= 1, "attempts are counted from 1");
        let index = attempt.saturating_sub(1) as usize;
        let mut attempts = self.0.lock().unwrap();
        while attempts.len() <= index {
            attempts.push(Attempt {
                id: uuid::Uuid::new_v4().to_string(),
                acked: false,
            });
        }
        attempts[index].id.clone()
    }

    /// Record that a backend acknowledged an event of `attempt`, whose ID was
    /// minted.
    pub fn acked(&self, attempt: u32) {
        let index = attempt.saturating_sub(1) as usize;
        if let Some(a) = self.0.lock().unwrap().get_mut(index) {
            a.acked = true;
        }
    }

    /// The ID of every attempt a backend acknowledged an event of, and the
    /// first attempt's, in attempt order.
    pub fn all(&self) -> Vec<String> {
        self.0
            .lock()
            .unwrap()
            .iter()
            .filter(|a| a.acked)
            .map(|a| a.id.clone())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_attempt_keeps_the_id_it_was_first_given() {
        let ids = InvocationIds::new("first".to_string());
        assert_eq!(ids.get(1), "first");
        let third = ids.get(3);
        assert_eq!(ids.get(3), third);
        assert_ne!(ids.get(2), third);
    }

    #[test]
    fn only_attempts_a_backend_acknowledged_are_listed() {
        let ids = InvocationIds::new("first".to_string());
        assert_eq!(ids.all(), ["first"], "the first is listed from the start");
        let second = ids.get(2);
        let third = ids.get(3);
        assert_eq!(ids.all(), ["first"], "minted is not acknowledged");
        ids.acked(3);
        assert_eq!(ids.all(), ["first".to_string(), third]);
        ids.acked(2);
        assert_eq!(ids.all().len(), 3);
        assert_eq!(ids.all()[1], second);
    }
}
