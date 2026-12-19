//! NTFS backend: reads the master file table through the change journal and follows the
//! journal for updates, the same sources voidtools Everything uses.
//!
//! * Scan: `FSCTL_QUERY_USN_JOURNAL` records where the journal stands, then
//!   `FSCTL_ENUM_USN_DATA` lists every file record of the volume (name, file reference number,
//!   parent reference, attributes) without touching directories one by one. The tree under the
//!   requested root is then built breadth-first from the parent references.
//! * Updates: a thread reads `FSCTL_READ_USN_JOURNAL` from the recorded position and applies
//!   creations, deletions and renames by file reference number.
//!
//! Opening a volume needs administrator rights. Without them, or on a volume that is not
//! NTFS, the backend falls back to the portable walk and `ReadDirectoryChangesW`.

use std::ffi::c_void;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use hashbrown::HashMap;
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_HANDLE_EOF, GENERIC_READ, HANDLE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, CreateFileW, FILE_ATTRIBUTE_DIRECTORY, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, GetFileInformationByHandle,
    GetVolumeInformationW, GetVolumePathNameW, OPEN_EXISTING,
};
use windows_sys::Win32::System::IO::DeviceIoControl;
use windows_sys::Win32::System::Ioctl::{
    FSCTL_ENUM_USN_DATA, FSCTL_QUERY_USN_JOURNAL, FSCTL_READ_USN_JOURNAL, MFT_ENUM_DATA_V0,
    READ_USN_JOURNAL_DATA_V0, USN_JOURNAL_DATA_V0, USN_REASON_FILE_CREATE, USN_REASON_FILE_DELETE,
    USN_REASON_RENAME_NEW_NAME, USN_REASON_RENAME_OLD_NAME,
};

use super::watch::watch_paths;
use super::{Backend, SharedIndex, WatchHandle, WatchStats};
use crate::error::{Error, Result};
use crate::index::{EntryId, Index};
use crate::scan::{self, ScanOptions, ScanStats};

const FILE_READ_ATTRIBUTES: u32 = 0x80;

/// NTFS master file table scan with change-journal updates, falling back to the walk.
#[derive(Clone, Copy, Debug, Default)]
pub struct NtfsBackend;

impl Backend for NtfsBackend {
    fn name(&self) -> &'static str {
        "ntfs-mft+usn"
    }

    fn scan(&self, root: &Path, opts: &ScanOptions) -> Result<(Index, ScanStats)> {
        if !opts.force_walk {
            match scan_mft(root) {
                Ok(done) => return Ok(done),
                Err(MftError::Unavailable(why)) => {
                    let (index, mut stats) = scan::walk(root, opts)?;
                    stats.note = Some(format!("MFT read not possible, used the walk: {why}"));
                    return Ok((index, stats));
                }
                Err(MftError::Failed(e)) => return Err(e),
            }
        }
        scan::walk(root, opts)
    }

    fn watch(&self, index: SharedIndex) -> Result<WatchHandle> {
        let journal = index.read().unwrap().journal;
        match journal {
            Some(_) => watch_journal(index),
            None => watch_paths(index),
        }
    }
}

enum MftError {
    /// The fast path cannot be used here (no rights, not NTFS); the walk should be used.
    Unavailable(String),
    /// The fast path started and then failed.
    Failed(Error),
}

struct Handle(HANDLE);

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: the handle came from CreateFileW and is closed once.
        unsafe { CloseHandle(self.0) };
    }
}

// SAFETY: a file handle can be used from any thread.
unsafe impl Send for Handle {}

fn wide(s: &std::ffi::OsStr) -> Vec<u16> {
    s.encode_wide().chain(std::iter::once(0)).collect()
}

fn from_wide(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

fn last_error() -> std::io::Error {
    std::io::Error::last_os_error()
}

fn open(path: &str, access: u32, flags: u32) -> std::io::Result<Handle> {
    let w = wide(std::ffi::OsStr::new(path));
    // SAFETY: `w` is a NUL-terminated wide string that outlives the call.
    let h = unsafe {
        CreateFileW(
            w.as_ptr(),
            access,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            std::ptr::null(),
            OPEN_EXISTING,
            flags,
            std::ptr::null_mut(),
        )
    };
    if h == INVALID_HANDLE_VALUE {
        Err(last_error())
    } else {
        Ok(Handle(h))
    }
}

/// Volume mount point of `path` (for example `C:\`) and its file system name.
fn volume_of(path: &Path) -> std::io::Result<(String, String)> {
    let w = wide(path.as_os_str());
    let mut vol = [0u16; 1024];
    // SAFETY: buffers are valid for the given lengths.
    if unsafe { GetVolumePathNameW(w.as_ptr(), vol.as_mut_ptr(), vol.len() as u32) } == 0 {
        return Err(last_error());
    }
    let mut fs = [0u16; 64];
    let (mut serial, mut maxlen, mut flags) = (0u32, 0u32, 0u32);
    // SAFETY: as above; the volume name buffer is not requested.
    let ok = unsafe {
        GetVolumeInformationW(
            vol.as_ptr(),
            std::ptr::null_mut(),
            0,
            &mut serial,
            &mut maxlen,
            &mut flags,
            fs.as_mut_ptr(),
            fs.len() as u32,
        )
    };
    if ok == 0 {
        return Err(last_error());
    }
    Ok((from_wide(&vol), from_wide(&fs)))
}

/// `C:\` → `\\.\C:`; `\\?\Volume{…}\` → `\\?\Volume{…}`.
fn device_path(volume: &str) -> String {
    let trimmed = volume.trim_end_matches('\\');
    if trimmed.len() == 2 && trimmed.ends_with(':') {
        format!(r"\\.\{trimmed}")
    } else {
        trimmed.to_string()
    }
}

fn file_reference(path: &Path) -> std::io::Result<u64> {
    let h = open(
        &path.to_string_lossy(),
        FILE_READ_ATTRIBUTES,
        FILE_FLAG_BACKUP_SEMANTICS,
    )?;
    // SAFETY: zeroed plain-old-data struct filled by the call.
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: valid handle and out pointer.
    if unsafe { GetFileInformationByHandle(h.0, &mut info) } == 0 {
        return Err(last_error());
    }
    Ok(((info.nFileIndexHigh as u64) << 32) | info.nFileIndexLow as u64)
}

/// Runs an FSCTL with a typed input and an 8-byte aligned output buffer.
fn ioctl<T>(h: &Handle, code: u32, input: &T, out: &mut [u64]) -> std::io::Result<usize> {
    let mut returned = 0u32;
    // SAFETY: input and output pointers are valid for the given sizes.
    let ok = unsafe {
        DeviceIoControl(
            h.0,
            code,
            input as *const T as *const c_void,
            std::mem::size_of::<T>() as u32,
            out.as_mut_ptr() as *mut c_void,
            (out.len() * 8) as u32,
            &mut returned,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        Err(last_error())
    } else {
        Ok(returned as usize)
    }
}

fn query_journal(h: &Handle) -> std::io::Result<USN_JOURNAL_DATA_V0> {
    let mut out = [0u64; 8];
    let n = ioctl(h, FSCTL_QUERY_USN_JOURNAL, &(), &mut out)?;
    if n < std::mem::size_of::<USN_JOURNAL_DATA_V0>() {
        return Err(std::io::Error::other("short USN journal reply"));
    }
    // SAFETY: the buffer holds at least one USN_JOURNAL_DATA_V0 and is 8-byte aligned.
    Ok(unsafe { std::ptr::read(out.as_ptr() as *const USN_JOURNAL_DATA_V0) })
}

/// One parsed `USN_RECORD_V2` or `USN_RECORD_V3`.
#[derive(Debug)]
struct Record {
    frn: u64,
    parent: u64,
    reason: u32,
    attributes: u32,
    name: String,
}

fn u16_at(b: &[u8], o: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(o..o + 2)?.try_into().ok()?))
}
fn u32_at(b: &[u8], o: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(o..o + 4)?.try_into().ok()?))
}
fn u64_at(b: &[u8], o: usize) -> Option<u64> {
    Some(u64::from_le_bytes(b.get(o..o + 8)?.try_into().ok()?))
}

/// Parses the records in `buf` (after the leading 8-byte USN or file reference).
fn parse_records(buf: &[u8], mut each: impl FnMut(Record)) {
    let mut pos = 0;
    while pos + 8 <= buf.len() {
        let Some(len) = u32_at(buf, pos).map(|l| l as usize) else {
            break;
        };
        if len < 8 || pos + len > buf.len() {
            break;
        }
        let rec = &buf[pos..pos + len];
        let parsed = match u16_at(rec, 4) {
            Some(2) => (|| {
                Some((
                    u64_at(rec, 8)?,
                    u64_at(rec, 16)?,
                    u64_at(rec, 24)? as i64,
                    u32_at(rec, 40)?,
                    u32_at(rec, 52)?,
                    u16_at(rec, 56)? as usize,
                    u16_at(rec, 58)? as usize,
                ))
            })(),
            // 128-bit references; NTFS keeps the upper half zero.
            Some(3) => (|| {
                Some((
                    u64_at(rec, 8)?,
                    u64_at(rec, 24)?,
                    u64_at(rec, 40)? as i64,
                    u32_at(rec, 56)?,
                    u32_at(rec, 68)?,
                    u16_at(rec, 72)? as usize,
                    u16_at(rec, 74)? as usize,
                ))
            })(),
            _ => None,
        };
        if let Some((frn, parent, _usn, reason, attributes, name_len, name_off)) = parsed
            && let Some(raw) = rec.get(name_off..name_off + name_len)
        {
            let units: Vec<u16> = raw
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| u16::from_le_bytes(*c))
                .collect();
            each(Record {
                frn,
                parent,
                reason,
                attributes,
                name: String::from_utf16_lossy(&units),
            });
        }
        pos += len;
    }
}

fn scan_mft(root: &Path) -> std::result::Result<(Index, ScanStats), MftError> {
    let started = Instant::now();
    let root = scan::normalize_root(root).map_err(MftError::Failed)?;
    let (volume, fs) = volume_of(&root).map_err(|e| MftError::Unavailable(e.to_string()))?;
    if !fs.eq_ignore_ascii_case("NTFS") {
        return Err(MftError::Unavailable(format!("{volume} is {fs}, not NTFS")));
    }
    let vol = open(&device_path(&volume), GENERIC_READ, 0)
        .map_err(|e| MftError::Unavailable(format!("cannot open {volume}: {e}")))?;
    let journal =
        query_journal(&vol).map_err(|e| MftError::Unavailable(format!("no USN journal: {e}")))?;
    let root_frn = file_reference(&root).map_err(|e| MftError::Failed(Error::io(&root, e)))?;

    // 1. Read every record of the volume.
    let mut records: Vec<(u64, u64, u32, u32, bool)> = Vec::with_capacity(1 << 20);
    let mut names = String::with_capacity(32 << 20);
    let mut input = MFT_ENUM_DATA_V0 {
        StartFileReferenceNumber: 0,
        LowUsn: 0,
        // Everything up to now; changes made during the scan are also read back from the
        // journal later, and applying them twice is harmless.
        HighUsn: i64::MAX,
    };
    let mut out = vec![0u64; 128 * 1024];
    loop {
        let n = match ioctl(&vol, FSCTL_ENUM_USN_DATA, &input, &mut out) {
            Ok(n) => n,
            Err(e) if e.raw_os_error() == Some(ERROR_HANDLE_EOF as i32) => break,
            Err(e) => return Err(MftError::Failed(Error::io(&volume, e))),
        };
        if n <= 8 {
            break;
        }
        // SAFETY: the kernel wrote `n` bytes into `out`.
        let bytes = unsafe { std::slice::from_raw_parts(out.as_ptr() as *const u8, n) };
        input.StartFileReferenceNumber = u64_at(bytes, 0).unwrap_or(u64::MAX);
        parse_records(&bytes[8..], |r| {
            let off = names.len() as u32;
            names.push_str(&r.name);
            records.push((
                r.parent,
                r.frn,
                off,
                r.name.len() as u32,
                r.attributes & FILE_ATTRIBUTE_DIRECTORY != 0,
            ));
        });
    }

    // 2. Build the tree under the root breadth-first, using records sorted by parent.
    records.sort_unstable_by_key(|r| r.0);
    let mut index = Index::with_capacity(records.len(), 16);
    let root_id = index.add_root(&root);
    index.file_ids = vec![root_frn];
    let mut stats = ScanStats {
        dirs: 1,
        method: "ntfs-mft",
        ..Default::default()
    };
    let mut queue = std::collections::VecDeque::from([(root_frn, root_id)]);
    while let Some((frn, id)) = queue.pop_front() {
        let start = records.partition_point(|r| r.0 < frn);
        for r in records[start..].iter().take_while(|r| r.0 == frn) {
            let (_, child_frn, off, len, is_dir) = *r;
            if child_frn == frn {
                continue; // the volume root lists itself as its own parent
            }
            let name = &names[off as usize..(off + len) as usize];
            let child = index.add(id, name.as_bytes(), is_dir);
            index.file_ids[child as usize] = child_frn;
            if is_dir {
                stats.dirs += 1;
                queue.push_back((child_frn, child));
            } else {
                stats.files += 1;
            }
        }
    }
    index.journal = Some((journal.UsnJournalID, journal.NextUsn));
    stats.elapsed = started.elapsed();
    Ok((index, stats))
}

struct JournalThread {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for JournalThread {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn watch_journal(index: SharedIndex) -> Result<WatchHandle> {
    let (root, journal) = {
        let ix = index.read().unwrap();
        let root = ix
            .roots()
            .first()
            .map(|&r| ix.path(r))
            .ok_or_else(|| Error::Unsupported("index has no root".into()))?;
        (root, ix.journal.expect("journal position"))
    };
    let (volume, _) = volume_of(&root).map_err(|e| Error::io(&root, e))?;
    let vol = open(&device_path(&volume), GENERIC_READ, 0).map_err(|e| Error::io(&volume, e))?;
    let stats = Arc::new(WatchStats::default());
    let stop = Arc::new(AtomicBool::new(false));
    let thread = {
        let (stats, stop) = (stats.clone(), stop.clone());
        std::thread::Builder::new()
            .name("usn-journal".into())
            .spawn(move || follow_journal(vol, journal, index, &stats, &stop))
            .map_err(|e| Error::io(&root, e))?
    };
    Ok(WatchHandle::new(
        stats,
        JournalThread {
            stop,
            thread: Some(thread),
        },
    ))
}

fn follow_journal(
    vol: Handle,
    (journal_id, mut next): (u64, i64),
    index: SharedIndex,
    stats: &WatchStats,
    stop: &AtomicBool,
) {
    let mut map: HashMap<u64, EntryId> = {
        let ix = index.read().unwrap();
        ix.file_ids
            .iter()
            .enumerate()
            .filter(|&(id, &frn)| frn != 0 && !ix.is_deleted(id as EntryId))
            .map(|(id, &frn)| (frn, id as EntryId))
            .collect()
    };
    let mut out = vec![0u64; 8 * 1024];
    while !stop.load(Ordering::Relaxed) {
        let input = READ_USN_JOURNAL_DATA_V0 {
            StartUsn: next,
            ReasonMask: USN_REASON_FILE_CREATE
                | USN_REASON_FILE_DELETE
                | USN_REASON_RENAME_OLD_NAME
                | USN_REASON_RENAME_NEW_NAME,
            ReturnOnlyOnClose: 0,
            Timeout: 0,
            BytesToWaitFor: 0,
            UsnJournalID: journal_id,
        };
        let n = match ioctl(&vol, FSCTL_READ_USN_JOURNAL, &input, &mut out) {
            Ok(n) => n,
            Err(_) => {
                // Journal deleted or wrapped past our position: a rescan is needed.
                stats.errors.fetch_add(1, Ordering::Relaxed);
                return;
            }
        };
        // SAFETY: the kernel wrote `n` bytes into `out`.
        let bytes = unsafe { std::slice::from_raw_parts(out.as_ptr() as *const u8, n) };
        let new_next = u64_at(bytes, 0).map_or(next, |u| u as i64);
        if n > 8 {
            let mut ix = index.write().unwrap();
            parse_records(&bytes[8..], |r| {
                stats.events.fetch_add(1, Ordering::Relaxed);
                let changed = apply(&mut ix, &mut map, &r);
                stats.changes.fetch_add(changed as u64, Ordering::Relaxed);
            });
            ix.journal = Some((journal_id, new_next));
        } else {
            std::thread::sleep(Duration::from_millis(100));
        }
        next = new_next;
    }
}

fn live(ix: &Index, map: &HashMap<u64, EntryId>, frn: u64) -> Option<EntryId> {
    map.get(&frn).copied().filter(|&id| !ix.is_deleted(id))
}

/// Applies one journal record. Returns the number of entries added or removed.
fn apply(ix: &mut Index, map: &mut HashMap<u64, EntryId>, r: &Record) -> usize {
    if r.reason & USN_REASON_FILE_DELETE != 0 {
        return match map.remove(&r.frn) {
            Some(id) if !ix.is_deleted(id) && !ix.is_root(id) => ix.remove(id),
            _ => 0,
        };
    }
    let is_dir = r.attributes & FILE_ATTRIBUTE_DIRECTORY != 0;
    let parent = live(ix, map, r.parent);
    let existing = live(ix, map, r.frn);
    if r.reason & USN_REASON_RENAME_NEW_NAME != 0 {
        return match (existing, parent) {
            (Some(id), Some(p)) if ix.parent(id) == Some(p) && ix.name(id) == r.name.as_bytes() => {
                0
            }
            (Some(id), Some(p)) => {
                let new_id = ix.rename(id, p, r.name.as_bytes());
                map.insert(r.frn, new_id);
                1
            }
            (Some(id), None) => {
                map.remove(&r.frn);
                ix.remove(id)
            }
            (None, Some(p)) => add(ix, map, p, r, is_dir),
            (None, None) => 0,
        };
    }
    if r.reason & USN_REASON_RENAME_OLD_NAME != 0 {
        return 0; // the matching RENAME_NEW_NAME record does the work
    }
    if r.reason & USN_REASON_FILE_CREATE != 0
        && existing.is_none()
        && let Some(p) = parent
    {
        return add(ix, map, p, r, is_dir);
    }
    0
}

fn add(
    ix: &mut Index,
    map: &mut HashMap<u64, EntryId>,
    parent: EntryId,
    r: &Record,
    is_dir: bool,
) -> usize {
    let id = ix.add(parent, r.name.as_bytes(), is_dir);
    ix.file_ids[id as usize] = r.frn;
    map.insert(r.frn, id);
    let mut added = 1;
    if is_dir {
        // A directory moved in from outside the root brings its contents along.
        let path: PathBuf = ix.path(id);
        if let Ok(s) = scan::walk_into(ix, id, &path, &ScanOptions::default()) {
            added += (s.dirs + s.files) as usize;
        }
    }
    added
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_paths() {
        assert_eq!(device_path(r"C:\"), r"\\.\C:");
        assert_eq!(device_path(r"\\?\Volume{1234}\"), r"\\?\Volume{1234}");
    }

    #[test]
    fn parses_v2_records() {
        let name: Vec<u8> = "a.txt"
            .encode_utf16()
            .flat_map(|u| u.to_le_bytes())
            .collect();
        let len = (60 + name.len() + 7) & !7;
        let mut rec = vec![0u8; len];
        rec[0..4].copy_from_slice(&(len as u32).to_le_bytes());
        rec[4..6].copy_from_slice(&2u16.to_le_bytes());
        rec[8..16].copy_from_slice(&42u64.to_le_bytes());
        rec[16..24].copy_from_slice(&5u64.to_le_bytes());
        rec[24..32].copy_from_slice(&7i64.to_le_bytes());
        rec[40..44].copy_from_slice(&USN_REASON_FILE_CREATE.to_le_bytes());
        rec[52..56].copy_from_slice(&FILE_ATTRIBUTE_DIRECTORY.to_le_bytes());
        rec[56..58].copy_from_slice(&(name.len() as u16).to_le_bytes());
        rec[58..60].copy_from_slice(&60u16.to_le_bytes());
        rec[60..60 + name.len()].copy_from_slice(&name);
        let mut got = Vec::new();
        parse_records(&rec, |r| got.push(r));
        assert_eq!(got.len(), 1);
        assert_eq!((got[0].frn, got[0].parent), (42, 5));
        assert_eq!(got[0].name, "a.txt");
    }

    #[test]
    fn journal_records_update_the_index() {
        let mut ix = Index::new();
        let root = ix.add_root(Path::new(r"C:\r"));
        ix.file_ids = vec![100];
        let mut map: HashMap<u64, EntryId> = HashMap::from([(100, root)]);
        let rec = |frn, parent, reason, name: &str| Record {
            frn,
            parent,
            reason,
            attributes: 0,
            name: name.into(),
        };
        assert_eq!(
            apply(&mut ix, &mut map, &rec(1, 100, USN_REASON_FILE_CREATE, "a")),
            1
        );
        assert_eq!(
            apply(&mut ix, &mut map, &rec(1, 100, USN_REASON_FILE_CREATE, "a")),
            0
        );
        apply(
            &mut ix,
            &mut map,
            &rec(1, 100, USN_REASON_RENAME_OLD_NAME, "a"),
        );
        apply(
            &mut ix,
            &mut map,
            &rec(1, 100, USN_REASON_RENAME_NEW_NAME, "b"),
        );
        let id = ix.lookup_path(Path::new(r"C:\r\b")).unwrap();
        assert_eq!(ix.file_ids[id as usize], 1);
        apply(&mut ix, &mut map, &rec(1, 100, USN_REASON_FILE_DELETE, "b"));
        assert_eq!(ix.live_count(), 1);
        // A record for an unknown parent (outside the root) is ignored.
        assert_eq!(
            apply(&mut ix, &mut map, &rec(2, 999, USN_REASON_FILE_CREATE, "x")),
            0
        );
    }
}
