//! The daemon singleton lease.
use crate::{HostName, Result};

/// What a store keeps alive for a lease: dropping it releases the lease.
pub trait LeaseGuard: Send {
    /// Records that the holder is alive at `at`.
    fn heartbeat(&mut self, at: u64) -> Result<()>;
}

/// The daemon singleton (`aswap_daemon`): held until dropped. Only one
/// lease exists per store at a time, across processes.
pub struct DaemonLease {
    host: HostName,
    pid: u32,
    started_at: u64,
    guard: Box<dyn LeaseGuard>,
}

impl DaemonLease {
    /// A lease kept alive by `guard`; for store implementations.
    pub fn new(host: HostName, pid: u32, started_at: u64, guard: Box<dyn LeaseGuard>) -> Self {
        Self {
            host,
            pid,
            started_at,
            guard,
        }
    }
    pub fn host(&self) -> &HostName {
        &self.host
    }
    pub fn pid(&self) -> u32 {
        self.pid
    }
    pub fn started_at(&self) -> u64 {
        self.started_at
    }
    /// Records that the holder is alive now.
    pub fn heartbeat(&mut self) -> Result<()> {
        self.guard.heartbeat(crate::now())
    }
}

impl std::fmt::Debug for DaemonLease {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DaemonLease")
            .field("host", &self.host)
            .field("pid", &self.pid)
            .field("started_at", &self.started_at)
            .finish_non_exhaustive()
    }
}
