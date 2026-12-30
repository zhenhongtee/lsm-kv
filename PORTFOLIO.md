# lsm-kv

An LSM-tree key-value store in Rust. ~1,300 lines, zero dependencies, no
unsafe. I built it because I use Postgres/SQLite daily and wanted to
actually understand the storage layer instead of treating it as a black
box — this is the "how would I build a database" answer, implemented.

## The pieces

```mermaid
flowchart LR
    subgraph Write
        P["put/delete"] --> W["wal.log<br/>len | crc32 | payload"]
        W --> M["memtable<br/>BTreeMap + tombstones"]
        M -->|"bytes >= threshold"| F["flush"]
        F --> S[("sstable-N.db")]
        S -->|"count >= 8"| C["compact all runs"]
        C --> S2[("merged run")]
    end
    subgraph Read
        G["get/scan"] --> M
        M -->|"miss"| T1["newest SSTable"]
        T1 -->|"miss"| T2["older SSTables ..."]
    end
    subgraph Open
        O["Store::open"] --> L["load sstables by gen"]
        O --> RP["replay WAL → memtable"]
    end
```

- **WAL** (`src/wal.rs`): append-only log, `len | crc32 | payload`
  frames. Torn tails get truncated on open.
- **Memtable** (`src/store.rs`): `BTreeMap<Vec<u8>, Option<Vec<u8>>>` —
  `None` is a tombstone. Every write hits the WAL *before* memory.
- **SSTables** (`src/sstable.rs`): immutable sorted runs. Footer has
  count + CRC; files written via `.tmp`+rename. On open we build a
  `key → offset` index so `get` = binary search + one disk read.
- **Flush**: memtable over its byte threshold drains to
  `sstable-{gen}.db`, then the WAL resets.
- **Compaction**: at 8 SSTables, merge *all* runs into one. Newest wins,
  tombstones dropped — legal only because the merge covers every run.
- **Reads**: memtable → SSTables newest→oldest, first hit wins.

## Why these choices (and what I gave up)

| Choice | Gave up | Why anyway |
|---|---|---|
| `BTreeMap` memtable | Skip list perf | Sorted order is free, `Option` = tombstone, std-only |
| Full-merge compaction | Write amplification | Simplest correct tombstone GC; leveled is the honest upgrade |
| Every-key→offset index | Memory per SSTable | Simple correct point lookups; sparse index is roadmap |
| Collect-all `scan` | Streaming merge | Correct first; k-way merge iterator is roadmap |
| `flush()` not `sync_all` | Power-loss durability | OS-buffer durability only — fsync policy is a real open question |

The through-line: I picked the *simplest thing that's actually correct*
at each layer, and wrote down where it stops scaling. That's the point
of the project — the tradeoffs are the lesson, not the benchmark numbers.

## Proof it works

```sh
cargo test                        # 13 tests: WAL, SSTable, store, compaction, model test
./target/release/lsm-kv demo 5000     # deterministic workload vs BTreeMap model → PASS
./target/release/lsm-kv bench 20000   # ~20.5k writes/s, ~141k reads/s (debug, M3)
./target/release/lsm-kv crash-test 8  # SIGKILL mid-flush/compaction, prefix invariant holds
```

Crash-test is my favorite: it spawns itself as a writer, gets killed at a
random point with tiny flush/compact thresholds, then reopens and checks
that surviving keys form an exact prefix with matching values. 8/8 rounds
clean. The invariant only holds *because* writes are WAL-first — which is
the kind of property you only believe after watching it survive a kill.

## What's NOT here (honest list)

Single process, single writer. No SQL, no transactions, no MVCC, no
replication, no bloom filters, no block indexes, no fsync batching,
leveled compaction, k-way scan merge. `scan` is O(total data). Benchmarks
are debug-build local numbers — treat them as "it works and here's the
shape of the cost", not a perf claim.

## If I had more time

Leveled compaction (L0→L1 partial merges) is the biggest real upgrade —
full-merge rewrites everything and that's fine at 5 SSTables, wrong at
500. Then sparse index + bloom filters for read amp, then fsync/group
commit for actual durability semantics.

## Talk track (for interviews, if asked)

- Tombstones must propagate through *every* layer until compaction can
  prove no older run exists — dropping one early resurrects deleted data.
- WAL truncation after flush is safe because a crash between
  SSTable-sync and truncate just replays duplicates the memtable dedups.
- Read amp = up to N SSTable probes; write amp = rewrite per compaction.
  LSMs pay in merges what B-trees pay in random I/O upfront.
