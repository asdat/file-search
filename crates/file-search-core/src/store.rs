//! Saving and loading an index, so a query does not need a fresh scan.
//!
//! Format (all integers little-endian): the magic `FSIDX`, a format version, counts, then the
//! raw arrays. The file is only meant for the same version of this tool.

use std::fs::{File, OpenOptions};
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::Path;

use crate::error::{Error, Result};
use crate::index::{Entry, Index};

const MAGIC: &[u8; 5] = b"FSIDX";
const VERSION: u16 = 1;
const ENTRY_BYTES: usize = 17;

impl Index {
    /// Writes the index to `path`, replacing the file atomically.
    pub fn save(&self, path: &Path) -> Result<()> {
        let tmp = path.with_extension("tmp");
        let io = |e| Error::io(path, e);
        // `create_new` refuses an existing file or symlink, so nothing planted at the
        // temporary name can redirect the write. A leftover from a crashed run is removed
        // (removing a symlink does not touch its target) and creation is tried once more.
        // The file lists names from directories other users may not be allowed to read, so on
        // Unix it is readable by the owner only.
        let create = || {
            let mut o = OpenOptions::new();
            o.write(true).create_new(true);
            #[cfg(unix)]
            std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
            o.open(&tmp)
        };
        let file = match create() {
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                std::fs::remove_file(&tmp).map_err(io)?;
                create().map_err(io)?
            }
            other => other.map_err(io)?,
        };
        {
            let mut w = BufWriter::with_capacity(1 << 20, file);
            self.write_to(&mut w).map_err(io)?;
            w.flush().map_err(io)?;
        }
        std::fs::rename(&tmp, path).map_err(io)
    }

    fn write_to(&self, w: &mut impl Write) -> std::io::Result<()> {
        w.write_all(MAGIC)?;
        w.write_all(&VERSION.to_le_bytes())?;
        for n in [
            self.entries.len(),
            self.names.len(),
            self.folded.len(),
            self.roots.len(),
            self.file_ids.len(),
        ] {
            w.write_all(&(n as u64).to_le_bytes())?;
        }
        match self.journal {
            Some((id, usn)) => {
                w.write_all(&[1])?;
                w.write_all(&id.to_le_bytes())?;
                w.write_all(&usn.to_le_bytes())?;
            }
            None => w.write_all(&[0; 17])?,
        }
        let mut buf = Vec::with_capacity(64 * 1024 * ENTRY_BYTES);
        for chunk in self.entries.chunks(64 * 1024) {
            buf.clear();
            for e in chunk {
                buf.extend_from_slice(&e.name_off.to_le_bytes());
                buf.extend_from_slice(&e.folded_off.to_le_bytes());
                buf.extend_from_slice(&e.parent.to_le_bytes());
                buf.extend_from_slice(&e.name_len.to_le_bytes());
                buf.extend_from_slice(&e.folded_len.to_le_bytes());
                buf.push(e.flags);
            }
            w.write_all(&buf)?;
        }
        w.write_all(&self.names)?;
        w.write_all(&self.folded)?;
        for r in &self.roots {
            w.write_all(&r.to_le_bytes())?;
        }
        for f in &self.file_ids {
            w.write_all(&f.to_le_bytes())?;
        }
        Ok(())
    }

    /// Reads an index written by [`Index::save`] and checks that it is consistent.
    pub fn load(path: &Path) -> Result<Index> {
        let file = File::open(path).map_err(|e| Error::io(path, e))?;
        let len = file.metadata().map_err(|e| Error::io(path, e))?.len();
        let mut r = BufReader::with_capacity(1 << 20, file);
        Self::read_from(&mut r, len).map_err(|e| match e {
            Error::Io { source, .. } if source.kind() == std::io::ErrorKind::UnexpectedEof => {
                Error::Format(format!("{} is truncated", path.display()))
            }
            Error::Io { source, .. } => Error::io(path, source),
            other => other,
        })
    }

    fn read_from(r: &mut impl Read, file_len: u64) -> Result<Index> {
        let io = |e| Error::io("", e);
        let mut head = [0u8; 7];
        r.read_exact(&mut head).map_err(io)?;
        if &head[..5] != MAGIC {
            return Err(Error::Format("not a file-search index".into()));
        }
        let version = u16::from_le_bytes([head[5], head[6]]);
        if version != VERSION {
            return Err(Error::Format(format!(
                "index format {version}, this build reads {VERSION}"
            )));
        }
        let mut counts = [0usize; 5];
        for c in &mut counts {
            let mut b = [0u8; 8];
            r.read_exact(&mut b).map_err(io)?;
            *c = usize::try_from(u64::from_le_bytes(b))
                .map_err(|_| Error::Format("count out of range".into()))?;
        }
        let [n_entries, n_names, n_folded, n_roots, n_file_ids] = counts;
        // Checked, so huge counts in a damaged header cannot overflow into a size that
        // happens to match the file.
        let expected = [
            (n_entries, ENTRY_BYTES),
            (n_names, 1),
            (n_folded, 1),
            (n_roots, 4),
            (n_file_ids, 8),
        ]
        .iter()
        .try_fold(7u64 + 40 + 17, |sum, &(n, size)| {
            (n as u64)
                .checked_mul(size as u64)
                .and_then(|b| sum.checked_add(b))
        })
        .ok_or_else(|| Error::Format("counts in the header are out of range".into()))?;
        if expected != file_len {
            return Err(Error::Format(format!(
                "size {file_len} does not match the header ({expected})"
            )));
        }
        let mut j = [0u8; 17];
        r.read_exact(&mut j).map_err(io)?;
        let journal = (j[0] == 1).then(|| {
            (
                u64::from_le_bytes(j[1..9].try_into().unwrap()),
                i64::from_le_bytes(j[9..17].try_into().unwrap()),
            )
        });
        let mut raw = vec![0u8; n_entries * ENTRY_BYTES];
        r.read_exact(&mut raw).map_err(io)?;
        let entries: Vec<Entry> = raw
            .as_chunks::<ENTRY_BYTES>()
            .0
            .iter()
            .map(|b| Entry {
                name_off: u32::from_le_bytes(b[0..4].try_into().unwrap()),
                folded_off: u32::from_le_bytes(b[4..8].try_into().unwrap()),
                parent: u32::from_le_bytes(b[8..12].try_into().unwrap()),
                name_len: u16::from_le_bytes(b[12..14].try_into().unwrap()),
                folded_len: u16::from_le_bytes(b[14..16].try_into().unwrap()),
                flags: b[16],
            })
            .collect();
        drop(raw);
        let mut names = vec![0u8; n_names];
        r.read_exact(&mut names).map_err(io)?;
        let mut folded = vec![0u8; n_folded];
        r.read_exact(&mut folded).map_err(io)?;
        let mut read_u32s = |n: usize| -> Result<Vec<u32>> {
            let mut b = vec![0u8; n * 4];
            r.read_exact(&mut b).map_err(io)?;
            Ok(b.as_chunks::<4>()
                .0
                .iter()
                .map(|c| u32::from_le_bytes(*c))
                .collect())
        };
        let roots = read_u32s(n_roots)?;
        let mut b = vec![0u8; n_file_ids * 8];
        r.read_exact(&mut b).map_err(io)?;
        let file_ids = b
            .as_chunks::<8>()
            .0
            .iter()
            .map(|c| u64::from_le_bytes(*c))
            .collect();
        validate(&entries, &names, &folded, &roots)?;
        if n_file_ids != 0 && n_file_ids != n_entries {
            return Err(Error::Format("file id table has the wrong length".into()));
        }
        Ok(Index::from_parts(
            entries, names, folded, roots, file_ids, journal,
        ))
    }
}

/// Checks every offset and reference so a damaged file cannot cause a panic later.
fn validate(entries: &[Entry], names: &[u8], folded: &[u8], roots: &[u32]) -> Result<()> {
    let bad = |what: &str, i: usize| Err(Error::Format(format!("{what} of entry {i} is invalid")));
    let mut prev = (0u32, 0u32);
    for (i, e) in entries.iter().enumerate() {
        let name_end = e.name_off as u64 + e.name_len as u64;
        let folded_end = e.folded_off as u64 + e.folded_len as u64;
        if name_end >= names.len() as u64 || names[name_end as usize] != 0 {
            return bad("name", i);
        }
        if folded_end >= folded.len() as u64 || folded[folded_end as usize] != 0 {
            return bad("folded name", i);
        }
        // The search slices the buffers between the offsets of entries and maps hits back by
        // binary search, so both offsets must be in order on their own; comparing them as a
        // pair let one go backwards and made a later search panic.
        if i > 0 && (e.name_off < prev.0 || e.folded_off < prev.1) {
            return bad("order", i);
        }
        prev = (e.name_off, e.folded_off);
        if e.parent != crate::index::NO_PARENT && e.parent as usize >= entries.len() {
            return bad("parent", i);
        }
        if !Index::entry_flags_ok(e.flags) {
            return bad("flags", i);
        }
    }
    for &r in roots {
        if r as usize >= entries.len() || entries[r as usize].parent != crate::index::NO_PARENT {
            return Err(Error::Format("root list is invalid".into()));
        }
    }
    check_parents_acyclic(entries)
}

/// Every parent chain must end at a root. A cycle would make [`Index::path`] loop forever
/// while its buffer grows until memory runs out. Each entry is visited a bounded number of
/// times: chains are followed until they reach an entry already known to be good.
fn check_parents_acyclic(entries: &[Entry]) -> Result<()> {
    const UNKNOWN: u8 = 0;
    const ON_PATH: u8 = 1;
    const GOOD: u8 = 2;
    let mut state = vec![UNKNOWN; entries.len()];
    let mut chain = Vec::new();
    for start in 0..entries.len() {
        let mut cur = start;
        while state[cur] == UNKNOWN {
            state[cur] = ON_PATH;
            chain.push(cur);
            match entries[cur].parent {
                crate::index::NO_PARENT => break,
                p => cur = p as usize,
            }
        }
        if state[cur] == ON_PATH && entries[cur].parent != crate::index::NO_PARENT {
            return Err(Error::Format(format!(
                "parent chain of entry {cur} has a cycle"
            )));
        }
        for &i in &chain {
            state[i] = GOOD;
        }
        chain.clear();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::search::QueryOptions;

    #[test]
    fn round_trip() {
        let mut ix = Index::new();
        let root = ix.add_root(Path::new("/r"));
        let d = ix.add(root, b"Dir", true);
        ix.add(d, "Fichier é.TXT".as_bytes(), false);
        let gone = ix.add(d, b"gone", false);
        ix.remove(gone);
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("i.fsidx");
        ix.save(&p).unwrap();
        let back = Index::load(&p).unwrap();
        assert_eq!(back.len(), ix.len());
        assert_eq!(back.live_count(), 3);
        let hits = back.search("fichier É", &QueryOptions::default()).unwrap();
        assert_eq!(back.path(hits[0]), Path::new("/r/Dir/Fichier é.TXT"));
    }

    #[cfg(unix)]
    #[test]
    fn saved_file_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("i.fsidx");
        let mut ix = Index::new();
        let root = ix.add_root(Path::new("/r"));
        ix.add(root, b"secret-project", false);
        ix.save(&p).unwrap();
        let mode = std::fs::metadata(&p).unwrap().permissions().mode();
        assert_eq!(
            mode & 0o077,
            0,
            "index file mode {mode:o} lets others read it"
        );
    }

    #[test]
    fn rejects_damaged_files() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("i.fsidx");
        let mut ix = Index::new();
        let root = ix.add_root(Path::new("/r"));
        ix.add(root, b"a", false);
        ix.save(&p).unwrap();
        let mut bytes = std::fs::read(&p).unwrap();
        bytes.truncate(bytes.len() - 1);
        std::fs::write(&p, &bytes).unwrap();
        assert!(matches!(Index::load(&p), Err(Error::Format(_))));
        std::fs::write(&p, b"hello").unwrap();
        assert!(matches!(Index::load(&p), Err(Error::Format(_))));
        // Corrupt a parent reference but keep the size right.
        ix.save(&p).unwrap();
        let mut bytes = std::fs::read(&p).unwrap();
        let entry1 = 7 + 40 + 17 + ENTRY_BYTES;
        bytes[entry1 + 8..entry1 + 12].copy_from_slice(&99u32.to_le_bytes());
        std::fs::write(&p, &bytes).unwrap();
        assert!(matches!(Index::load(&p), Err(Error::Format(_))));
    }

    #[test]
    fn rejects_offsets_out_of_order() {
        // Name offsets in order but folded offsets going backwards between two chunk
        // boundaries of the parallel search: loading used to accept this, and a search then
        // panicked slicing the folded buffer from a later offset to an earlier one.
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("i.fsidx");
        let mut ix = Index::new();
        let root = ix.add_root(Path::new("/r"));
        for i in 0..12_287 {
            ix.add(root, format!("f{i}").as_bytes(), false);
        }
        ix.save(&p).unwrap();
        let mut bytes = std::fs::read(&p).unwrap();
        let folded_off = |i: usize| 7 + 40 + 17 + i * ENTRY_BYTES + 4;
        let (a, b) = (folded_off(4096), folded_off(8192));
        let (x, y) = (bytes[a..a + 4].to_vec(), bytes[b..b + 4].to_vec());
        bytes[a..a + 4].copy_from_slice(&y);
        bytes[b..b + 4].copy_from_slice(&x);
        std::fs::write(&p, &bytes).unwrap();
        assert!(matches!(Index::load(&p), Err(Error::Format(_))));
    }

    #[test]
    fn rejects_counts_that_overflow() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("i.fsidx");
        let mut ix = Index::new();
        ix.add_root(Path::new("/r"));
        ix.save(&p).unwrap();
        let mut bytes = std::fs::read(&p).unwrap();
        bytes[7..15].copy_from_slice(&(u64::MAX / 2).to_le_bytes());
        std::fs::write(&p, &bytes).unwrap();
        assert!(matches!(Index::load(&p), Err(Error::Format(_))));
    }

    /// Patches the parent of entry `i` in a saved file, keeping its size.
    fn set_parent(p: &Path, i: usize, parent: u32) {
        let mut bytes = std::fs::read(p).unwrap();
        let at = 7 + 40 + 17 + i * ENTRY_BYTES + 8;
        bytes[at..at + 4].copy_from_slice(&parent.to_le_bytes());
        std::fs::write(p, &bytes).unwrap();
    }

    #[test]
    fn rejects_parent_cycles() {
        // Without the check, printing a match from such a file never returned and grew a
        // buffer until the process ran out of memory.
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("i.fsidx");
        let mut ix = Index::new();
        let root = ix.add_root(Path::new("/r"));
        let a = ix.add(root, b"a", true);
        let b = ix.add(a, b"b", true);
        ix.add(b, b"c", false);
        ix.save(&p).unwrap();
        // An entry that is its own parent.
        set_parent(&p, 1, 1);
        assert!(matches!(Index::load(&p), Err(Error::Format(_))));
        // A longer loop: a -> b -> a, with c hanging below it.
        ix.save(&p).unwrap();
        set_parent(&p, 1, 2);
        assert!(matches!(Index::load(&p), Err(Error::Format(_))));
        // The untouched file still loads, and paths are rebuilt as before.
        ix.save(&p).unwrap();
        let back = Index::load(&p).unwrap();
        assert_eq!(back.path(3), Path::new("/r/a/b/c"));
    }
}
