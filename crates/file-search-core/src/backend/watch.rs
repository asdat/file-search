//! Walk plus `notify` (FSEvents on macOS, inotify on Linux).
//!
//! Notifications are treated as hints: for each reported path the index is reconciled with
//! what is on disk now. A path that is gone is removed with everything below it; a new path is
//! added, and a new directory is walked. This also covers renames, which FSEvents reports as
//! two unrelated paths.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use notify::{RecursiveMode, Watcher};

use super::{Backend, SharedIndex, WatchHandle, WatchStats};
use crate::error::Result;
use crate::index::Index;
use crate::pathbytes::os_to_bytes;
use crate::scan::{self, ScanOptions, ScanStats};

/// Parallel directory walk with FSEvents (macOS), inotify (Linux) or ReadDirectoryChangesW
/// (Windows) for updates.
#[derive(Clone, Copy, Debug, Default)]
pub struct WalkBackend;

impl Backend for WalkBackend {
    fn name(&self) -> &'static str {
        if cfg!(target_os = "macos") {
            "walk+fsevents"
        } else if cfg!(target_os = "linux") {
            "walk+inotify"
        } else {
            "walk+notify"
        }
    }

    fn scan(&self, root: &Path, opts: &ScanOptions) -> Result<(Index, ScanStats)> {
        scan::walk(root, opts)
    }

    fn watch(&self, index: SharedIndex) -> Result<WatchHandle> {
        watch_paths(index)
    }
}

/// Watches every root of the index with the platform's recommended `notify` watcher.
pub(crate) fn watch_paths(index: SharedIndex) -> Result<WatchHandle> {
    let roots: Vec<_> = {
        let mut ix = index.write().unwrap();
        ix.enable_lookup();
        ix.roots().iter().map(|&r| ix.path(r)).collect()
    };
    let stats = Arc::new(WatchStats::default());
    let cb_stats = stats.clone();
    let mut watcher = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
        cb_stats.events.fetch_add(1, Ordering::Relaxed);
        let event = match res {
            Ok(e) => e,
            Err(_) => {
                cb_stats.errors.fetch_add(1, Ordering::Relaxed);
                return;
            }
        };
        let mut ix = index.write().unwrap();
        let rescan = event.need_rescan();
        let mut changes = 0;
        if rescan && event.paths.is_empty() {
            let roots: Vec<_> = ix.roots().iter().map(|&r| ix.path(r)).collect();
            for r in roots {
                changes += reconcile(&mut ix, &r, true);
            }
        }
        for path in &event.paths {
            changes += reconcile(&mut ix, path, rescan);
        }
        cb_stats
            .changes
            .fetch_add(changes as u64, Ordering::Relaxed);
    })?;
    for root in &roots {
        watcher.watch(root, RecursiveMode::Recursive)?;
    }
    Ok(WatchHandle::new(stats, watcher))
}

/// Brings the index in line with the disk for one path. With `rescan`, an existing directory
/// is re-walked. Returns the number of entries added or removed.
pub fn reconcile(ix: &mut Index, path: &Path, rescan: bool) -> usize {
    let Some((root, _)) = ix.root_for(path) else {
        return 0;
    };
    let existing = ix.lookup_path(path);
    let meta = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(_) => {
            return match existing {
                Some(id) if id != root => ix.remove(id),
                _ => 0,
            };
        }
    };
    let is_dir = meta.is_dir();
    match existing {
        Some(id) if ix.is_dir(id) == is_dir && !(rescan && is_dir) => 0,
        Some(id) if id == root => {
            // Rescan of a root: drop its children and walk again.
            let children: Vec<_> = ix
                .live_ids()
                .filter(|&c| ix.parent(c) == Some(id))
                .collect();
            let removed: usize = children.into_iter().map(|c| ix.remove(c)).sum();
            let stats = scan::walk_into(ix, id, path, &ScanOptions::default()).unwrap_or_default();
            removed + (stats.dirs + stats.files) as usize
        }
        Some(id) => ix.remove(id) + add_path(ix, path, is_dir),
        None => add_path(ix, path, is_dir),
    }
}

fn add_path(ix: &mut Index, path: &Path, is_dir: bool) -> usize {
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        return 0;
    };
    let mut added = 0;
    let parent_id = match ix.lookup_path(parent) {
        Some(p) => p,
        None => {
            // The parent appeared too and its own event has not arrived yet.
            if ix.root_for(parent).is_none() || !parent.is_dir() {
                return 0;
            }
            added += add_path(ix, parent, true);
            // Adding the parent walked it, so the path may be there now.
            if ix.lookup_path(path).is_some() {
                return added;
            }
            match ix.lookup_path(parent) {
                Some(p) => p,
                None => return added,
            }
        }
    };
    if !ix.is_dir(parent_id) {
        return added;
    }
    let id = ix.add(parent_id, &os_to_bytes(name), is_dir);
    added += 1;
    if is_dir {
        let stats = scan::walk_into(ix, id, path, &ScanOptions::default()).unwrap_or_default();
        added += (stats.dirs + stats.files) as usize;
    }
    added
}
