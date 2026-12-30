# lsm-kv

[![License: MIT](https://img.shields.io/badge/License-MIT-green.svg)](LICENSE)
[![CI](https://github.com/zhenhongtee/lsm-kv/actions/workflows/ci.yml/badge.svg)](https://github.com/zhenhongtee/lsm-kv/actions/workflows/ci.yml)

A log-structured merge tree (LSM) key-value store written in Rust — no
database dependencies, no unsafe code. WAL, in-memory memtable, immutable
SSTables, threshold flush, and full-merge compaction with tombstone
collection.

> Design narrative and tradeoff analysis: [PORTFOLIO.md](PORTFOLIO.md)

## Architecture

```mermaid
flowchart LR
    subgraph Write path
        W["put / delete"] --> WAL["WAL<br/>append-only log"]
        WAL --> MT["Memtable<br/>BTreeMap + tombstones"]
        MT -->|"size >= threshold"| FL["Flush"]
    end
    FL --> SST[("SSTable<br/>sorted run + CRC footer")]
    SST -->|"count >= 8"| CP["Compaction<br/>merge all runs"]
    CP --> SST2[("merged SSTable")]

    subgraph Read path
        R["get / scan"] --> MT
        MT -->|"miss"| S1["newest SSTable"]
        S1 -->|"miss"| S2["older SSTables ..."]
    end

    subgraph Open
        OP["open"] --> RP["WAL replay into memtable"]
        OP --> LD["load SSTables by generation"]
    end
```

## Usage

```sh
cargo build --release

# single ops (each call is a fresh process — exercises real persistence)
./target/release/lsm-kv --dir /tmp/mydb put name alice
./target/release/lsm-kv --dir /tmp/mydb get name
./target/release/lsm-kv --dir /tmp/mydb scan

# scripted verification: deterministic workload vs model, WAL replay,
# multi-SSTable reads — prints PASS/FAIL
./target/release/lsm-kv demo 5000

# throughput benchmark
./target/release/lsm-kv bench 20000

# crash harness: kill -9 writers mid-flush/compaction, verify consistency
./target/release/lsm-kv crash-test 8
```

## Design decisions

| Choice | Tradeoff accepted |
|---|---|
| `BTreeMap` memtable with `Option` tombstones | Sorted order free; skip-list perf forgone |
| Full-merge compaction at 8 SSTables | Write amplification; leveled compaction is the upgrade path |
| In-memory `key → offset` index per SSTable | Memory per key; sparse/block index is roadmap |
| `scan` merges all layers into one map | O(total data) per scan; k-way merge iterator is roadmap |
| WAL `flush()` without `sync_all` | OS-buffer durability only; fsync/group-commit policy is open |

Deeper narrative and interview notes: [PORTFOLIO.md](PORTFOLIO.md).

## Verification

```sh
cargo test                        # 13 tests: WAL, SSTables, store, compaction, model test
cargo clippy --all-targets -- -D warnings
cargo fmt -- --check

./target/release/lsm-kv demo 5000     # deterministic workload vs model → PASS
./target/release/lsm-kv bench 20000   # ~20.5k writes/s, ~141k reads/s (debug, M3)
./target/release/lsm-kv crash-test 8  # SIGKILL mid-flush/compaction → consistent
```

## Status

Working embedded KV store: durable writes (WAL + torn-tail recovery),
sorted-range scans, automatic flush and compaction. Single-process,
single-writer. Not a SQL engine, not a server.

**Not built:** leveled compaction, bloom filters, block indexes, fsync
batching, concurrent writers, replication, SQL. Benchmarks are
debug-build local numbers — see PORTFOLIO.md for methodology caveats.

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md).
