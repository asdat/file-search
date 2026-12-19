//! Live updates through the walk backend's watcher (FSEvents on macOS, inotify on Linux,
//! ReadDirectoryChangesW on Windows).

mod common;

use std::sync::{Arc, RwLock};

use common::{has, wait_for};
use file_search_core::{Backend, QueryOptions, ScanOptions, WalkBackend};

#[test]
fn watcher_follows_changes() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("old")).unwrap();
    std::fs::write(dir.path().join("old/kept.txt"), b"").unwrap();
    let (index, _) = WalkBackend
        .scan(dir.path(), &ScanOptions::default())
        .unwrap();
    let root = index.path(index.roots()[0]);
    let shared = Arc::new(RwLock::new(index));
    let handle = WalkBackend.watch(shared.clone()).unwrap();
    // FSEvents may deliver events from just before the stream started; let it settle.
    std::thread::sleep(std::time::Duration::from_millis(300));

    std::fs::write(root.join("new-file.log"), b"").unwrap();
    wait_for(&shared, "new file", |ix| {
        has(ix, &root.join("new-file.log"))
    });

    // A directory created with content at once (the watcher may see only the directory).
    std::fs::create_dir_all(root.join("tree/a/b")).unwrap();
    std::fs::write(root.join("tree/a/b/deep.rs"), b"").unwrap();
    wait_for(&shared, "deep file", |ix| {
        has(ix, &root.join("tree/a/b/deep.rs"))
    });

    std::fs::rename(root.join("old"), root.join("renamed")).unwrap();
    wait_for(&shared, "rename", |ix| {
        has(ix, &root.join("renamed/kept.txt")) && !has(ix, &root.join("old"))
    });

    std::fs::remove_dir_all(root.join("tree")).unwrap();
    wait_for(&shared, "removal", |ix| !has(ix, &root.join("tree")));
    std::fs::remove_file(root.join("new-file.log")).unwrap();
    wait_for(&shared, "file removal", |ix| {
        !has(ix, &root.join("new-file.log"))
    });

    let ix = shared.read().unwrap();
    let hits = ix.search("kept", &QueryOptions::default()).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(ix.path(hits[0]), root.join("renamed").join("kept.txt"));
    assert!(
        ix.search("deep", &QueryOptions::default())
            .unwrap()
            .is_empty()
    );
    assert!(
        handle
            .stats
            .events
            .load(std::sync::atomic::Ordering::Relaxed)
            > 0
    );
}
