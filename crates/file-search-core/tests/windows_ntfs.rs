//! NTFS master file table scan and change journal updates. Needs an elevated process on an
//! NTFS volume; GitHub's Windows runners are both. Elsewhere the test only checks the
//! fallback.
#![cfg(windows)]

mod common;

use std::sync::{Arc, RwLock};

use common::{has, wait_for};
use file_search_core::backend::NtfsBackend;
use file_search_core::{Backend, QueryOptions, ScanOptions, WalkBackend};

fn in_ci() -> bool {
    std::env::var_os("CI").is_some()
}

#[test]
fn mft_scan_matches_walk() {
    let dir = tempfile::tempdir().unwrap();
    let root = file_search_core::scan::normalize_root(dir.path()).unwrap();
    let expected = file_search_core::synthetic::synthetic(&root, 5_000, 77);
    file_search_core::synthetic::write_to_disk(&expected).unwrap();

    let (mft, stats) = NtfsBackend.scan(&root, &ScanOptions::default()).unwrap();
    eprintln!(
        "method {} note {:?} in {:?}",
        stats.method, stats.note, stats.elapsed
    );
    if in_ci() {
        assert_eq!(stats.method, "ntfs-mft", "{:?}", stats.note);
    }
    let (walk, _) = WalkBackend.scan(&root, &ScanOptions::default()).unwrap();
    assert_eq!(common::relative_paths(&mft), common::relative_paths(&walk));
    assert_eq!(
        common::relative_paths(&mft),
        common::relative_paths(&expected)
    );
}

#[test]
fn journal_follows_changes() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("old")).unwrap();
    std::fs::write(dir.path().join("old").join("kept.txt"), b"").unwrap();
    let (index, stats) = NtfsBackend
        .scan(dir.path(), &ScanOptions::default())
        .unwrap();
    if stats.method != "ntfs-mft" {
        assert!(!in_ci(), "MFT scan unavailable in CI: {:?}", stats.note);
        eprintln!("skipping: {:?}", stats.note);
        return;
    }
    let root = index.path(index.roots()[0]);
    let shared = Arc::new(RwLock::new(index));
    let _handle = NtfsBackend.watch(shared.clone()).unwrap();

    std::fs::write(root.join("new-file.log"), b"").unwrap();
    wait_for(&shared, "new file", |ix| {
        has(ix, &root.join("new-file.log"))
    });
    std::fs::create_dir_all(root.join("tree").join("a")).unwrap();
    std::fs::write(root.join("tree").join("a").join("deep.rs"), b"").unwrap();
    wait_for(&shared, "deep file", |ix| {
        has(ix, &root.join("tree").join("a").join("deep.rs"))
    });
    std::fs::rename(root.join("old"), root.join("renamed")).unwrap();
    wait_for(&shared, "rename", |ix| {
        has(ix, &root.join("renamed").join("kept.txt")) && !has(ix, &root.join("old"))
    });
    std::fs::remove_dir_all(root.join("tree")).unwrap();
    wait_for(&shared, "removal", |ix| !has(ix, &root.join("tree")));

    let ix = shared.read().unwrap();
    let hits = ix.search("kept", &QueryOptions::default()).unwrap();
    assert_eq!(hits.len(), 1);
}

#[test]
#[ignore]
fn whole_system_volume() {
    let (ix, stats) = NtfsBackend
        .scan("C:\\".as_ref(), &ScanOptions::default())
        .unwrap();
    eprintln!(
        "C:\\ {} entries in {:?} via {} ({:?})",
        ix.live_count(),
        stats.elapsed,
        stats.method,
        stats.note
    );
    if in_ci() {
        assert_eq!(stats.method, "ntfs-mft");
    }
    let t = std::time::Instant::now();
    let hits = ix.search("notepad.exe", &QueryOptions::default()).unwrap();
    eprintln!("notepad.exe: {} hits in {:?}", hits.len(), t.elapsed());
    assert!(!hits.is_empty());
}
