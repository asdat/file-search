//! In-memory file-name index with platform scanners and parallel search.
//!
//! ```no_run
//! use file_search_core::{platform_backend, QueryOptions, ScanOptions};
//!
//! let backend = platform_backend();
//! let (index, stats) = backend.scan("/home/me".as_ref(), &ScanOptions::default())?;
//! for id in index.search("report pdf", &QueryOptions::default())? {
//!     println!("{}", index.path(id).display());
//! }
//! # Ok::<(), file_search_core::Error>(())
//! ```

pub mod backend;
mod error;
pub mod index;
mod pathbytes;
pub mod scan;
pub mod search;
mod store;
pub mod synthetic;

pub use backend::{Backend, SharedIndex, WalkBackend, WatchHandle, WatchStats, platform_backend};
pub use error::{Error, Result};
pub use index::{EntryId, Index};
pub use scan::{ScanOptions, ScanStats};
pub use search::{Kind, Query, QueryOptions};
