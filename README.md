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

## Verification

```sh
cargo test
cargo clippy --all-targets -- -D warnings
cargo fmt -- --check
```

## Status

Working embedded KV store: durable writes, sorted-range scans, automatic
flush and compaction. Single-process, single-writer. Not a SQL engine, not
a server — see PORTFOLIO.md for design decisions, benchmarks, and roadmap.

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md).
