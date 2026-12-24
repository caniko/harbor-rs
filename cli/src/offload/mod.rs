//! Remote Cargo offload client, source sync, configuration projection,
//! host-affinity nextest partitioning, artifact verification, and
//! container-side worker reconstruction.

pub mod artifacts;
pub mod cargo_config;
pub mod cli;
pub mod client;
#[cfg(unix)]
mod deadline;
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

/// Register before spawning so a fast exit or a parent-only signal is not lost.
#[cfg(target_os = "linux")]
struct ChildSignals(signal_hook::iterator::Signals);

#[cfg(target_os = "linux")]
impl ChildSignals {
    fn new() -> std::io::Result<Self> {
        use signal_hook::consts::{SIGCHLD, SIGINT, SIGTERM};
        signal_hook::iterator::Signals::new([SIGCHLD, SIGINT, SIGTERM]).map(Self)
    }

    fn wait(
        mut self,
        child: &mut std::process::Child,
        send: fn(rustix::process::Pid, rustix::process::Signal) -> rustix::io::Result<()>,
    ) -> std::io::Result<std::process::ExitStatus> {
        use rustix::process::{Pid, Signal};
        use signal_hook::consts::{SIGINT, SIGTERM};

        let pid = Pid::from_child(child);
        loop {
            if let Some(status) = child.try_wait()? {
                return Ok(status);
            }
            // SIGCHLD wakes us to recheck this child. Its PID cannot be
            // reused until we reap it, even if it exits during forwarding.
            for sig in self.0.wait() {
                let signal = match sig {
                    SIGINT => Signal::INT,
                    SIGTERM => Signal::TERM,
                    _ => continue,
                };
                if let Err(err) = send(pid, signal)
                    && err != rustix::io::Errno::SRCH
                {
                    return Err(err.into());
                }
            }
        }
    }
}
