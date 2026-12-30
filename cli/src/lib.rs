//! Library surface for `harbor-rs` build and offload helpers.
//!
//! Exposes [`offload`] (including [`offload::worker`] for container-side
//! monotonic snapshot reconstruction and clean dev-shell setup) alongside the
//! `harbor-rs` CLI binary.

// Shared broker fixtures use the same imports in unit and integration tests.
#[cfg(test)]
extern crate self as harbor_rs;

pub mod offload;
