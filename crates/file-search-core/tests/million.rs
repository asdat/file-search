//! Search over a one-million-entry synthetic index agrees with a naive reference.

use std::path::Path;
use std::sync::OnceLock;
use std::time::Instant;

use file_search_core::index::fold;
use file_search_core::{Index, Kind, QueryOptions, synthetic};

const ENTRIES: usize = 1_000_000;

fn index() -> &'static Index {
    static IX: OnceLock<Index> = OnceLock::new();
    IX.get_or_init(|| synthetic::synthetic(Path::new("/m"), ENTRIES, 99))
}

fn naive(ix: &Index, query: &str, opts: &QueryOptions) -> Vec<u32> {
    let cs = opts.case_sensitive;
    let prep = |b: &[u8]| if cs { b.to_vec() } else { fold(b).into_owned() };
    let terms: Vec<(Vec<u8>, bool)> = query
        .split_whitespace()
        .map(|t| (prep(t.as_bytes()), t.contains('/')))
        .collect();
    ix.live_ids()
        .filter(|&id| match opts.kind {
            Kind::Any => true,
            Kind::Files => !ix.is_dir(id),
            Kind::Dirs => ix.is_dir(id),
        })
        .filter(|&id| {
            let name = prep(ix.name(id));
            // Queries use `/` on every platform, so compare against `/`-separated paths.
            let mut path = prep(&ix.path_bytes(id));
            if cfg!(windows) {
                path.iter_mut()
                    .filter(|b| **b == b'\\')
                    .for_each(|b| *b = b'/');
            }
            terms.iter().all(|(t, is_path)| {
                let hay = if *is_path { &path } else { &name };
                hay.windows(t.len()).any(|w| w == t.as_slice())
            })
        })
        .collect()
}

#[test]
fn substring_queries_match_reference() {
    let ix = index();
    assert_eq!(ix.live_count(), ENTRIES);
    let cases = [
        ("report", QueryOptions::default()),
        ("REPORT", QueryOptions::default()),
        (
            "Holiday",
            QueryOptions {
                case_sensitive: true,
                ..Default::default()
            },
        ),
        (
            "holiday",
            QueryOptions {
                case_sensitive: true,
                ..Default::default()
            },
        ),
        ("übersicht", QueryOptions::default()),
        ("СТАРТ .pdf", QueryOptions::default()),
        (
            "main 77",
            QueryOptions {
                kind: Kind::Files,
                ..Default::default()
            },
        ),
        (
            "data",
            QueryOptions {
                kind: Kind::Dirs,
                ..Default::default()
            },
        ),
        ("_99999", QueryOptions::default()),
        ("zzz-no-such-name", QueryOptions::default()),
        ("9.", QueryOptions::default()),
    ];
    for (q, opts) in cases {
        let t = Instant::now();
        let got = ix.search(q, &opts).unwrap();
        let took = t.elapsed();
        let want = naive(ix, q, &opts);
        assert_eq!(got, want, "query {q:?}");
        eprintln!("{q:?}: {} hits in {took:?}", got.len());
    }
}

#[test]
fn path_terms_match_reference() {
    let ix = index();
    // Take a real file from the middle of the tree whose parent name has no space, and
    // query "<parent>/ <extension>".
    let file = ix
        .live_ids()
        .filter(|&id| !ix.is_dir(id))
        .filter(|&id| {
            let p = ix.parent(id).unwrap();
            !ix.is_root(p) && !ix.name(p).contains(&b' ')
        })
        .nth(500)
        .unwrap();
    let parent = String::from_utf8_lossy(ix.name(ix.parent(file).unwrap())).into_owned();
    let name = String::from_utf8_lossy(ix.name(file)).into_owned();
    let ext = &name[name.rfind('.').unwrap()..];
    let q = format!("{parent}/ {ext}");
    let got = ix.search(&q, &QueryOptions::default()).unwrap();
    assert_eq!(got, naive(ix, &q, &QueryOptions::default()));
    assert!(!got.is_empty());
}

#[test]
fn regex_matches_reference() {
    let ix = index();
    let opts = QueryOptions {
        regex: true,
        ..Default::default()
    };
    let re = regex::bytes::RegexBuilder::new(r"^report[_ ].*\.(pdf|txt)$")
        .case_insensitive(true)
        .build()
        .unwrap();
    let got = ix.search(r"^report[_ ].*\.(pdf|txt)$", &opts).unwrap();
    let want: Vec<u32> = ix
        .live_ids()
        .filter(|&id| re.is_match(ix.name(id)))
        .collect();
    assert_eq!(got, want);
    assert!(!got.is_empty());
}

#[test]
fn save_and_load_million() {
    let ix = index();
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("m.fsidx");
    ix.save(&p).unwrap();
    let back = Index::load(&p).unwrap();
    assert_eq!(back.live_count(), ix.live_count());
    let q = QueryOptions::default();
    assert_eq!(
        back.search("invoice 12", &q).unwrap(),
        ix.search("invoice 12", &q).unwrap()
    );
}

#[test]
fn removals_and_renames_at_scale() {
    let mut ix = synthetic::synthetic(Path::new("/m"), 200_000, 5);
    ix.enable_lookup();
    let dirs: Vec<u32> = ix
        .live_ids()
        .filter(|&id| ix.is_dir(id) && !ix.is_root(id))
        .collect();
    let before = ix.live_count();
    let removed = ix.remove(dirs[10]);
    assert_eq!(ix.live_count(), before - removed);
    // Move a directory under another one and check every path below it still resolves.
    let (a, b) = (dirs[20], dirs[30]);
    if !ix.is_deleted(a) && !ix.is_deleted(b) && !ix.path(b).starts_with(ix.path(a)) {
        let moved = ix.rename(a, b, b"moved_here");
        for id in ix.live_ids().collect::<Vec<_>>() {
            let p = ix.path(id);
            assert_eq!(ix.lookup_path(&p), Some(id), "{p:?}");
        }
        assert!(ix.path(moved).starts_with(ix.path(b)));
    }
    let q = QueryOptions::default();
    assert_eq!(ix.search("report", &q).unwrap(), naive(&ix, "report", &q));
    ix.compact();
    assert_eq!(ix.search("report", &q).unwrap(), naive(&ix, "report", &q));
}
