# Patch guidelines

- Keep fixes narrow: change only what the vulnerability needs. No refactors, no dependency
  upgrades beyond a patch release that contains the fix.
- Add a regression test that fails before the fix and passes after it. Index file bugs go in
  the tests at the bottom of `crates/file-search-core/src/store.rs`; tree and watcher bugs in
  `crates/file-search-core/tests/`; output bugs in `crates/file-search-cli/src/main.rs`.
- Keep Windows code compiling: anything platform-specific goes behind `#[cfg(...)]`.
- Before sending a patch, run:

  ```bash
  cargo fmt --all --check
  cargo clippy --workspace --all-targets -- -D warnings
  cargo test --workspace
  ```

  Offline, in the image from `.oss-scanner/Dockerfile`:
  `docker run --rm --network none oss-file-search` (runs `cargo test --workspace --offline --locked`).
- Commit messages and code comments in English. Say in the message what an attacker could do
  before the fix.
