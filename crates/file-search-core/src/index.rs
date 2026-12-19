//! The in-memory index: every file name lives in one byte buffer, every entry points at its
//! parent, and full paths are rebuilt on demand by walking the parent chain.

use std::borrow::Cow;
use std::hash::BuildHasher;
use std::path::{Component, Path, PathBuf};

use hashbrown::{DefaultHashBuilder, HashTable};

use crate::pathbytes::{SEPARATOR, bytes_to_path, os_to_bytes};

/// Position of an entry in the index. Ids are never reused: a removed entry keeps its id and is
/// only marked as deleted.
pub type EntryId = u32;

/// Parent value of a root entry.
pub const NO_PARENT: EntryId = u32::MAX;

pub(crate) const FLAG_DIR: u8 = 1;
pub(crate) const FLAG_DELETED: u8 = 2;

/// One indexed file or directory. Names are stored twice, as given and case-folded, each copy
/// followed by a zero byte so a substring search over the whole buffer never matches across
/// two names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Entry {
    pub(crate) name_off: u32,
    pub(crate) folded_off: u32,
    pub(crate) parent: EntryId,
    pub(crate) name_len: u16,
    pub(crate) folded_len: u16,
    pub(crate) flags: u8,
}

/// File-name index for one or more root directories.
///
/// Invariant used by the search: entries are stored in the order their names were appended,
/// so `name_off` and `folded_off` grow with the id.
#[derive(Default)]
pub struct Index {
    pub(crate) entries: Vec<Entry>,
    pub(crate) names: Vec<u8>,
    pub(crate) folded: Vec<u8>,
    pub(crate) roots: Vec<EntryId>,
    live: usize,
    lookup: Option<HashTable<EntryId>>,
    hasher: DefaultHashBuilder,
    /// Platform file ids (NTFS file reference numbers) by entry id; empty when unused.
    pub(crate) file_ids: Vec<u64>,
    /// NTFS change journal id and the first change not yet applied; `None` elsewhere.
    pub(crate) journal: Option<(u64, i64)>,
}

/// Case-folds a name for case-insensitive search: full Unicode lower case for UTF-8 names,
/// ASCII lower case for anything else.
pub fn fold(name: &[u8]) -> Cow<'_, [u8]> {
    if name.is_ascii() {
        if name.iter().any(u8::is_ascii_uppercase) {
            Cow::Owned(name.to_ascii_lowercase())
        } else {
            Cow::Borrowed(name)
        }
    } else {
        match std::str::from_utf8(name) {
            Ok(s) => Cow::Owned(s.to_lowercase().into_bytes()),
            Err(_) => Cow::Owned(name.to_ascii_lowercase()),
        }
    }
}

fn to_u32(n: usize, what: &str) -> u32 {
    u32::try_from(n).unwrap_or_else(|_| panic!("index too large: {what} exceeds 4 GiB"))
}

fn to_u16(n: usize) -> u16 {
    u16::try_from(n).unwrap_or_else(|_| panic!("name longer than 65535 bytes"))
}

impl Index {
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates an index with room for about `entries` entries of `avg_name` bytes.
    pub fn with_capacity(entries: usize, avg_name: usize) -> Self {
        let mut index = Self::default();
        index.entries.reserve(entries);
        index.names.reserve(entries * (avg_name + 1));
        index.folded.reserve(entries * (avg_name + 1));
        index
    }

    fn push(&mut self, parent: EntryId, name: &[u8], flags: u8) -> EntryId {
        debug_assert!(!name.contains(&0), "names cannot contain a zero byte");
        let id = to_u32(self.entries.len(), "entry count");
        assert!(id != NO_PARENT, "index full");
        let name_off = to_u32(self.names.len(), "name buffer");
        self.names.extend_from_slice(name);
        self.names.push(0);
        let folded_name = fold(name);
        let folded_off = to_u32(self.folded.len(), "folded buffer");
        self.folded.extend_from_slice(&folded_name);
        self.folded.push(0);
        self.entries.push(Entry {
            name_off,
            folded_off,
            parent,
            name_len: to_u16(name.len()),
            folded_len: to_u16(folded_name.len()),
            flags,
        });
        self.live += 1;
        if !self.file_ids.is_empty() {
            self.file_ids.push(0);
        }
        if self.lookup.is_some() {
            self.lookup_insert(id);
        }
        id
    }

    /// Adds a root directory; `path` is stored whole as the root's name.
    pub fn add_root(&mut self, path: &Path) -> EntryId {
        let bytes = os_to_bytes(path.as_os_str());
        let id = self.push(NO_PARENT, &bytes, FLAG_DIR);
        self.roots.push(id);
        id
    }

    /// Adds `name` as a child of `parent`.
    pub fn add(&mut self, parent: EntryId, name: &[u8], is_dir: bool) -> EntryId {
        debug_assert!((parent as usize) < self.entries.len());
        self.push(parent, name, if is_dir { FLAG_DIR } else { 0 })
    }

    /// Number of id slots, including removed entries.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.live == 0
    }

    /// Number of entries that are not removed.
    pub fn live_count(&self) -> usize {
        self.live
    }

    pub fn roots(&self) -> &[EntryId] {
        &self.roots
    }

    pub fn name(&self, id: EntryId) -> &[u8] {
        let e = &self.entries[id as usize];
        &self.names[e.name_off as usize..e.name_off as usize + e.name_len as usize]
    }

    pub(crate) fn folded_name(&self, id: EntryId) -> &[u8] {
        let e = &self.entries[id as usize];
        &self.folded[e.folded_off as usize..e.folded_off as usize + e.folded_len as usize]
    }

    pub fn parent(&self, id: EntryId) -> Option<EntryId> {
        match self.entries[id as usize].parent {
            NO_PARENT => None,
            p => Some(p),
        }
    }

    pub fn is_dir(&self, id: EntryId) -> bool {
        self.entries[id as usize].flags & FLAG_DIR != 0
    }

    pub fn is_deleted(&self, id: EntryId) -> bool {
        self.entries[id as usize].flags & FLAG_DELETED != 0
    }

    pub fn is_root(&self, id: EntryId) -> bool {
        self.entries[id as usize].parent == NO_PARENT
    }

    /// Full path of an entry as raw bytes (UTF-8 on Windows, OS bytes on Unix).
    pub fn path_bytes(&self, id: EntryId) -> Vec<u8> {
        let mut chain = Vec::with_capacity(16);
        let mut cur = id;
        loop {
            chain.push(cur);
            match self.entries[cur as usize].parent {
                NO_PARENT => break,
                p => cur = p,
            }
        }
        let mut out = Vec::with_capacity(chain.len() * 16);
        for &part in chain.iter().rev() {
            if !out.is_empty() && out.last() != Some(&SEPARATOR) {
                out.push(SEPARATOR);
            }
            out.extend_from_slice(self.name(part));
        }
        out
    }

    pub fn path(&self, id: EntryId) -> PathBuf {
        bytes_to_path(&self.path_bytes(id))
    }

    /// Ids of entries that are not removed.
    pub fn live_ids(&self) -> impl Iterator<Item = EntryId> + '_ {
        self.entries
            .iter()
            .enumerate()
            .filter(|(_, e)| e.flags & FLAG_DELETED == 0)
            .map(|(i, _)| i as EntryId)
    }

    /// Bytes held by the index on the heap.
    pub fn heap_bytes(&self) -> usize {
        self.entries.capacity() * std::mem::size_of::<Entry>()
            + self.names.capacity()
            + self.folded.capacity()
            + self.roots.capacity() * 4
            + self.file_ids.capacity() * 8
            + self.lookup.as_ref().map_or(0, |t| t.capacity() * 5)
    }

    // ---- child lookup, needed only while applying live updates ----

    fn key_hash(&self, parent: EntryId, name: &[u8]) -> u64 {
        self.hasher.hash_one((parent, name))
    }

    fn lookup_insert(&mut self, id: EntryId) {
        let e = self.entries[id as usize];
        if e.parent == NO_PARENT {
            return;
        }
        let hash = self.key_hash(e.parent, self.name(id));
        let (entries, names) = (&self.entries, &self.names);
        let hasher = &self.hasher;
        let table = self.lookup.as_mut().expect("lookup enabled");
        table.insert_unique(hash, id, |&other| {
            let o = entries[other as usize];
            let n = &names[o.name_off as usize..o.name_off as usize + o.name_len as usize];
            hasher.hash_one((o.parent, n))
        });
    }

    fn lookup_remove(&mut self, id: EntryId) {
        let e = self.entries[id as usize];
        if e.parent == NO_PARENT {
            return;
        }
        let hash = self.key_hash(e.parent, self.name(id));
        if let Some(table) = self.lookup.as_mut()
            && let Ok(slot) = table.find_entry(hash, |&other| other == id)
        {
            slot.remove();
        }
    }

    /// Builds the (parent, name) lookup table used by [`Index::find_child`] and
    /// [`Index::lookup_path`]. Costs about 5 bytes per entry.
    pub fn enable_lookup(&mut self) {
        if self.lookup.is_some() {
            return;
        }
        self.lookup = Some(HashTable::with_capacity(self.live));
        for id in 0..self.entries.len() as EntryId {
            if !self.is_deleted(id) {
                self.lookup_insert(id);
            }
        }
    }

    /// Finds a live child of `parent` by exact name. Uses the lookup table when enabled and a
    /// linear scan otherwise.
    pub fn find_child(&self, parent: EntryId, name: &[u8]) -> Option<EntryId> {
        match &self.lookup {
            Some(table) => {
                let hash = self.key_hash(parent, name);
                table
                    .find(hash, |&id| {
                        self.entries[id as usize].parent == parent && self.name(id) == name
                    })
                    .copied()
            }
            None => (0..self.entries.len() as EntryId).find(|&id| {
                let e = &self.entries[id as usize];
                e.parent == parent && e.flags & FLAG_DELETED == 0 && self.name(id) == name
            }),
        }
    }

    /// Finds the root that contains `path`, if any.
    pub fn root_for(&self, path: &Path) -> Option<(EntryId, PathBuf)> {
        self.roots
            .iter()
            .filter(|&&r| !self.is_deleted(r))
            .map(|&r| (r, self.path(r)))
            .filter(|(_, root)| path.starts_with(root))
            .max_by_key(|(_, root)| root.as_os_str().len())
    }

    /// Finds the live entry for an absolute path under one of the roots.
    pub fn lookup_path(&self, path: &Path) -> Option<EntryId> {
        let (root, root_path) = self.root_for(path)?;
        let rest = path.strip_prefix(&root_path).ok()?;
        let mut cur = root;
        for comp in rest.components() {
            match comp {
                Component::Normal(name) => {
                    cur = self.find_child(cur, &os_to_bytes(name))?;
                }
                Component::CurDir => {}
                _ => return None,
            }
        }
        Some(cur)
    }

    // ---- removal and renames ----

    fn mark_deleted(&mut self, id: EntryId) {
        if self.lookup.is_some() {
            self.lookup_remove(id);
        }
        self.entries[id as usize].flags |= FLAG_DELETED;
        self.live -= 1;
    }

    /// Removes an entry and everything below it. Returns the number of entries removed.
    pub fn remove(&mut self, id: EntryId) -> usize {
        if self.is_deleted(id) {
            return 0;
        }
        let is_dir = self.is_dir(id);
        self.mark_deleted(id);
        let mut removed = 1;
        if is_dir {
            // Children usually come after their parent, so one pass is enough; renames can
            // break that order, so repeat until nothing changes.
            loop {
                let mut changed = 0;
                for i in 0..self.entries.len() {
                    let e = self.entries[i];
                    if e.flags & FLAG_DELETED == 0
                        && e.parent != NO_PARENT
                        && self.entries[e.parent as usize].flags & FLAG_DELETED != 0
                    {
                        self.mark_deleted(i as EntryId);
                        changed += 1;
                    }
                }
                removed += changed;
                if changed == 0 {
                    break;
                }
            }
        }
        removed
    }

    /// Moves or renames an entry, keeping its children. The entry gets a new id (names are
    /// append-only); the new id is returned.
    pub fn rename(&mut self, id: EntryId, new_parent: EntryId, new_name: &[u8]) -> EntryId {
        let is_dir = self.is_dir(id);
        let new_id = self.add(new_parent, new_name, is_dir);
        if is_dir {
            for i in 0..self.entries.len() {
                if self.entries[i].parent == id && self.entries[i].flags & FLAG_DELETED == 0 {
                    if self.lookup.is_some() {
                        self.lookup_remove(i as EntryId);
                    }
                    self.entries[i].parent = new_id;
                    if self.lookup.is_some() {
                        self.lookup_insert(i as EntryId);
                    }
                }
            }
        }
        if !self.file_ids.is_empty() {
            self.file_ids[new_id as usize] = self.file_ids[id as usize];
        }
        self.mark_deleted(id);
        new_id
    }

    /// Rebuilds the index without removed entries. Ids change; returns the map from old ids
    /// to new ones (`NO_PARENT` for removed entries).
    pub fn compact(&mut self) -> Vec<EntryId> {
        let mut map = vec![NO_PARENT; self.entries.len()];
        let mut out = Index::with_capacity(self.live, 16);
        let had_lookup = self.lookup.is_some();
        // A parent can have a higher id than its child after a rename, so add entries
        // parent-first: roots, then breadth-first by parent.
        let mut children: Vec<Vec<EntryId>> = vec![Vec::new(); self.entries.len()];
        for (i, e) in self.entries.iter().enumerate() {
            if e.flags & FLAG_DELETED == 0 && e.parent != NO_PARENT {
                children[e.parent as usize].push(i as EntryId);
            }
        }
        let mut queue = std::collections::VecDeque::new();
        for &r in &self.roots {
            if !self.is_deleted(r) {
                let nr = out.push(NO_PARENT, self.name(r), FLAG_DIR);
                out.roots.push(nr);
                map[r as usize] = nr;
                queue.push_back(r);
            }
        }
        let keep_file_ids = !self.file_ids.is_empty();
        let mut fids = Vec::new();
        if keep_file_ids {
            fids.extend(
                self.roots
                    .iter()
                    .filter(|&&r| !self.is_deleted(r))
                    .map(|&r| self.file_ids[r as usize]),
            );
        }
        while let Some(p) = queue.pop_front() {
            for &c in &children[p as usize] {
                let nc = out.push(
                    map[p as usize],
                    self.name(c),
                    self.entries[c as usize].flags,
                );
                map[c as usize] = nc;
                if keep_file_ids {
                    fids.push(self.file_ids[c as usize]);
                }
                queue.push_back(c);
            }
        }
        out.file_ids = fids;
        out.journal = self.journal;
        *self = out;
        if had_lookup {
            self.enable_lookup();
        }
        map
    }

    // ---- raw access for the store and the platform backends ----

    pub(crate) fn from_parts(
        entries: Vec<Entry>,
        names: Vec<u8>,
        folded: Vec<u8>,
        roots: Vec<EntryId>,
        file_ids: Vec<u64>,
        journal: Option<(u64, i64)>,
    ) -> Self {
        let live = entries
            .iter()
            .filter(|e| e.flags & FLAG_DELETED == 0)
            .count();
        Self {
            entries,
            names,
            folded,
            roots,
            live,
            lookup: None,
            hasher: DefaultHashBuilder::default(),
            file_ids,
            journal,
        }
    }

    pub(crate) fn entry_flags_ok(flags: u8) -> bool {
        flags & !(FLAG_DIR | FLAG_DELETED) == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> (Index, EntryId, EntryId, EntryId) {
        let mut ix = Index::new();
        let root = ix.add_root(Path::new("/data"));
        let docs = ix.add(root, b"Docs", true);
        let file = ix.add(docs, b"Report.TXT", false);
        (ix, root, docs, file)
    }

    #[test]
    fn paths_are_rebuilt_from_parents() {
        let (ix, root, docs, file) = sample();
        assert_eq!(ix.path(root), PathBuf::from("/data"));
        assert_eq!(ix.path(docs), PathBuf::from("/data/Docs"));
        assert_eq!(ix.path(file), PathBuf::from("/data/Docs/Report.TXT"));
        assert_eq!(ix.folded_name(file), b"report.txt");
    }

    #[test]
    fn root_with_trailing_separator() {
        let mut ix = Index::new();
        let root = ix.add_root(Path::new("/"));
        let etc = ix.add(root, b"etc", true);
        assert_eq!(ix.path(etc), PathBuf::from("/etc"));
    }

    #[test]
    fn unicode_names_fold() {
        assert_eq!(&*fold("ÄRGER.txt".as_bytes()), "ärger.txt".as_bytes());
        assert_eq!(&*fold(b"plain"), b"plain");
        assert_eq!(&*fold(&[0xff, b'A']), &[0xff, b'a']);
    }

    #[test]
    fn lookup_and_remove() {
        let (mut ix, _root, docs, file) = sample();
        assert_eq!(
            ix.lookup_path(Path::new("/data/Docs/Report.TXT")),
            Some(file)
        );
        ix.enable_lookup();
        assert_eq!(
            ix.lookup_path(Path::new("/data/Docs/Report.TXT")),
            Some(file)
        );
        assert_eq!(ix.lookup_path(Path::new("/data/Docs/missing")), None);
        assert_eq!(ix.lookup_path(Path::new("/elsewhere")), None);
        assert_eq!(ix.remove(docs), 2);
        assert!(ix.is_deleted(file));
        assert_eq!(ix.live_count(), 1);
        assert_eq!(ix.lookup_path(Path::new("/data/Docs")), None);
        assert_eq!(ix.remove(docs), 0);
    }

    #[test]
    fn rename_keeps_children() {
        let (mut ix, root, docs, file) = sample();
        ix.enable_lookup();
        let other = ix.add(root, b"Other", true);
        let moved = ix.rename(docs, other, b"Papers");
        assert!(ix.is_deleted(docs));
        assert_eq!(
            ix.path(file),
            PathBuf::from("/data/Other/Papers/Report.TXT")
        );
        assert_eq!(
            ix.lookup_path(Path::new("/data/Other/Papers/Report.TXT")),
            Some(file)
        );
        // The directory now has a higher id than its child; removal must still reach it.
        assert!(moved > file);
        assert_eq!(ix.remove(other), 3);
        assert_eq!(ix.live_count(), 1);
    }

    #[test]
    fn compact_drops_removed_entries() {
        let (mut ix, root, docs, _file) = sample();
        let other = ix.add(root, b"Other", true);
        ix.rename(docs, other, b"Papers");
        let before: Vec<_> = ix.live_ids().map(|id| ix.path(id)).collect();
        ix.compact();
        assert_eq!(ix.len(), ix.live_count());
        let mut after: Vec<_> = ix.live_ids().map(|id| ix.path(id)).collect();
        let mut before = before;
        before.sort();
        after.sort();
        assert_eq!(before, after);
        let offs: Vec<_> = ix.entries.iter().map(|e| e.folded_off).collect();
        assert!(offs.windows(2).all(|w| w[0] < w[1]));
    }
}
