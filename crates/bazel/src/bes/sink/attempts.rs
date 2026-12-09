//! The invocation ID each attempt of a build is streamed under.
//!
//! Bazel runs a build again inside the same invocation when a remote cache
//! eviction failed it. Like Bazel's own BES upload, a gRPC sink streams each
//! attempt as an invocation of its own, under a new invocation ID and the
//! first attempt's as the build ID, so a backend shows each attempt on its own
//! page. Every gRPC sink of a build streams an attempt under the same ID, so
//! the backends agree on it; [`InvocationIds`] is where they meet.

use std::sync::Mutex;

/// The invocation IDs of a build's attempts, shared by its gRPC sinks and the
/// host that reports them. An attempt's ID is minted the first time a sink
/// reaches it, so the list holds only attempts some backend was sent.
#[derive(Debug)]
pub struct InvocationIds(Mutex<Vec<String>>);

impl InvocationIds {
    /// IDs whose first attempt streams under `first`.
    pub fn new(first: String) -> Self {
        Self(Mutex::new(vec![first]))
    }

    /// The ID of `attempt`, counted from 1, minted when no sink asked yet.
    pub fn get(&self, attempt: u32) -> String {
        let index = attempt.max(1) as usize - 1;
        let mut ids = self.0.lock().unwrap();
        while ids.len() <= index {
            ids.push(uuid::Uuid::new_v4().to_string());
        }
        ids[index].clone()
    }

    /// Every attempt's ID a sink has reached, the first attempt's first.
    pub fn all(&self) -> Vec<String> {
        self.0.lock().unwrap().clone()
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
        assert_eq!(ids.all().len(), 3);
        assert_eq!(ids.get(3), third);
        assert_ne!(ids.get(2), third);
        assert_eq!(ids.all()[0], "first");
    }
}
