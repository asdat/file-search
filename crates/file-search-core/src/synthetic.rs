//! Deterministic synthetic trees for tests and benchmarks, in memory or written to disk.

use std::path::Path;

use crate::error::{Error, Result};
use crate::index::{EntryId, Index};

const WORDS: &[&str] = &[
    "report",
    "invoice",
    "photo",
    "Holiday",
    "draft",
    "final",
    "budget",
    "notes",
    "Readme",
    "config",
    "backup",
    "music",
    "track",
    "video",
    "scan",
    "letter",
    "contract",
    "summary",
    "data",
    "export",
    "image",
    "screenshot",
    "build",
    "release",
    "test",
    "module",
    "index",
    "Main",
    "lib",
    "utils",
    "client",
    "server",
    "старт",
    "Übersicht",
    "日本語",
    "café",
];
const EXTS: &[&str] = &[
    "txt", "pdf", "jpg", "png", "rs", "md", "json", "mp3", "mp4", "docx", "xlsx", "zip", "log",
];

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        // xorshift64*
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

/// Builds an index of exactly `entries` entries (the root included) under `root`: about one
/// directory per 12 entries, up to 30 levels deep, with mixed-case and non-ASCII names.
/// The same `seed` always gives the same tree.
pub fn synthetic(root: &Path, entries: usize, seed: u64) -> Index {
    let mut rng = Rng(seed | 1);
    let mut ix = Index::with_capacity(entries, 20);
    let root_id = ix.add_root(root);
    let mut dirs: Vec<(EntryId, u8)> = vec![(root_id, 0)];
    let mut name = String::with_capacity(64);
    for i in 1..entries {
        // Prefer recent directories so the tree gets deep as well as wide.
        let pick = if rng.below(4) == 0 {
            rng.below(dirs.len())
        } else {
            dirs.len() - 1 - rng.below(dirs.len().min(64))
        };
        let (parent, depth) = dirs[pick];
        let is_dir = depth < 30 && rng.below(12) == 0;
        name.clear();
        name.push_str(WORDS[rng.below(WORDS.len())]);
        name.push(['_', '-', ' ', '.'][rng.below(4)]);
        name.push_str(WORDS[rng.below(WORDS.len())]);
        // The index makes every name unique, so a directory never holds two equal names.
        name.push_str(&format!("_{i}"));
        if !is_dir {
            name.push('.');
            name.push_str(EXTS[rng.below(EXTS.len())]);
        }
        let id = ix.add(parent, name.as_bytes(), is_dir);
        if is_dir {
            dirs.push((id, depth + 1));
        }
    }
    ix
}

/// Creates the files and directories of a synthetic index on disk. The index root must be
/// an existing, empty directory.
pub fn write_to_disk(ix: &Index) -> Result<()> {
    // Parents always come before children in a synthetic index, so one pass in id order works.
    for id in ix.live_ids() {
        if ix.is_root(id) {
            continue;
        }
        let path = ix.path(id);
        let res = if ix.is_dir(id) {
            std::fs::create_dir(&path)
        } else {
            std::fs::File::create(&path).map(drop)
        };
        res.map_err(|e| Error::io(&path, e))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deterministic_and_sized() {
        let a = synthetic(Path::new("/s"), 5000, 7);
        let b = synthetic(Path::new("/s"), 5000, 7);
        assert_eq!(a.len(), 5000);
        let pa: Vec<_> = a.live_ids().map(|i| a.path(i)).collect();
        let pb: Vec<_> = b.live_ids().map(|i| b.path(i)).collect();
        assert_eq!(pa, pb);
        let dirs = a.live_ids().filter(|&i| a.is_dir(i)).count();
        assert!(dirs > 200 && dirs < 800, "{dirs} directories");
    }
}
