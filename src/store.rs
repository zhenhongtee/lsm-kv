//! Store: WAL + in-memory sorted memtable. SSTable flush arrives in Slice 2.

use std::collections::BTreeMap;
use std::io;
use std::path::Path;

use crate::wal::{Record, Wal};

pub struct Store {
    wal: Wal,
    memtable: BTreeMap<Vec<u8>, Option<Vec<u8>>>,
}

impl Store {
    /// Open (or create) a store in `dir`. Replays the WAL into the memtable
    /// and truncates any torn tail so subsequent appends start clean.
    pub fn open(dir: &Path) -> io::Result<Self> {
        let mut wal = Wal::open(dir)?;
        let (records, good_len) = wal.replay()?;
        let file_len = std::fs::metadata(wal.path())?.len();
        if good_len < file_len {
            wal.truncate_to(good_len)?;
        }

        let mut memtable = BTreeMap::new();
        for record in records {
            match record {
                Record::Put { key, value } => {
                    memtable.insert(key, Some(value));
                }
                Record::Delete { key } => {
                    memtable.insert(key, None);
                }
            }
        }
        Ok(Self { wal, memtable })
    }

    pub fn put(&mut self, key: &[u8], value: &[u8]) -> io::Result<()> {
        self.wal.append(&Record::Put {
            key: key.to_vec(),
            value: value.to_vec(),
        })?;
        self.memtable.insert(key.to_vec(), Some(value.to_vec()));
        Ok(())
    }

    /// Returns `Ok(None)` for missing keys and for tombstoned deletes.
    pub fn get(&self, key: &[u8]) -> Option<&[u8]> {
        self.memtable.get(key).and_then(|v| v.as_deref())
    }

    pub fn delete(&mut self, key: &[u8]) -> io::Result<()> {
        self.wal.append(&Record::Delete { key: key.to_vec() })?;
        self.memtable.insert(key.to_vec(), None);
        Ok(())
    }

    /// Live entries currently in the memtable (tombstones included).
    pub fn memtable_len(&self) -> usize {
        self.memtable.len()
    }

    /// Iterate live (non-tombstoned) entries with `start <= key < end`.
    /// `end` of `None` means unbounded.
    pub fn scan<'a>(
        &'a self,
        start: &[u8],
        end: Option<&'a [u8]>,
    ) -> impl Iterator<Item = (&'a [u8], &'a [u8])> + 'a {
        self.memtable
            .range::<Vec<u8>, _>(start.to_vec()..)
            .take_while(move |(k, _)| end.is_none_or(|e| k.as_slice() < e))
            .filter_map(|(k, v)| v.as_ref().map(|v| (k.as_slice(), v.as_slice())))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmpdir() -> std::path::PathBuf {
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
        assert_eq!(s.get(b"a"), Some(&b"1"[..]));
        assert_eq!(s.get(b"b"), None);
        let keys: Vec<_> = s.scan(b"", None).map(|(k, _)| k.to_vec()).collect();
        assert_eq!(keys, vec![b"a".to_vec(), b"c".to_vec()]);
        let ranged: Vec<_> = s.scan(b"a", Some(b"c")).map(|(k, _)| k.to_vec()).collect();
        assert_eq!(ranged, vec![b"a".to_vec()]);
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
        let s = Store::open(&dir).unwrap();
        assert_eq!(s.get(b"x"), None);
        assert_eq!(s.get(b"y"), Some(&b"20"[..]));
    }
}
