# Contributing

Thanks for your interest. This is a portfolio/learning project — issues and
small focused PRs are welcome, but please open an issue first for anything
non-trivial so the design can be discussed.

## Development setup

Prerequisites: stable Rust (`rustup`), cargo on PATH.

```sh
cargo build
cargo test
cargo clippy --all-targets -- -D warnings
cargo fmt -- --check
```

All four must pass before submitting.

## Project structure

- `src/crc32.rs` — std-only CRC-32 used by WAL frames and SSTable footers
- `src/wal.rs` — append-only write-ahead log (len | crc32 | payload frames)
- `src/sstable.rs` — immutable sorted runs on disk (footer CRC, key→offset index)
- `src/store.rs` — memtable + flush + multi-level reads + compaction
- `src/main.rs` — CLI: `put|get|delete|scan|demo|bench|crash-test`

## Conventions

- Zero runtime dependencies by design; justify any new dep in the PR.
- Every commit should compile and pass tests on its own.
- Storage-format changes need a migration note — existing data dirs must
  still open or fail loudly.
- Correctness bugs deserve a regression test that fails without the fix.

## Scope

This is intentionally a single-process embedded store. Out of scope for
v1: SQL, transactions/MVCC, replication, network server, concurrent writers.
See PORTFOLIO.md for the roadmap.
