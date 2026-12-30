# lsm-kv — Portfolio Overview

An embedded log-structured merge tree key-value store in Rust (~1,300
lines, zero runtime dependencies). Built to understand what Postgres and
SQLite actually do under the hood — WAL, sorted runs, compaction — by
implementing them, not just reading about them.

## What it is

| Layer | Implementation |
|---|---|
| Write path | Append-only WAL (CRC32-framed) → memtable (`BTreeMap` + tombstones) → flush to immutable SSTable |
| Read path | Memtable → SSTables newest→oldest, first hit wins; binary-searched key→offset index per SSTable |
| Compaction | Full merge of all runs when count ≥ 8; drops overwritten versions and tombstones |
| Recovery | SSTable load by generation + WAL replay; torn tails truncated by CRC check |
| Interface | Rust library + CLI (`put`/`get`/`delete`/`scan`/`demo`/`bench`/`crash-test`) |

## Architecture

```mermaid
flowchart TB
    subgraph Write
        direction LR
        P[put/delete] --> W[wal.log<br/>len|crc32|payload frames]
        W --> M[(memtable<br/>sorted map)]
        M -->|bytes ≥ threshold| F[SSTable flush]
        F --> S1[(sstable-N.db)]
        S1 -->|count ≥ 8| C[compact: k-way merge]
        C --> S2[(merged run)]
    end

    subgraph Read
        direction LR
        G[get] --> M2[(memtable)]
        M2 -.miss.-> T1[SSTable N<br/>index: key→offset]
        T1 -.miss.-> T2[SSTable N-1 ...]
    end

    subgraph Open
        O[Store::open] --> L[sstable-*.db by gen]
        O --> RP[wal replay → memtable]
        RP --> TT[torn tail truncate]
    end
```

## Key flows

**Write:** every mutation appends a WAL frame *before* touching the
memtable. When the memtable exceeds its byte threshold it drains into a
new SSTable (written via `.tmp` + rename, footer CRC verified on open),
then the WAL is reset — the log only covers writes since the last flush.

**Read:** memtable first; on miss, SSTables are probed newest→oldest.
Each SSTable keeps an in-memory `key → offset` index built once at open,
so a point lookup is a binary search plus one disk read.

**Compaction:** at 8 SSTables, all runs merge into one — newest version
per key wins, tombstones are dropped entirely (safe only because the
merge covers every run; no older copy can survive).

## Design decisions & tradeoffs

| Decision | Choice | Alternative | Why |
|---|---|---|---|
| Memtable | `BTreeMap<Vec<u8>, Option<Vec<u8>>>` | Skip list / hash map | Sorted order free; `None` doubles as tombstone; std-only |
| SSTable index | Every key→offset in memory | Sparse index / bloom filter | Simplest correct point lookups; memory cost accepted for v1 |
| Compaction | Full merge at count ≥ 8 | Leveled (L0→Ln) | Simplest correct GC of tombstones; write-amp acknowledged, leveled is roadmap |
| WAL reset | Truncate after SSTable sync | Checkpoint + offset | WAL only needs to cover post-flush writes; crash mid-flush replays duplicates harmlessly |
| `scan` | Merge all layers into `BTreeMap` | K-way merge iterator | Correct first; O(total data) per scan is a documented v1 limit |
| Durability | `flush()` to OS per WAL append | `sync_all` per write / group commit | OS-page-cache durability only; power-loss fsync policy is roadmap |
| Crash safety | `.tmp` + rename for SSTables | In-place write | Readers never see partial files |

## Verification

- `cargo test` — 13 tests: WAL round-trip + torn tail, SSTable
  round-trip/corruption, store semantics, flush boundaries, tombstone
  shadowing, randomized model test (500 ops vs `BTreeMap` across
  flushes), compaction merge + file cleanup
- `lsm-kv demo 5000` — deterministic workload vs model across ~5
  SSTables + WAL replay: **PASS**
- `lsm-kv crash-test 8` — SIGKILL at random points during aggressive
  flush/compaction; prefix-consistency invariant held all rounds
- `lsm-kv bench 20000` — local numbers below

### Benchmarks (Apple M3, macOS 27.3.1, debug build, single-threaded)

| Metric | Result |
|---|---|
| Sequential puts, ~100 B values, 64 KiB flush | ~20,500 ops/sec |
| Random point gets after reopen (SSTable path) | ~141,000 ops/sec |

Methodology caveats: debug build (release would be faster), WAL `flush()`
but no `sync_all`, full-merge compaction rewrites everything — numbers
are for relative comparison, not production claims.

## Honest status vs roadmap

**Done:** WAL, memtable, SSTables, multi-level reads, compaction,
recovery, CLI, model tests, crash harness, benchmarks.

**Roadmap (not built):** leveled compaction, k-way merge scan iterator,
bloom filters, block-level indexes, overflow values, fsync/group-commit
durability, concurrency (single writer only), replication, SQL.

## Run it

```sh
cargo build --release
./target/release/lsm-kv demo 5000
./target/release/lsm-kv bench 20000
./target/release/lsm-kv crash-test 8
```

## Interview talking points

- "Why does the WAL get truncated after flush?" — the log only needs to
  cover writes not yet in an SSTable; crash between SSTable-sync and
  truncate replays duplicates that the memtable dedups by key.
- "When can compaction drop a tombstone?" — only when the merge covers
  *all* runs; otherwise an older SSTable could resurrect the value.
- "What's the read amplification here?" — up to N SSTable probes per
  get (binary search each); compaction bounds N; bloom filters are the
  standard fix and are on the roadmap.
- "Write amplification?" — every byte is written ~once to WAL + once to
  SSTable + rewritten per compaction — the fundamental LSM tradeoff.
