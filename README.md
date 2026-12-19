# file-search

Instant file-name search across a whole disk, in Rust. An open-source alternative to
voidtools Everything that aims to work on Windows, macOS and Linux.

Status: first stage, command line only. No GUI yet.

## How it works

- **Index.** Every file and directory name sits in one byte buffer, each name followed by a
  zero byte. A second buffer holds the case-folded names. An entry is 20 bytes: two offsets,
  two lengths, flags and the id of its parent. Full paths are rebuilt from the parent chain
  only for the matches that get printed.
- **Search.** A plain query is split on spaces; every word must occur in the name. The first
  word is found with one `memchr::memmem` pass over the whole folded-name buffer. The buffer
  is split into chunks that run on all cores, and each hit is mapped back to its entry by
  binary search. The other words are checked only for those hits. A word that contains a
  path separator (`src/`) is matched against the full path. `--regex` matches one regular
  expression against every name in parallel.
- **Scanners**, behind the `Backend` trait:

  | Platform | Initial scan | Updates |
  |---|---|---|
  | macOS | parallel directory walk (`WalkBackend`) | FSEvents |
  | Linux | parallel directory walk (`WalkBackend`) | inotify |
  | Windows | NTFS master file table read through `FSCTL_ENUM_USN_DATA` (`NtfsBackend`) | USN change journal (`FSCTL_READ_USN_JOURNAL`) |
  | Windows, not elevated or not NTFS | parallel directory walk | ReadDirectoryChangesW |

  The walk reads each directory in its own rayon task and takes the entry type from the
  listing (`d_type`), so it never runs `stat` on a file. Symlinks are listed but not followed.
  FSEvents and inotify events arrive through the `notify` crate. Each reported path is
  checked against the disk: a missing path is removed with everything below it, and a new
  directory is walked. The NTFS backend applies journal records by file reference number,
  so renames keep the children of a directory without walking it again.
- **Index file.** `file-search index` saves the index (about 57 bytes per entry) so that
  `search` loads it in about 100 ms instead of scanning again.

## Usage

```bash
cargo build --release
target/release/file-search index ~              # scan and save to the user cache directory
target/release/file-search search report pdf    # words must all be in the name
target/release/file-search search -r '^README\.md$' --sort
target/release/file-search search src/ main.rs  # a word with "/" matches the full path
target/release/file-search search --count --files .rs
target/release/file-search watch ~              # live index; type queries on stdin
target/release/file-search bench ~              # scan time, index size, query times
target/release/file-search bench --synthetic 1000000
```

The index file goes to `~/Library/Caches/file-search/` on macOS, `$XDG_CACHE_HOME` or
`~/.cache/file-search/` on Linux and `%LOCALAPPDATA%\file-search\` on Windows. Set
`FILE_SEARCH_INDEX` or pass `--out` / `--index` to use another file. Search is
case-insensitive (full Unicode folding) unless `-c` is given.

On Windows, reading the master file table needs an elevated prompt. Without one, the tool
falls back to the walk and says so.

## Measured numbers

Machine: Apple M4 Pro (14 cores), internal SSD, APFS, macOS 27.2.1. Release build,
2026-12-19. Times are wall clock; for queries, the median of 10 runs with the file system
cache warm.

**Home directory** (`file-search bench ~`, three runs, plus one `file-search index ~`):

| | |
|---|---|
| Entries | 5,282,700 (729,066 directories, 4,553,600 files; 577 directories unreadable) |
| Scan (walk, 14 threads) | 8.8 to 11.4 s |
| Index in memory | 496 MiB |
| Index file | 287 MiB, saved in 0.5 to 2.4 s, loaded in 0.10 to 0.15 s |

| Query | Matches | Median |
|---|---:|---:|
| `report` | 10,135 | 1.0 to 1.6 ms |
| `.pdf` | 273 | 0.6 to 0.8 ms |
| `main rs` (two words) | 238 | 1.1 to 1.9 ms |
| `zzzqqq` (no match) | 0 | 0.8 to 1.2 ms |
| `a` (most names match) | 2,986,000 | 29 to 37 ms |
| regex `^[0-9]+\.log$` | 430 | 57 to 99 ms |

Walker threads on the home directory: 4 threads 16.2 s, 14 threads 9.2 s, 28 threads 10.9 s,
56 threads 11.5 s. The default is one thread per core.

**Synthetic tree of one million entries in memory** (`file-search bench --synthetic 1000000`):
generated in 127 ms; index file 63 MiB, saved in 110 ms, loaded in 19 ms.

| Query | Matches | Median |
|---|---:|---:|
| `report` | 54,846 | 0.65 ms |
| `.pdf` | 70,722 | 0.60 ms |
| `main rs` | 5,403 | 0.62 ms |
| `zzzqqq` | 0 | 0.17 ms |
| `a` | 626,525 | 3.3 ms |
| regex `^[0-9]+\.log$` | 0 | 13 ms |

**One million real files on disk** (`million_files_on_disk` test): the walk read them in
2.2 s. Creating and deleting the files took the rest of the 194 s test run.

**GitHub-hosted runners** (CI run of 2026-12-19; small shared machines, so treat these as
rough):

| | Windows Server (2 threads) | Linux (2 threads) | macOS (5 threads) |
|---|---:|---:|---:|
| Synthetic one million entries: `report` | 7.3 ms | 12 ms | 1.9 ms |
| Synthetic: `zzzqqq` (no match) | 0.68 ms | 0.54 ms | 0.24 ms |
| Synthetic: `a` | 33 ms | 26 ms | 12 ms |

Whole `C:` volume of the Windows runner, NTFS master file table read
(`file-search bench C:\`): 1,389,288 entries (216,147 directories) in **4.46 s**, 133 MiB in
memory, index file 101 MiB loaded in 152 ms. Queries: `notepad` 45 matches in 3.5 ms, `.dll`
135,741 matches in 28 ms, regex `^kernel32\.dll$` 4 matches in 28 ms, `zzzqqq` 3.0 ms.

## What is verified where

| Part | macOS (this machine) | Linux | Windows |
|---|---|---|---|
| Index, search, index file, one-million-entry tests | tests pass | tests pass in Docker (aarch64, kernel 6.12) and in CI | tests pass in CI |
| Parallel walk compared with a tree written to disk | tests pass, plus one million files on disk | tests pass in Docker and CI | tests pass in CI |
| Live updates | FSEvents test passes | inotify test passes in Docker and CI | ReadDirectoryChangesW test passes in CI |
| NTFS master file table scan and USN journal | does not apply | does not apply | tests pass on the GitHub Windows runner (scan compared with the walk; journal picks up create, rename and delete); **never run on a real desktop** |
| CLI on a real tree | home directory, measured above | not measured | whole `C:` of the CI runner, measured above |

The Windows backend was written on macOS. It is type-checked there with
`cargo clippy --target x86_64-pc-windows-msvc` and has only run on GitHub's Windows Server
runners, where the process is elevated.

## Known limits

- An entry stores no size or date yet, so search is by name and path only.
- Removing a directory, or renaming one in the NTFS backend, makes one pass over the whole
  entry table (about 1 ms per million entries). Many directory events in a row cost one
  pass each.
- Removed entries keep their bytes until `Index::compact` runs; the CLI does not call it
  during `watch` yet.
- On Linux each watched directory uses one inotify watch. A large tree needs a higher
  `fs.inotify.max_user_watches`. fanotify, which needs no per-directory watches but requires
  root, is not implemented.
- NTFS hard links appear once, under the name the master file table lists first.
  Directories moved into the indexed tree are walked, and their children carry no file
  reference number, so later journal records for those children are not applied.
- If the NTFS journal wraps past the saved position, updates stop and a new scan is needed.
- macOS: the walk uses `readdir`. `getattrlistbulk` could make it faster.

## Layout

- `crates/file-search-core`: index, search, scanners, watchers, index file, synthetic trees.
- `crates/file-search-cli`: the `file-search` binary.

## License

MIT, see [LICENSE](LICENSE).
