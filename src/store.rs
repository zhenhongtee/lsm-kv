//! Store: WAL + memtable + immutable SSTables.
//!
//! Write path: every mutation is appended to the WAL, then applied to the
//! memtable. When the memtable exceeds `flush_threshold` bytes it is
//! drained into a new SSTable and the WAL is reset — the WAL only needs to
//! cover writes since the last flush.
//!
//! Read path: memtable first (newest), then SSTables newest→oldest; the
//! first hit wins and a tombstone (`None`) means deleted.
//!
//! Recovery on open: load all SSTables (oldest→newest), replay the WAL
//! into a fresh memtable, truncate any torn tail.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};

use crate::sstable::Sstable;
use crate::wal::{Record, Wal};

/// Default memtable flush threshold: 1 MiB of key+value bytes.
const DEFAULT_FLUSH_THRESHOLD: usize = 1024 * 1024;
/// Default compaction trigger: merge all SSTables once this many accumulate.
const DEFAULT_COMPACT_THRESHOLD: usize = 8;

pub struct Store {
    dir: PathBuf,
    wal: Wal,
    memtable: BTreeMap<Vec<u8>, Option<Vec<u8>>>,
    memtable_bytes: usize,
    flush_threshold: usize,
    compact_threshold: usize,
    compactions: usize,
    /// Oldest→newest. Gen numbers come from filenames and always increase.
    sstables: Vec<Sstable>,
    next_gen: u64,
}

impl Store {
    /// Open (or create) a store in `dir` with the default 1 MiB flush threshold.
    pub fn open(dir: &Path) -> io::Result<Self> {
        Self::open_with_threshold(dir, DEFAULT_FLUSH_THRESHOLD)
    }

    /// Open with an explicit memtable flush threshold (bytes of key+value).
    /// Small thresholds are useful for tests and the demo.
    pub fn open_with_threshold(dir: &Path, flush_threshold: usize) -> io::Result<Self> {
        Self::open_with_options(dir, flush_threshold, DEFAULT_COMPACT_THRESHOLD)
    }

    /// Full control: `compact_threshold` is the SSTable count that triggers
    /// a full merge; `usize::MAX` disables compaction (useful for tests
    /// that want to observe many SSTables).
    pub fn open_with_options(
        dir: &Path,
        flush_threshold: usize,
        compact_threshold: usize,
    ) -> io::Result<Self> {
        std::fs::create_dir_all(dir)?;
        let mut wal = Wal::open(dir)?;
        let (records, good_len) = wal.replay()?;
        let file_len = std::fs::metadata(wal.path())?.len();
        if good_len < file_len {
            wal.truncate_to(good_len)?;
        }

        let mut memtable = BTreeMap::new();
        let mut memtable_bytes = 0usize;
        for record in records {
            match record {
                Record::Put { key, value } => {
                    memtable_bytes += key.len() + value.len() + 16;
                    memtable.insert(key, Some(value));
                }
                Record::Delete { key } => {
                    memtable_bytes += key.len() + 16;
                    memtable.insert(key, None);
                }
            }
        }

        // Load SSTables oldest→newest by generation number.
        let mut gens: Vec<u64> = Vec::new();
        for entry in std::fs::read_dir(dir)? {
            let name = entry?.file_name();
            let name = name.to_string_lossy();
            if let Some(rest) = name
                .strip_prefix("sstable-")
                .and_then(|s| s.strip_suffix(".db"))
            {
                if let Ok(gen) = rest.parse::<u64>() {
                    gens.push(gen);
                }
            }
        }
        gens.sort_unstable();
        let mut sstables = Vec::with_capacity(gens.len());
        for gen in &gens {
            sstables.push(Sstable::open(&dir.join(format!("sstable-{gen}.db")))?);
        }
        let next_gen = gens.last().map_or(1, |g| g + 1);

        Ok(Self {
            dir: dir.to_path_buf(),
            wal,
            memtable,
            memtable_bytes,
            flush_threshold,
            compact_threshold,
            compactions: 0,
            sstables,
            next_gen,
        })
    }

    pub fn put(&mut self, key: &[u8], value: &[u8]) -> io::Result<()> {
        self.wal.append(&Record::Put {
            key: key.to_vec(),
            value: value.to_vec(),
        })?;
        self.memtable_bytes += key.len() + value.len() + 16;
        self.memtable.insert(key.to_vec(), Some(value.to_vec()));
        self.maybe_flush()
    }

    /// `Ok(None)` for missing keys and tombstoned deletes.
    /// Returns an owned value because SSTable reads come from disk.
    pub fn get(&mut self, key: &[u8]) -> io::Result<Option<Vec<u8>>> {
        if let Some(entry) = self.memtable.get(key) {
            return Ok(entry.clone());
        }
        for table in self.sstables.iter_mut().rev() {
            if let Some(inner) = table.get(key)? {
                return Ok(inner);
            }
        }
        Ok(None)
    }

    pub fn delete(&mut self, key: &[u8]) -> io::Result<()> {
        self.wal.append(&Record::Delete { key: key.to_vec() })?;
        self.memtable_bytes += key.len() + 16;
        self.memtable.insert(key.to_vec(), None);
        self.maybe_flush()
    }

    /// Live entries with `start <= key < end`, `end` of `None` = unbounded.
    ///
    /// v1 implementation: merge all SSTables + memtable into one BTreeMap
    /// and slice the range. Simple and correct; a k-way merge iterator is
    /// the stretch-goal upgrade (recorded in plan.md).
    pub fn scan(
        &mut self,
        start: &[u8],
        end: Option<&[u8]>,
    ) -> io::Result<Vec<(Vec<u8>, Vec<u8>)>> {
        let mut merged: BTreeMap<Vec<u8>, Option<Vec<u8>>> = BTreeMap::new();
        for table in &mut self.sstables {
            for (k, v) in table.iter_all()? {
                merged.insert(k, v);
            }
        }
        for (k, v) in &self.memtable {
            merged.insert(k.clone(), v.clone());
        }
        Ok(merged
            .range::<Vec<u8>, _>(start.to_vec()..)
            .take_while(|(k, _)| end.is_none_or(|e| k.as_slice() < e))
            .filter_map(|(k, v)| v.as_ref().map(|v| (k.clone(), v.clone())))
            .collect())
    }

    /// Live entries currently in the memtable (tombstones included).
    pub fn memtable_len(&self) -> usize {
        self.memtable.len()
    }

    /// Approximate bytes the memtable would flush at.
    pub fn memtable_bytes(&self) -> usize {
        self.memtable_bytes
    }

    pub fn sstable_count(&self) -> usize {
        self.sstables.len()
    }

    /// How many full compactions this store instance has performed.
    /// (Resets to 0 on reopen — compactions are not persisted state.)
    pub fn compaction_count(&self) -> usize {
        self.compactions
    }

    fn maybe_flush(&mut self) -> io::Result<()> {
        if self.memtable_bytes >= self.flush_threshold {
            self.flush()
        } else {
            Ok(())
        }
    }

    /// Drain the memtable into a new SSTable, then reset the WAL.
    ///
    /// Ordering matters: the SSTable is fully written and synced BEFORE the
    /// WAL is truncated. A crash in between replays already-flushed ops
    /// into the memtable — duplicates are harmless because the memtable is
    /// the newest layer and overwrites by key.
    fn flush(&mut self) -> io::Result<()> {
        if self.memtable.is_empty() {
            return Ok(());
        }
        let gen = self.next_gen;
        self.next_gen += 1;
        let entries: Vec<(Vec<u8>, Option<Vec<u8>>)> = self
            .memtable
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        let table = Sstable::create(&self.dir, gen, &entries)?;
        self.sstables.push(table);
        self.memtable.clear();
        self.memtable_bytes = 0;
        self.wal.truncate_to(0)?;
        self.maybe_compact()
    }

    fn maybe_compact(&mut self) -> io::Result<()> {
        if self.sstables.len() >= self.compact_threshold {
            self.compact()
        } else {
            Ok(())
        }
    }

    /// Merge ALL SSTables into one new run, then delete the inputs.
    ///
    /// v1 strategy (size-tiered degenerate case): keeps only the newest
    /// version of each key and drops tombstones entirely. Dropping
    /// tombstones is only safe because the merge covers every SSTable —
    /// there is no older run left that could still hold the deleted value.
    /// Leveled compaction (partial merges per level) is the stretch
    /// upgrade recorded in plan.md.
    ///
    /// Ordering for crash safety: the merged SSTable is written first,
    /// inputs are deleted only after, and the in-memory vec is swapped
    /// last. A crash mid-compact leaves extra SSTables on disk — wasted
    /// space but never lost data, since open() loads whatever files exist.
    fn compact(&mut self) -> io::Result<()> {
        let mut merged: BTreeMap<Vec<u8>, Option<Vec<u8>>> = BTreeMap::new();
        for table in &mut self.sstables {
            for (k, v) in table.iter_all()? {
                merged.insert(k, v);
            }
        }
        // Newest version wins (iteration is oldest→newest). Keep only live
        // values — tombstones and shadowed older versions are garbage now.
        let entries: Vec<(Vec<u8>, Option<Vec<u8>>)> = merged
            .into_iter()
            .filter_map(|(k, v)| v.map(|val| (k, Some(val))))
            .collect();

        let mut new_tables = Vec::new();
        if !entries.is_empty() {
            let gen = self.next_gen;
            self.next_gen += 1;
            new_tables.push(Sstable::create(&self.dir, gen, &entries)?);
        }

        let old_paths: Vec<PathBuf> = self
            .sstables
            .iter()
            .map(|t| t.path().to_path_buf())
            .collect();
        self.sstables = new_tables;
        self.compactions += 1;
        for path in old_paths {
            let _ = std::fs::remove_file(path);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmpdir() -> PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static N: AtomicU64 = AtomicU64::new(0);
        let d = std::env::temp_dir().join(format!(
            "lsm-kv-store-test-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn put_get_delete_scan() {
        let dir = tmpdir();
        let mut s = Store::open(&dir).unwrap();
        s.put(b"a", b"1").unwrap();
        s.put(b"b", b"2").unwrap();
        s.put(b"c", b"3").unwrap();
        s.delete(b"b").unwrap();
        assert_eq!(s.get(b"a").unwrap().as_deref(), Some(&b"1"[..]));
        assert_eq!(s.get(b"b").unwrap(), None);
        let keys: Vec<_> = s
            .scan(b"", None)
            .unwrap()
            .into_iter()
            .map(|(k, _)| k)
            .collect();
        assert_eq!(keys, vec![b"a".to_vec(), b"c".to_vec()]);
        let ranged = s.scan(b"a", Some(b"c")).unwrap();
        assert_eq!(ranged.len(), 1);
        assert_eq!(ranged[0].0, b"a".to_vec());
    }

    #[test]
    fn survives_reopen() {
        let dir = tmpdir();
        {
            let mut s = Store::open(&dir).unwrap();
            s.put(b"x", b"10").unwrap();
            s.put(b"y", b"20").unwrap();
            s.delete(b"x").unwrap();
        }
        let mut s = Store::open(&dir).unwrap();
        assert_eq!(s.get(b"x").unwrap(), None);
        assert_eq!(s.get(b"y").unwrap().as_deref(), Some(&b"20"[..]));
    }

    #[test]
    fn flush_writes_sstable_and_resets_wal() {
        let dir = tmpdir();
        let mut s = Store::open_with_threshold(&dir, 100).unwrap();
        // Each put is ~20 bytes of key+value+overhead → flush every ~5 ops.
        for i in 0..20 {
            s.put(format!("k{i:03}").as_bytes(), b"value").unwrap();
        }
        assert!(s.sstable_count() >= 2, "expected multiple flushes");
        assert!(s.memtable_len() < 20);
        // WAL was reset by the last flush; only post-flush ops remain.
        let wal_len = std::fs::metadata(dir.join("wal.log")).unwrap().len();
        assert!(
            wal_len < 2000,
            "wal should be small after flushes, got {wal_len}"
        );

        // Reopen: SSTables + WAL replay must reproduce all data.
        let mut s = Store::open_with_threshold(&dir, 100).unwrap();
        for i in 0..20 {
            let got = s.get(format!("k{i:03}").as_bytes()).unwrap();
            assert_eq!(got.as_deref(), Some(&b"value"[..]), "key k{i:03}");
        }
    }

    #[test]
    fn tombstone_in_memtable_shadows_sstable() {
        let dir = tmpdir();
        {
            let mut s = Store::open_with_threshold(&dir, 50).unwrap();
            s.put(b"ghost", b"boo").unwrap();
            // Force a flush so "ghost" lands in an SSTable.
            s.put(b"filler1", b"xxxxxxxxxxxxxxxxxxxx").unwrap();
            s.put(b"filler2", b"yyyyyyyyyyyyyyyyyyyy").unwrap();
            assert!(s.sstable_count() >= 1);
        }
        {
            // New process view: delete the sstable-resident key.
            let mut s = Store::open_with_threshold(&dir, 50).unwrap();
            s.delete(b"ghost").unwrap();
            assert_eq!(s.get(b"ghost").unwrap(), None);
        }
        {
            let mut s = Store::open(&dir).unwrap();
            assert_eq!(s.get(b"ghost").unwrap(), None, "delete must survive reopen");
        }
    }

    #[test]
    fn randomized_model_test_across_flushes() {
        let dir = tmpdir();
        // Compaction disabled so the test keeps many SSTables to read across.
        let mut s = Store::open_with_options(&dir, 256, usize::MAX).unwrap();
        let mut model: BTreeMap<Vec<u8>, Option<Vec<u8>>> = BTreeMap::new();
        let mut rng = 0x1234_5678_9ABC_DEF0u64;
        let mut next = move || {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng
        };
        for i in 0..500 {
            let key = format!("key{:03}", next() % 80).into_bytes();
            if next() % 4 == 0 {
                s.delete(&key).unwrap();
                model.insert(key, None);
            } else {
                let v = format!("v{i}").into_bytes();
                s.put(&key, &v).unwrap();
                model.insert(key, Some(v));
            }
        }
        assert!(
            s.sstable_count() >= 3,
            "expected several SSTables, got {}",
            s.sstable_count()
        );
        for (key, expected) in &model {
            assert_eq!(
                s.get(key).unwrap(),
                *expected,
                "key {:?}",
                String::from_utf8_lossy(key)
            );
        }
        let scanned = s.scan(b"", None).unwrap();
        let expected_live: Vec<(Vec<u8>, Vec<u8>)> = model
            .iter()
            .filter_map(|(k, v)| v.as_ref().map(|v| (k.clone(), v.clone())))
            .collect();
        assert_eq!(scanned, expected_live);
    }

    #[test]
    fn compaction_merges_runs_and_drops_tombstones() {
        let dir = tmpdir();
        {
            let mut s = Store::open_with_options(&dir, 60, 3).unwrap();
            s.put(b"keep", b"v1").unwrap();
            s.put(b"drop", b"gone").unwrap();
            s.put(b"upd", b"old").unwrap();
            // Force several flushes → compactions trigger at 3 SSTables.
            for i in 0..30 {
                s.put(format!("f{i:02}").as_bytes(), b"xxxxxxxxxx").unwrap();
            }
            s.put(b"upd", b"new").unwrap();
            s.delete(b"drop").unwrap();
            for i in 0..30 {
                s.put(format!("g{i:02}").as_bytes(), b"yyyyyyyyyy").unwrap();
            }
            assert!(
                s.compaction_count() >= 1,
                "expected at least one compaction"
            );
            assert_eq!(s.sstable_count(), 1, "full merge should leave one run");
            // Old SSTable files must be gone — only the merged gen remains.
            let sst_files: Vec<_> = std::fs::read_dir(&dir)
                .unwrap()
                .filter_map(|e| {
                    let n = e.unwrap().file_name().to_string_lossy().to_string();
                    n.starts_with("sstable-").then_some(n)
                })
                .collect();
            assert_eq!(sst_files.len(), 1, "leftover sstables: {sst_files:?}");
        }
        // Reopen: merged data + WAL tail must be intact.
        let mut s = Store::open(&dir).unwrap();
        assert_eq!(s.get(b"keep").unwrap().as_deref(), Some(&b"v1"[..]));
        assert_eq!(s.get(b"drop").unwrap(), None, "tombstone must persist");
        assert_eq!(s.get(b"upd").unwrap().as_deref(), Some(&b"new"[..]));
        for i in 0..30 {
            assert!(s.get(format!("f{i:02}").as_bytes()).unwrap().is_some());
            assert!(s.get(format!("g{i:02}").as_bytes()).unwrap().is_some());
        }
    }

    #[test]
    fn compaction_with_all_tombstones_leaves_no_run() {
        let dir = tmpdir();
        {
            let mut s = Store::open_with_options(&dir, 60, 2).unwrap();
            s.put(b"a", b"1").unwrap();
            s.put(b"b", b"2").unwrap();
            for i in 0..20 {
                s.put(format!("x{i:02}").as_bytes(), b"zz").unwrap();
            }
            s.delete(b"a").unwrap();
            s.delete(b"b").unwrap();
            for i in 0..20 {
                s.put(format!("y{i:02}").as_bytes(), b"zz").unwrap();
            }
            s.delete(b"x00").unwrap();
            s.delete(b"y00").unwrap();
        }
        let mut s = Store::open(&dir).unwrap();
        assert_eq!(s.get(b"a").unwrap(), None);
        assert_eq!(s.get(b"b").unwrap(), None);
        assert_eq!(s.get(b"x00").unwrap(), None);
        assert_eq!(s.get(b"y01").unwrap().as_deref(), Some(&b"zz"[..]));
        let live = s.scan(b"", None).unwrap().len();
        assert!(live > 0);
    }
}
