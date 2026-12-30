//! SSTable: an immutable, sorted run of key/value entries on disk.
//!
//! Layout: `[entries][footer]` where each entry is
//! `u32 klen | key | u32 vlen | value` (`vlen == TOMBSTONE` means deleted,
//! no value bytes follow). The 24-byte footer is
//! `u64 entry_count | u64 data_len | u32 magic | u32 crc32`, where crc32
//! covers every byte before the crc field itself and data_len is the
//! offset where the footer begins.
//!
//! Files are written to `<name>.tmp` then renamed, so a crash can never
//! leave a partially-written SSTable visible under its final name.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use crate::crc32::crc32;

const TOMBSTONE: u32 = u32::MAX;
const MAGIC: u32 = 0x4C53_5354; // "LSST"
const FOOTER_LEN: u64 = 24;

/// One parsed entry. `None` value = tombstone.
type Entry = (Vec<u8>, Option<Vec<u8>>);

pub struct Sstable {
    file: File,
    path: PathBuf,
    /// Sorted `(key, byte_offset)` for every entry — keys only, values are
    /// read from disk on demand. This is the in-memory index.
    index: Vec<(Vec<u8>, u64)>,
    entries: u64,
}

impl Sstable {
    /// Serialize `entries` (must already be sorted by key, tombstones as
    /// `None` values) into `dir/sstable-{gen}.db` and return the opened table.
    pub fn create(dir: &Path, gen: u64, entries: &[Entry]) -> io::Result<Self> {
        let path = dir.join(format!("sstable-{gen}.db"));
        let tmp = dir.join(format!("sstable-{gen}.db.tmp"));

        let mut buf = Vec::new();
        for (key, value) in entries {
            put_u32(&mut buf, key.len() as u32);
            buf.extend_from_slice(key);
            match value {
                Some(v) => {
                    put_u32(&mut buf, v.len() as u32);
                    buf.extend_from_slice(v);
                }
                None => put_u32(&mut buf, TOMBSTONE),
            }
        }
        let data_len = buf.len() as u64;
        buf.extend_from_slice(&(entries.len() as u64).to_be_bytes());
        buf.extend_from_slice(&data_len.to_be_bytes());
        buf.extend_from_slice(&MAGIC.to_be_bytes());
        let crc = crc32(&buf);
        buf.extend_from_slice(&crc.to_be_bytes());

        let mut f = File::create(&tmp)?;
        f.write_all(&buf)?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(&tmp, &path)?;

        Self::open(&path)
    }

    /// Open an existing SSTable: verify footer CRC/magic, then scan the
    /// entries once to build the key→offset index.
    pub fn open(path: &Path) -> io::Result<Self> {
        let mut file = File::open(path)?;
        let file_len = file.metadata()?.len();
        if file_len < FOOTER_LEN {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "sstable too small",
            ));
        }

        // Footer: last 24 bytes.
        file.seek(SeekFrom::Start(file_len - FOOTER_LEN))?;
        let mut footer = [0u8; 24];
        file.read_exact(&mut footer)?;
        let count = u64::from_be_bytes(footer[0..8].try_into().unwrap());
        let data_len = u64::from_be_bytes(footer[8..16].try_into().unwrap());
        let magic = u32::from_be_bytes(footer[16..20].try_into().unwrap());
        let expected_crc = u32::from_be_bytes(footer[20..24].try_into().unwrap());
        if magic != MAGIC {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "bad sstable magic",
            ));
        }
        if data_len + FOOTER_LEN != file_len {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "bad sstable length",
            ));
        }
        // CRC covers everything before the crc field.
        let mut head = vec![0u8; (file_len - 4) as usize];
        file.seek(SeekFrom::Start(0))?;
        file.read_exact(&mut head)?;
        if crc32(&head) != expected_crc {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "sstable crc mismatch",
            ));
        }

        // Build index: walk entries, record (key, offset).
        let mut index = Vec::with_capacity(count as usize);
        let mut offset = 0u64;
        for _ in 0..count {
            let (key, entry_len) = read_entry_header(&mut file, offset)?;
            index.push((key, offset));
            offset += entry_len;
        }
        if offset != data_len {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "index length mismatch",
            ));
        }

        Ok(Self {
            file,
            path: path.to_path_buf(),
            index,
            entries: count,
        })
    }

    /// `Ok(None)` = key absent; `Ok(Some(None))` = tombstone; `Ok(Some(Some(v)))` = value.
    pub fn get(&mut self, key: &[u8]) -> io::Result<Option<Option<Vec<u8>>>> {
        let Some(idx) = self
            .index
            .binary_search_by(|(k, _)| k.as_slice().cmp(key))
            .ok()
        else {
            return Ok(None);
        };
        let offset = self.index[idx].1;
        let entry = read_entry_at(&mut self.file, offset)?;
        Ok(Some(entry.1))
    }

    /// All entries in sorted order (values loaded). Used by scan-merge and
    /// (later) compaction.
    pub fn iter_all(&mut self) -> io::Result<Vec<Entry>> {
        self.file.seek(SeekFrom::Start(0))?;
        let mut out = Vec::with_capacity(self.entries as usize);
        for _ in 0..self.entries {
            out.push(read_entry(&mut self.file)?);
        }
        Ok(out)
    }

    pub fn len(&self) -> usize {
        self.index.len()
    }

    pub fn is_empty(&self) -> bool {
        self.index.is_empty()
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

fn put_u32(buf: &mut Vec<u8>, v: u32) {
    buf.extend_from_slice(&v.to_be_bytes());
}

fn get_u32(buf: &[u8]) -> u32 {
    u32::from_be_bytes(buf[..4].try_into().unwrap())
}

/// Read a full entry at the current position. Returns (key, Option<value>).
fn read_entry(file: &mut File) -> io::Result<Entry> {
    let mut len_buf = [0u8; 4];
    file.read_exact(&mut len_buf)?;
    let klen = get_u32(&len_buf) as usize;
    let mut key = vec![0u8; klen];
    file.read_exact(&mut key)?;
    file.read_exact(&mut len_buf)?;
    let vlen = get_u32(&len_buf);
    if vlen == TOMBSTONE {
        return Ok((key, None));
    }
    let mut value = vec![0u8; vlen as usize];
    file.read_exact(&mut value)?;
    Ok((key, Some(value)))
}

/// Read just enough at `offset` to learn the key and total entry length.
fn read_entry_header(file: &mut File, offset: u64) -> io::Result<(Vec<u8>, u64)> {
    file.seek(SeekFrom::Start(offset))?;
    let mut len_buf = [0u8; 4];
    file.read_exact(&mut len_buf)?;
    let klen = get_u32(&len_buf) as usize;
    let mut key = vec![0u8; klen];
    file.read_exact(&mut key)?;
    file.read_exact(&mut len_buf)?;
    let vlen = get_u32(&len_buf);
    let val_len = if vlen == TOMBSTONE { 0 } else { vlen as u64 };
    // skip the value bytes
    file.seek(SeekFrom::Current(val_len as i64))?;
    Ok((key, 4 + klen as u64 + 4 + val_len))
}

fn read_entry_at(file: &mut File, offset: u64) -> io::Result<Entry> {
    file.seek(SeekFrom::Start(offset))?;
    read_entry(file)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn tmpdir() -> PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static N: AtomicU64 = AtomicU64::new(0);
        let d = std::env::temp_dir().join(format!(
            "lsm-kv-sst-test-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn roundtrip_with_tombstones() {
        let dir = tmpdir();
        let entries: Vec<Entry> = vec![
            (b"a".to_vec(), Some(b"1".to_vec())),
            (b"b".to_vec(), None), // tombstone
            (b"c".to_vec(), Some(b"3".to_vec())),
        ];
        let mut t = Sstable::create(&dir, 1, &entries).unwrap();
        assert_eq!(t.len(), 3);
        assert_eq!(t.get(b"a").unwrap(), Some(Some(b"1".to_vec())));
        assert_eq!(t.get(b"b").unwrap(), Some(None));
        assert_eq!(t.get(b"c").unwrap(), Some(Some(b"3".to_vec())));
        assert_eq!(t.get(b"missing").unwrap(), None);
        assert_eq!(t.iter_all().unwrap(), entries);
    }

    #[test]
    fn rejects_corrupt_file() {
        let dir = tmpdir();
        let entries: Vec<Entry> = vec![(b"a".to_vec(), Some(b"1".to_vec()))];
        let t = Sstable::create(&dir, 1, &entries).unwrap();
        let path = dir.join("sstable-1.db");
        drop(t);
        // Flip a byte in the middle of the file.
        let mut bytes = std::fs::read(&path).unwrap();
        bytes[10] ^= 0xFF;
        std::fs::write(&path, bytes).unwrap();
        assert!(Sstable::open(&path).is_err());
    }

    #[test]
    fn no_tmp_file_left_behind() {
        let dir = tmpdir();
        let entries: Vec<Entry> = vec![(b"a".to_vec(), Some(b"1".to_vec()))];
        let _t = Sstable::create(&dir, 7, &entries).unwrap();
        assert!(dir.join("sstable-7.db").exists());
        assert!(!dir.join("sstable-7.db.tmp").exists());
    }
}
