//! Leases: who may work on a session or an item, until when, and which
//! generation of owner that is.
//!
//! [`LeaseFence`] is the run's side of every lease. The two kinds differ only
//! in who renews it: a pulled lease is renewed by the work server's heartbeat
//! answers ([`crate::engine::worker::heartbeat`]), an owner lease by the
//! owner's own request. [`LeaseClaim::against`] decides what a request does to
//! the current lease.

mod claim;
mod fence;

pub use claim::{LeaseClaim, LeaseDecision};
pub use fence::{FenceReason, Fenced, LeaseFence};
