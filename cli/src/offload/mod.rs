//! Remote Cargo offload client, source sync, configuration projection,
//! host-affinity nextest partitioning, artifact verification, and
//! container-side worker reconstruction.

pub mod artifacts;
pub mod cargo_config;
pub mod cli;
pub mod client;
pub mod descriptor;
pub mod diagnostics;
pub mod local;
pub mod nextest;
pub mod policy;
pub mod snapshot;
pub mod wire;
pub mod worker;
