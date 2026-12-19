//! The walk finds exactly what is on disk.

mod common;

use std::path::Path;

use file_search_core::{Backend, QueryOptions, ScanOptions, WalkBackend, synthetic};

fn check_tree(entries: usize) {
    let dir = tempfile::tempdir().unwrap();
    let root = file_search_core::scan::normalize_root(dir.path()).unwrap();
    let expected = synthetic::synthetic(&root, entries, 1234);
    synthetic::write_to_disk(&expected).unwrap();

    let (index, stats) = WalkBackend.scan(&root, &ScanOptions::default()).unwrap();
    eprintln!("{entries} entries: walk took {:?}", stats.elapsed);
    assert_eq!(stats.errors, 0);
    assert_eq!(index.live_count(), entries);
    assert_eq!(stats.dirs + stats.files, entries as u64);
    assert_eq!(
        common::relative_paths(&index),
        common::relative_paths(&expected)
    );
    for id in index.live_ids() {
        assert_eq!(
            index.is_dir(id),
            index.path(id).is_dir(),
            "{:?}",
            index.path(id)
        );
    }

    let hits = index.search("übersicht", &QueryOptions::default()).unwrap();
    let want = expected
        .search("übersicht", &QueryOptions::default())
        .unwrap();
    assert_eq!(hits.len(), want.len());
    assert!(!hits.is_empty());
}

#[test]
fn walk_matches_synthetic_tree() {
    check_tree(20_000);
}

/// About one million files on disk. Takes a minute and ~1 GB of metadata, so it is opt-in:
/// `cargo test --release -- --ignored million_files_on_disk`. Set FS_DISK_ENTRIES to change
/// the size.
#[test]
#[ignore]
fn million_files_on_disk() {
    let n = std::env::var("FS_DISK_ENTRIES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1_000_000);
    check_tree(n);
}

#[test]
fn excluded_dirs_are_listed_but_not_entered() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("keep/inner")).unwrap();
    std::fs::create_dir_all(dir.path().join("skip/inner")).unwrap();
    let root = file_search_core::scan::normalize_root(dir.path()).unwrap();
    let opts = ScanOptions {
        exclude: vec![root.join("skip")],
        ..ScanOptions::default()
    };
    let (index, _) = WalkBackend.scan(&root, &opts).unwrap();
    assert!(common::has(&index, &root.join("keep/inner")));
    assert!(common::has(&index, &root.join("skip")));
    assert!(!common::has(&index, &root.join("skip/inner")));
}

#[cfg(unix)]
#[test]
fn symlinks_are_not_followed() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("real")).unwrap();
    std::fs::write(dir.path().join("real/file"), b"").unwrap();
    std::os::unix::fs::symlink(dir.path().join("real"), dir.path().join("link")).unwrap();
    std::os::unix::fs::symlink(dir.path(), dir.path().join("real/loop")).unwrap();
    let (index, _) = WalkBackend
        .scan(dir.path(), &ScanOptions::default())
        .unwrap();
    let root = index.path(index.roots()[0]);
    let link = index.lookup_path(&root.join("link")).unwrap();
    assert!(!index.is_dir(link));
    assert_eq!(index.live_count(), 5); // root, real, real/file, real/loop, link
}

#[cfg(unix)]
#[test]
fn unreadable_dirs_are_counted() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let locked = dir.path().join("locked");
    std::fs::create_dir(&locked).unwrap();
    std::fs::write(locked.join("secret"), b"").unwrap();
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
    let readable = std::fs::read_dir(&locked).is_ok(); // true when running as root
    let (index, stats) = WalkBackend
        .scan(dir.path(), &ScanOptions::default())
        .unwrap();
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
    if !readable {
        assert_eq!(stats.errors, 1);
        assert_eq!(index.live_count(), 2);
    }
}

#[test]
fn scanning_a_file_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let f = dir.path().join("f");
    std::fs::write(&f, b"").unwrap();
    assert!(WalkBackend.scan(&f, &ScanOptions::default()).is_err());
    assert!(
        WalkBackend
            .scan(Path::new("/definitely/not/here"), &ScanOptions::default())
            .is_err()
    );
}
