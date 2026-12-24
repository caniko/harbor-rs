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

#[cfg(target_os = "linux")]
struct SignalGuards(Vec<signal_hook::SigId>);

#[cfg(target_os = "linux")]
impl SignalGuards {
    fn install(flag: &std::sync::Arc<std::sync::atomic::AtomicBool>) -> std::io::Result<Self> {
        let mut guards = Self(Vec::with_capacity(2));
        for sig in [signal_hook::consts::SIGINT, signal_hook::consts::SIGTERM] {
            guards.0.push(signal_hook::flag::register(
                sig,
                std::sync::Arc::clone(flag),
            )?);
        }
        Ok(guards)
    }
}

#[cfg(target_os = "linux")]
impl Drop for SignalGuards {
    fn drop(&mut self) {
        for id in self.0.drain(..) {
            signal_hook::low_level::unregister(id);
        }
    }
}
