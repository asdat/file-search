//! Parallel search over the index.
//!
//! A plain query is split on whitespace into terms that must all match. The first term that
//! names a file (no path separator in it) is found by one `memchr::memmem` pass over the whole
//! name buffer, cut into chunks that run on all cores; the other terms are checked only for
//! those hits. Terms with a path separator are matched against the full path. A regex query is
//! matched against every name in parallel.

use memchr::memmem;
use rayon::prelude::*;
use regex::bytes::{Regex, RegexBuilder};

use crate::error::Result;
use crate::index::{Entry, EntryId, FLAG_DELETED, FLAG_DIR, Index, fold};

/// Which kinds of entries a query returns.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Kind {
    #[default]
    Any,
    Files,
    Dirs,
}

impl Kind {
    fn accepts(self, flags: u8) -> bool {
        match self {
            Kind::Any => true,
            Kind::Files => flags & FLAG_DIR == 0,
            Kind::Dirs => flags & FLAG_DIR != 0,
        }
    }
}

/// How a query string is interpreted.
#[derive(Clone, Debug, Default)]
pub struct QueryOptions {
    pub case_sensitive: bool,
    pub regex: bool,
    pub kind: Kind,
}

/// A compiled query, reusable across searches.
pub struct Query {
    matcher: Matcher,
    case_sensitive: bool,
    kind: Kind,
}

#[allow(clippy::large_enum_variant)] // one per query
enum Matcher {
    All,
    Terms {
        primary: Option<memmem::Finder<'static>>,
        names: Vec<memmem::Finder<'static>>,
        paths: Vec<memmem::Finder<'static>>,
    },
    Regex(Regex),
}

fn is_separator(c: char) -> bool {
    c == '/' || (cfg!(windows) && c == '\\')
}

impl Query {
    pub fn new(text: &str, opts: &QueryOptions) -> Result<Self> {
        let matcher = if opts.regex {
            Matcher::Regex(
                RegexBuilder::new(text)
                    .case_insensitive(!opts.case_sensitive)
                    .build()?,
            )
        } else {
            let prepare = |t: &str| -> Vec<u8> {
                if opts.case_sensitive {
                    t.as_bytes().to_vec()
                } else {
                    fold(t.as_bytes()).into_owned()
                }
            };
            let mut names = Vec::new();
            let mut paths = Vec::new();
            for term in text.split_whitespace() {
                let finder = memmem::Finder::new(&prepare(term)).into_owned();
                if term.chars().any(is_separator) {
                    paths.push(finder);
                } else {
                    names.push(finder);
                }
            }
            if names.is_empty() && paths.is_empty() {
                Matcher::All
            } else {
                let primary = if names.is_empty() {
                    None
                } else {
                    Some(names.remove(0))
                };
                Matcher::Terms {
                    primary,
                    names,
                    paths,
                }
            }
        };
        Ok(Self {
            matcher,
            case_sensitive: opts.case_sensitive,
            kind: opts.kind,
        })
    }
}

impl Index {
    /// Compiles and runs a query. Returns matching ids in index order.
    pub fn search(&self, text: &str, opts: &QueryOptions) -> Result<Vec<EntryId>> {
        Ok(self.run(&Query::new(text, opts)?))
    }

    /// Runs a compiled query. Returns matching ids in index order.
    pub fn run(&self, q: &Query) -> Vec<EntryId> {
        match &q.matcher {
            Matcher::All => self.filter_all(|_, e| q.kind.accepts(e.flags)),
            Matcher::Regex(re) => {
                self.filter_all(|id, e| q.kind.accepts(e.flags) && re.is_match(self.name(id)))
            }
            Matcher::Terms {
                primary: None,
                names,
                paths,
            } => self.filter_all(|id, e| {
                q.kind.accepts(e.flags) && self.check_terms(id, q.case_sensitive, names, paths)
            }),
            Matcher::Terms {
                primary: Some(first),
                names,
                paths,
            } => self.scan_buffer(first, q, names, paths),
        }
    }

    fn check_terms(
        &self,
        id: EntryId,
        case_sensitive: bool,
        names: &[memmem::Finder<'static>],
        paths: &[memmem::Finder<'static>],
    ) -> bool {
        let name = if case_sensitive {
            self.name(id)
        } else {
            self.folded_name(id)
        };
        if !names.iter().all(|f| f.find(name).is_some()) {
            return false;
        }
        if paths.is_empty() {
            return true;
        }
        let path = self.path_bytes(id);
        let path = if case_sensitive {
            path
        } else {
            fold(&path).into_owned()
        };
        let path = normalize_separators(path);
        paths.iter().all(|f| f.find(&path).is_some())
    }

    /// Visits every live entry in parallel and keeps those `keep` accepts.
    fn filter_all(&self, keep: impl Fn(EntryId, &Entry) -> bool + Sync) -> Vec<EntryId> {
        const CHUNK: usize = 16 * 1024;
        let parts: Vec<Vec<EntryId>> = self
            .entries
            .par_chunks(CHUNK)
            .enumerate()
            .map(|(c, chunk)| {
                let base = (c * CHUNK) as EntryId;
                chunk
                    .iter()
                    .enumerate()
                    .filter(|(_, e)| e.flags & FLAG_DELETED == 0)
                    .map(|(i, e)| (base + i as EntryId, e))
                    .filter(|(id, e)| keep(*id, e))
                    .map(|(id, _)| id)
                    .collect()
            })
            .collect();
        parts.concat()
    }

    /// Finds `first` in the whole name buffer with one SIMD pass per chunk and maps each hit
    /// back to its entry.
    fn scan_buffer(
        &self,
        first: &memmem::Finder<'static>,
        q: &Query,
        names: &[memmem::Finder<'static>],
        paths: &[memmem::Finder<'static>],
    ) -> Vec<EntryId> {
        let n = self.entries.len();
        if n == 0 {
            return Vec::new();
        }
        let (buf, off): (&[u8], fn(&Entry) -> u32) = if q.case_sensitive {
            (&self.names, |e| e.name_off)
        } else {
            (&self.folded, |e| e.folded_off)
        };
        let chunks = (rayon::current_num_threads() * 8)
            .min(n.div_ceil(4096))
            .max(1);
        let parts: Vec<Vec<EntryId>> = (0..chunks)
            .into_par_iter()
            .map(|c| {
                let start_id = c * n / chunks;
                let end_id = (c + 1) * n / chunks;
                if start_id == end_id {
                    return Vec::new();
                }
                let start = off(&self.entries[start_id]) as usize;
                let end = if end_id == n {
                    buf.len()
                } else {
                    off(&self.entries[end_id]) as usize
                };
                let ents = &self.entries[start_id..end_id];
                let mut out = Vec::new();
                let mut cursor = 0usize;
                let mut last = usize::MAX;
                for hit in first.find_iter(&buf[start..end]) {
                    let abs = (start + hit) as u32;
                    // Last entry whose name starts at or before the hit.
                    let local = cursor + ents[cursor..].partition_point(|e| off(e) <= abs) - 1;
                    cursor = local;
                    if local == last {
                        continue;
                    }
                    last = local;
                    let e = &ents[local];
                    let id = (start_id + local) as EntryId;
                    if e.flags & FLAG_DELETED == 0
                        && q.kind.accepts(e.flags)
                        && self.check_terms(id, q.case_sensitive, names, paths)
                    {
                        out.push(id);
                    }
                }
                out
            })
            .collect();
        parts.concat()
    }
}

/// Lets queries use `/` as a separator on Windows too.
fn normalize_separators(mut path: Vec<u8>) -> Vec<u8> {
    if cfg!(windows) {
        for b in &mut path {
            if *b == b'\\' {
                *b = b'/';
            }
        }
    }
    path
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn sample() -> Index {
        let mut ix = Index::new();
        let root = ix.add_root(Path::new("/r"));
        let src = ix.add(root, b"src", true);
        ix.add(src, b"main.rs", false);
        ix.add(src, b"Main_Test.rs", false);
        let docs = ix.add(root, b"docs", true);
        ix.add(docs, b"manual.pdf", false);
        ix.add(docs, b"mainmain", false);
        ix
    }

    fn names(ix: &Index, ids: &[EntryId]) -> Vec<String> {
        ids.iter()
            .map(|&id| String::from_utf8_lossy(ix.name(id)).into_owned())
            .collect()
    }

    #[test]
    fn substring_case_insensitive_by_default() {
        let ix = sample();
        let ids = ix.search("main", &QueryOptions::default()).unwrap();
        assert_eq!(names(&ix, &ids), ["main.rs", "Main_Test.rs", "mainmain"]);
    }

    #[test]
    fn case_sensitive() {
        let ix = sample();
        let opts = QueryOptions {
            case_sensitive: true,
            ..Default::default()
        };
        let ids = ix.search("Main", &opts).unwrap();
        assert_eq!(names(&ix, &ids), ["Main_Test.rs"]);
    }

    #[test]
    fn terms_and_paths() {
        let ix = sample();
        let o = QueryOptions::default();
        assert_eq!(
            names(&ix, &ix.search("main .rs", &o).unwrap()),
            ["main.rs", "Main_Test.rs"]
        );
        assert_eq!(
            names(&ix, &ix.search("docs/ main", &o).unwrap()),
            ["mainmain"]
        );
        assert_eq!(
            names(&ix, &ix.search("src/", &o).unwrap()),
            ["main.rs", "Main_Test.rs"]
        );
    }

    #[test]
    fn kinds_and_empty_query() {
        let ix = sample();
        let dirs = QueryOptions {
            kind: Kind::Dirs,
            ..Default::default()
        };
        assert_eq!(
            names(&ix, &ix.search("", &dirs).unwrap()),
            ["/r", "src", "docs"]
        );
        let files = QueryOptions {
            kind: Kind::Files,
            ..Default::default()
        };
        assert_eq!(ix.search("  ", &files).unwrap().len(), 4);
    }

    #[test]
    fn regex() {
        let ix = sample();
        let opts = QueryOptions {
            regex: true,
            ..Default::default()
        };
        assert_eq!(
            names(&ix, &ix.search(r"^main\.", &opts).unwrap()),
            ["main.rs"]
        );
        assert!(ix.search("(", &opts).is_err());
    }

    #[test]
    fn removed_entries_are_skipped() {
        let mut ix = sample();
        let id = ix.search("manual", &QueryOptions::default()).unwrap()[0];
        ix.remove(ix.parent(id).unwrap());
        assert!(
            ix.search("manual", &QueryOptions::default())
                .unwrap()
                .is_empty()
        );
        assert!(
            ix.search("mainmain", &QueryOptions::default())
                .unwrap()
                .is_empty()
        );
    }
}
