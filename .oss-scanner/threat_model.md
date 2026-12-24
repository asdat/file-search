# Threat model: file-search

file-search builds an in-memory index of every file and directory name under a root (a home
directory or a whole disk), keeps it current from file system notifications, saves it to an
index file and answers name queries from the command line.

## In scope

- `crates/file-search-core`: the index (`index.rs`), the search (`search.rs`), the index file
  reader and writer (`store.rs`), the parallel walk (`scan.rs`), the notify based watcher
  (`backend/watch.rs`) and the Windows NTFS backend (`backend/windows.rs`, master file table
  and USN journal through `DeviceIoControl`).
- `crates/file-search-cli`: the `file-search` binary (`index`, `search`, `watch`, `bench`).
- `.github/workflows/ci.yml`.

## Adversarial inputs

1. **File and directory names in the scanned tree.** Anyone who can create a file under the
   root controls its name: another local user, an extracted archive, a cloned repository, a
   synced or shared folder, a browser download. Names can hold any byte except `/` and NUL on
   Unix (invalid UTF-8, control characters, terminal escape sequences, newlines, very long
   names) and any UTF-16 unit on Windows (unpaired surrogates).
2. **Tree shape.** Deep nesting, millions of entries in one directory, symlink loops,
   symlinks pointing outside the root, mount points, directories that change or disappear
   while they are being walked, renames and deletes racing with the watcher.
3. **File system notifications** (FSEvents, inotify, ReadDirectoryChangesW, USN journal
   records): paths and records describe attacker-controlled names and can arrive in any
   order or be dropped.
4. **Index files.** `search` loads whatever file `--index`, `FILE_SEARCH_INDEX` or the default
   cache path points at. A damaged or crafted index file must be rejected with an error; it
   must never cause a panic, a hang, unbounded memory use or out-of-bounds access.
5. **Query text** from the command line and from stdin in `watch` (including regular
   expressions).

## Trusted

- The user running the tool, their command-line arguments and environment.
- The operating system kernel and the data it returns from system calls and FSCTLs.
- Dependencies from crates.io as pinned in `Cargo.lock`.

## Out of scope

- Reading names the running user could already list. The tool shows names, never contents.
- An administrator reading the NTFS master file table: that needs an elevated process, which
  can read the whole volume anyway.
- Resource use proportional to the real size of the scanned tree (a disk with 100 million
  files needs memory for 100 million entries).
- Denial of service that needs write access to the user's own cache directory beyond
  planting an index file (for example filling the disk).
- Bugs that only affect `bench` timings or the synthetic tree generator.

## Severity rubric

- **Critical**: code execution or memory corruption from a file name, a tree, a notification
  or an index file (for example an out-of-bounds write in the USN record parser).
- **High**: writing or replacing files outside the index path chosen by the user (for
  example following a planted symlink at the temporary index file name), or making the
  tool read or follow paths outside the root it was given.
- **Medium**: output injection from file names (terminal escape sequences reaching a
  terminal), or a tree an unprivileged user can create that hangs the scanner or the watcher
  of another user.
- **Low**: a crafted index file that crashes, hangs or exhausts memory (the attacker must
  get the user to load it), names leaking to other local users through the index file's
  permissions on a shared system, wrong results that hide or invent files, unbounded memory
  growth during a long `watch`.

## Useful proofs of concept

- A shell or Rust snippet that creates a directory tree (names, symlinks, nesting) and the
  `file-search` command that misbehaves on it.
- A unit test in `store.rs` that patches bytes of a saved index file and shows `Index::load`
  accepting it followed by a panic, hang or wrong path in `search` or `path`.
- An integration test under `crates/file-search-core/tests/` that renames or deletes files
  while `watch` runs and shows the index diverging from the disk in a way that matters.
- For the NTFS backend: a USN record byte buffer passed to `parse_records` (see its test).
