//! Portable parallel directory walk.
//!
//! Each directory is read by one rayon task; the entry type comes from the directory listing
//! itself (`d_type` on Unix, the find data on Windows), so no file is `stat`ed. Children are
//! appended to the shared index under a short lock, one batch per directory, and each
//! subdirectory becomes a new task.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crate::error::{Error, Result};
use crate::index::{EntryId, Index};
use crate::pathbytes::os_to_bytes;

/// Options shared by every scanner.
#[derive(Clone, Debug)]
pub struct ScanOptions {
    /// Do not descend into directories on another file system (Unix only).
    pub one_file_system: bool,
    /// Directories that are listed but not descended into.
    pub exclude: Vec<PathBuf>,
    /// Worker threads for the walk; `None` uses rayon's global pool (one per core).
    pub threads: Option<usize>,
    /// Use the portable walk even where a faster platform method exists (Windows MFT).
    pub force_walk: bool,
}

impl Default for ScanOptions {
    fn default() -> Self {
        Self {
            one_file_system: false,
            exclude: default_excludes(),
            threads: None,
            force_walk: false,
        }
    }
}

/// Pseudo file systems that only make sense to skip when scanning from `/` on Linux.
pub fn default_excludes() -> Vec<PathBuf> {
    if cfg!(target_os = "linux") {
        ["/proc", "/sys", "/dev", "/run"]
            .iter()
            .map(PathBuf::from)
            .collect()
    } else {
        Vec::new()
    }
}

/// What a scan did.
#[derive(Clone, Debug, Default)]
pub struct ScanStats {
    pub dirs: u64,
    pub files: u64,
    /// Directories that could not be read (usually permission denied).
    pub errors: u64,
    pub elapsed: Duration,
    /// How the scan ran, for example `walk` or `ntfs-mft`.
    pub method: &'static str,
    /// Why a faster method was not used, if it was not.
    pub note: Option<String>,
}

struct Shared<'a> {
    index: Mutex<&'a mut Index>,
    opts: &'a ScanOptions,
    root_dev: Option<u64>,
    dirs: AtomicU64,
    files: AtomicU64,
    errors: AtomicU64,
}

#[cfg(unix)]
fn device_of(path: &Path) -> Option<u64> {
    use std::os::unix::fs::MetadataExt;
    std::fs::symlink_metadata(path).ok().map(|m| m.dev())
}

#[cfg(not(unix))]
fn device_of(_path: &Path) -> Option<u64> {
    None
}

/// Turns a user-supplied root into the absolute form the watchers report.
pub fn normalize_root(root: &Path) -> Result<PathBuf> {
    let meta = std::fs::metadata(root).map_err(|e| Error::io(root, e))?;
    if !meta.is_dir() {
        return Err(Error::Unsupported(format!(
            "{} is not a directory",
            root.display()
        )));
    }
    if cfg!(windows) {
        std::path::absolute(root).map_err(|e| Error::io(root, e))
    } else {
        // macOS FSEvents reports resolved paths (/private/var, not /var).
        std::fs::canonicalize(root).map_err(|e| Error::io(root, e))
    }
}

/// Scans `root` into a new index with the portable walk.
pub fn walk(root: &Path, opts: &ScanOptions) -> Result<(Index, ScanStats)> {
    let started = Instant::now();
    let root = normalize_root(root)?;
    let mut index = Index::with_capacity(64 * 1024, 20);
    let root_id = index.add_root(&root);
    let mut stats = walk_into(&mut index, root_id, &root, opts)?;
    stats.dirs += 1;
    stats.elapsed = started.elapsed();
    Ok((index, stats))
}

/// Walks `path` and adds everything below it as descendants of `dir`, which must already be
/// in the index.
pub fn walk_into(
    index: &mut Index,
    dir: EntryId,
    path: &Path,
    opts: &ScanOptions,
) -> Result<ScanStats> {
    let started = Instant::now();
    let shared = Shared {
        index: Mutex::new(index),
        opts,
        root_dev: if opts.one_file_system {
            device_of(path)
        } else {
            None
        },
        dirs: AtomicU64::new(0),
        files: AtomicU64::new(0),
        errors: AtomicU64::new(0),
    };
    let run = || rayon::scope(|s| visit(s, &shared, path.to_path_buf(), dir));
    match opts.threads {
        Some(n) => rayon::ThreadPoolBuilder::new()
            .num_threads(n)
            .build()
            .map_err(|e| Error::Unsupported(e.to_string()))?
            .install(run),
        None => run(),
    }
    Ok(ScanStats {
        dirs: shared.dirs.load(Ordering::Relaxed),
        files: shared.files.load(Ordering::Relaxed),
        errors: shared.errors.load(Ordering::Relaxed),
        elapsed: started.elapsed(),
        method: "walk",
        note: None,
    })
}

fn visit<'s>(scope: &rayon::Scope<'s>, shared: &'s Shared<'s>, path: PathBuf, dir: EntryId) {
    let read = match std::fs::read_dir(&path) {
        Ok(r) => r,
        Err(_) => {
            shared.errors.fetch_add(1, Ordering::Relaxed);
            return;
        }
    };
    let mut batch: Vec<(std::ffi::OsString, bool)> = Vec::new();
    for entry in read {
        let Ok(entry) = entry else {
            shared.errors.fetch_add(1, Ordering::Relaxed);
            continue;
        };
        // Symlinks are listed as files and never followed.
        let is_dir = entry.file_type().is_ok_and(|t| t.is_dir());
        batch.push((entry.file_name(), is_dir));
    }
    if batch.is_empty() {
        return;
    }
    let first = {
        let mut ix = shared.index.lock().unwrap();
        let first = ix.len() as EntryId;
        for (name, is_dir) in &batch {
            ix.add(dir, &os_to_bytes(name), *is_dir);
        }
        first
    };
    let total = batch.len() as u64;
    let mut n_dirs = 0;
    for (i, (name, is_dir)) in batch.into_iter().enumerate() {
        if !is_dir {
            continue;
        }
        n_dirs += 1;
        let child = path.join(&name);
        if shared.opts.exclude.contains(&child) {
            continue;
        }
        if let Some(dev) = shared.root_dev
            && device_of(&child) != Some(dev)
        {
            continue;
        }
        let id = first + i as EntryId;
        scope.spawn(move |s| visit(s, shared, child, id));
    }
    shared.dirs.fetch_add(n_dirs, Ordering::Relaxed);
    shared.files.fetch_add(total - n_dirs, Ordering::Relaxed);
}
