//! Library surface for `harbor-rs` build and offload helpers.
//!
//! Exposes [`offload`] (including [`offload::worker`] for container-side
//! monotonic snapshot reconstruction and clean dev-shell setup) alongside the
//! `harbor-rs` CLI binary.

pub mod offload;
