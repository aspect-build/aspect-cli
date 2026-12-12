//! Compact execution logs compared and summarized: what `aspect execlog`
//! reports. [`index`] reads one log into tables; [`diff`] explains what
//! moved between two; [`summary`] describes one.

pub mod diff;
pub mod index;
pub mod summary;
