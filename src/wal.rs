//! Append-only write-ahead log. Frame: `u32 payload_len | u32 crc32(payload) | payload`.
//! Payload: `tag(u8) | key_len(u32 BE) | key | [val_len(u32 BE) | val]`.
//! tag 0 = put, tag 1 = delete (tombstone).

use std::fs::{File, OpenOptions};
use std::io::{self, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use crate::crc32::crc32;

const TAG_PUT: u8 = 0;
const TAG_DELETE: u8 = 1;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Record {
    Put { key: Vec<u8>, value: Vec<u8> },
    Delete { key: Vec<u8> },
}

pub struct Wal {
    file: File,
    path: PathBuf,
}

impl Wal {
    pub fn open(dir: &Path) -> io::Result<Self> {
        std::fs::create_dir_all(dir)?;
        let path = dir.join("wal.log");
        let file = OpenOptions::new().create(true).append(true).open(&path)?;
        Ok(Self { file, path })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Append one framed record and flush to the OS. Returns error on IO failure.
    pub fn append(&mut self, record: &Record) -> io::Result<()> {
        let payload = encode(record);
        let mut frame = Vec::with_capacity(8 + payload.len());
        frame.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        frame.extend_from_slice(&crc32(&payload).to_be_bytes());
        frame.extend_from_slice(&payload);
        self.file.write_all(&frame)?;
        self.file.flush()
    }

    /// Read all complete, CRC-valid records. A torn tail (partial frame or
    /// bad CRC) stops iteration and returns the byte offset of the first bad
    /// frame so the caller can truncate it.
    pub fn replay(&self) -> io::Result<(Vec<Record>, u64)> {
        let mut reader = BufReader::new(File::open(&self.path)?);
        let mut records = Vec::new();
        let mut offset = 0u64;
        loop {
            let mut len_buf = [0u8; 4];
            match reader.read_exact(&mut len_buf) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => break,
                Err(e) => return Err(e),
            }
            let payload_len = u32::from_be_bytes(len_buf) as usize;
            let mut crc_buf = [0u8; 4];
            if reader.read_exact(&mut crc_buf).is_err() {
                break; // torn: header incomplete
            }
            let mut payload = vec![0u8; payload_len];
            if reader.read_exact(&mut payload).is_err() {
                break; // torn: payload incomplete
            }
            if crc32(&payload) != u32::from_be_bytes(crc_buf) {
                break; // corrupt frame — treat rest as torn tail
            }
            if let Some(record) = decode(&payload) {
                records.push(record);
            }
            offset += 8 + payload_len as u64;
        }
        Ok((records, offset))
    }

    /// Truncate the log to `len` bytes (used to drop a torn tail on open).
    pub fn truncate_to(&mut self, len: u64) -> io::Result<()> {
        self.file.set_len(len)?;
        self.file.seek(SeekFrom::Start(len))?;
        Ok(())
    }
}

fn encode(record: &Record) -> Vec<u8> {
    match record {
        Record::Put { key, value } => {
            let mut p = Vec::with_capacity(1 + 4 + key.len() + 4 + value.len());
            p.push(TAG_PUT);
            p.extend_from_slice(&(key.len() as u32).to_be_bytes());
            p.extend_from_slice(key);
            p.extend_from_slice(&(value.len() as u32).to_be_bytes());
            p.extend_from_slice(value);
            p
        }
        Record::Delete { key } => {
            let mut p = Vec::with_capacity(1 + 4 + key.len());
            p.push(TAG_DELETE);
            p.extend_from_slice(&(key.len() as u32).to_be_bytes());
            p.extend_from_slice(key);
            p
        }
    }
}

fn decode(payload: &[u8]) -> Option<Record> {
    let (&tag, rest) = payload.split_first()?;
    if rest.len() < 4 {
        return None;
    }
    let key_len = u32::from_be_bytes(rest[..4].try_into().ok()?) as usize;
    let rest = &rest[4..];
    if rest.len() < key_len {
        return None;
    }
    let key = rest[..key_len].to_vec();
    let rest = &rest[key_len..];
    match tag {
        TAG_PUT => {
            if rest.len() < 4 {
                return None;
            }
            let val_len = u32::from_be_bytes(rest[..4].try_into().ok()?) as usize;
            if rest.len() - 4 < val_len {
                return None;
            }
            Some(Record::Put {
                key,
                value: rest[4..4 + val_len].to_vec(),
            })
        }
        TAG_DELETE => Some(Record::Delete { key }),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn tmpdir() -> PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static N: AtomicU64 = AtomicU64::new(0);
        let d = std::env::temp_dir().join(format!(
            "lsm-kv-wal-test-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn roundtrip_records() {
        let dir = tmpdir();
        let mut wal = Wal::open(&dir).unwrap();
        wal.append(&Record::Put {
            key: b"a".to_vec(),
            value: b"1".to_vec(),
        })
        .unwrap();
        wal.append(&Record::Delete { key: b"b".to_vec() }).unwrap();
        let (records, _) = wal.replay().unwrap();
        assert_eq!(
            records,
            vec![
                Record::Put {
                    key: b"a".to_vec(),
                    value: b"1".to_vec()
                },
                Record::Delete { key: b"b".to_vec() }
            ]
        );
    }

    #[test]
    fn torn_tail_is_detected() {
        let dir = tmpdir();
        let mut wal = Wal::open(&dir).unwrap();
        wal.append(&Record::Put {
            key: b"a".to_vec(),
            value: b"1".to_vec(),
        })
        .unwrap();
        // Simulate a torn write: append garbage bytes directly.
        let mut f = OpenOptions::new().append(true).open(wal.path()).unwrap();
        f.write_all(&[0xDE, 0xAD, 0xBE]).unwrap();
        drop(f);

        let wal2 = Wal::open(&dir).unwrap();
        let (records, good_len) = wal2.replay().unwrap();
        assert_eq!(records.len(), 1);
        // Truncate the torn tail and confirm clean replay.
        let mut wal3 = Wal::open(&dir).unwrap();
        wal3.truncate_to(good_len).unwrap();
        let (records2, _) = wal3.replay().unwrap();
        assert_eq!(records2.len(), 1);
    }
}
