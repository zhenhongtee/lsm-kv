# lsm-kv

A key-value store in Rust built on an LSM tree — write-ahead log, memtable,
SSTables, compaction. ~1,300 lines, zero dependencies, no unsafe code.

I kept hitting the same wall at work: I use Postgres and SQLite every day
but the storage engine is a black box to me. So I built the smallest
version of one I could actually reason about. This isn't meant to compete
with RocksDB — it's me answering "how does this stuff actually work?"
with code instead of blog posts.

## How it fits together

```mermaid
flowchart LR
    subgraph Write
        P["put / delete"] --> W["wal.log<br/>len | crc32 | payload"]
        W --> M["memtable<br/>BTreeMap, None = tombstone"]
        M -->|"past byte threshold"| F["flush"]
        F --> S[("sstable-N.db")]
        S -->|"8 runs accumulated"| C["merge everything"]
        C --> S2[("one run")]
    end
    subgraph Read
        G["get / scan"] --> M
        M -->|"not there"| T1["newest SSTable"]
        T1 -->|"not there"| T2["older ones ..."]
    end
    subgraph Open
        O["open"] --> L["load SSTables"]
        O --> RP["replay WAL"]
    end
```

The write path is boring on purpose: every `put`/`delete` appends a framed
record to the WAL first, then touches the memtable. When the memtable gets
big enough it flushes to a sorted file and the WAL resets — the log only
needs to cover what's not yet on disk. Reads check the memtable, then walk
SSTables newest to oldest. First hit wins.

The SSTable format is simple: sorted `key | value` entries, a footer with a
count and a CRC32, written via `.tmp` + rename so a crash can't leave a
half-written file. On open I scan each file once to build a `key → offset`
index in memory — point lookups become a binary search plus one disk read.

Compaction is where it got interesting. At 8 SSTables I merge *all* of
them into one run: newest version of each key survives, tombstones get
dropped. The tombstone drop only works because the merge covers every run —
if any older SSTable survived, a deleted key could come back. That
invariant took me a second to see and it's the kind of thing you only
appreciate once you've thought about how it breaks.

## What I traded away

I won't pretend this is production-grade. Every shortcut was deliberate:

- `BTreeMap` for the memtable instead of a skip list — sorted order for
  free, and `Option` doubles as the tombstone.
- Full-merge compaction instead of leveled — simplest thing that actually
  collects garbage, at the cost of rewriting everything each time.
- An index entry per key per SSTable — simple and correct, but it's one
  index slot per key in RAM. Real systems use sparse indexes.
- `scan` dumps everything into one map and slices it — fine for a demo,
  embarrassing at scale. A k-way merge iterator is the honest version.
- `flush()` to the OS but no `sync_all` — survives process death, not
  necessarily a power cut. Group commit is a whole topic I skipped.

## Does it actually work?

```sh
cargo test                     # 13 tests incl. a randomized model test vs BTreeMap
./target/release/lsm-kv demo 5000    # 5k mixed ops, reopen, verify against model
./target/release/lsm-kv bench 20000  # ~20.5k writes/s, ~141k reads/s (debug, M3)
./target/release/lsm-kv crash-test 8 # SIGKILL mid-write, verify consistency
```

The crash test is the one I'm happiest with. It re-runs itself as a writer,
kills it with `kill -9` at a random point while flushes and compactions are
in flight, then reopens the data dir and checks that whatever survived forms
a clean prefix — no gaps, no corrupt frames, values intact. 8 out of 8
rounds. That only works because writes are WAL-first; the ordering *is* the
durability argument.

## What's missing

Single process, single writer. No SQL, no transactions, no snapshots, no
replication. Compaction rewrites the world. `scan` is O(everything). The
benchmarks are debug-build numbers on one laptop — they show the shape of
the costs, not a perf claim. If I were continuing this, leveled compaction
is the first thing I'd do, then bloom filters, then actually thinking about
fsync semantics instead of hand-waving them.

## If someone asks me about it in an interview

The two things worth knowing cold: tombstones have to propagate through
every layer until compaction can prove no older copy exists, and the WAL
only resets *after* the SSTable is synced — crash in between and you just
replay duplicates the memtable dedups anyway. LSMs pay for cheap writes
with read and write amplification; that's the whole trade.
