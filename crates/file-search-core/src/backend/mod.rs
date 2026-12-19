//! Platform scanners behind one trait.
//!
//! * [`WalkBackend`]: parallel directory walk plus the platform's change notifications through
//!   the `notify` crate: FSEvents on macOS, inotify on Linux, ReadDirectoryChangesW on Windows.
//! * `NtfsBackend` (Windows only): reads the NTFS master file table through the change journal
//!   (`FSCTL_ENUM_USN_DATA`) and follows the journal (`FSCTL_READ_USN_JOURNAL`) for updates.
//!   Falls back to the walk when the volume is not NTFS or the process is not elevated.

use std::path::Path;
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, RwLock};

use crate::error::Result;
use crate::index::Index;
use crate::scan::{ScanOptions, ScanStats};

mod watch;
#[cfg(windows)]
mod windows;

pub use watch::WalkBackend;
#[cfg(windows)]
pub use windows::NtfsBackend;

/// An index shared between the searcher and a watcher that keeps it up to date.
pub type SharedIndex = Arc<RwLock<Index>>;

/// Counters a running watcher updates.
#[derive(Debug, Default)]
pub struct WatchStats {
    /// Change notifications received.
    pub events: AtomicU64,
    /// Entries added or removed in the index because of them.
    pub changes: AtomicU64,
    /// Notifications that could not be applied.
    pub errors: AtomicU64,
}

/// Keeps a watcher running; dropping it stops the watcher.
pub struct WatchHandle {
    pub stats: Arc<WatchStats>,
    _guard: Box<dyn Send>,
}

impl WatchHandle {
    pub(crate) fn new(stats: Arc<WatchStats>, guard: impl Send + 'static) -> Self {
        Self {
            stats,
            _guard: Box::new(guard),
        }
    }
}

/// A way to build an index for a directory and keep it current.
pub trait Backend: Send + Sync {
    /// Short name of the backend, for reports.
    fn name(&self) -> &'static str;

    /// Builds an index of everything under `root`.
    fn scan(&self, root: &Path, opts: &ScanOptions) -> Result<(Index, ScanStats)>;

    /// Starts applying file system changes under the index roots to `index`.
    fn watch(&self, index: SharedIndex) -> Result<WatchHandle>;
}

/// The preferred backend for this platform.
pub fn platform_backend() -> Box<dyn Backend> {
    #[cfg(windows)]
    {
        Box::new(NtfsBackend)
    }
    #[cfg(not(windows))]
    {
        Box::new(WalkBackend)
    }
}
