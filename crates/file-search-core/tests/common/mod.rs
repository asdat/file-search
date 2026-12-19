#![allow(dead_code)]

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use file_search_core::{Index, SharedIndex};

/// Paths of all live entries relative to the index root.
pub fn relative_paths(ix: &Index) -> BTreeSet<PathBuf> {
    let root = ix.path(ix.roots()[0]);
    ix.live_ids()
        .filter(|&id| !ix.is_root(id))
        .map(|id| ix.path(id).strip_prefix(&root).unwrap().to_path_buf())
        .collect()
}

/// Polls until `cond` holds for the shared index or the timeout runs out.
pub fn wait_for(ix: &SharedIndex, what: &str, cond: impl Fn(&Index) -> bool) {
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(15) {
        if cond(&ix.read().unwrap()) {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("timed out waiting for: {what}");
}

pub fn has(ix: &Index, path: &Path) -> bool {
    ix.lookup_path(path).is_some()
}
