//! Write-ahead log file: framed, checksummed records addressed by LSN.
//!
//! File layout: a 32-byte header (`RQLWAL\0\x01`, `base_lsn` u64 LE, zeros)
//! followed by frames `len u32 | crc32 u32 | lsn u64 | kind u8 | body`.
//! `len` is the whole frame; the CRC covers everything after the crc field.
//! An LSN is `base_lsn + (file offset - 32)`.

use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

use crate::crc::crc32;
use crate::error::{Error, Result};
use crate::io::FileIo;
use crate::page::{PAGE_SIZE, PageId};

/// Log sequence number: a byte position in the logical, ever-growing log.
pub type Lsn = u64;

const MAGIC: &[u8; 8] = b"RQLWAL\0\x01";
const HEADER_LEN: u64 = 32;
/// len + crc + lsn + kind.
const FRAME_FIXED: usize = 17;
const IMAGE_LEN: usize = PAGE_SIZE - 8;

/// Logical undo information for a key-value change.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UndoOp {
    Put { key: Vec<u8>, old: Option<Vec<u8>> },
    Del { key: Vec<u8>, old: Vec<u8> },
    CreateTree,
}

/// One log record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Record {
    PageDiff {
        page: PageId,
        ranges: Vec<(u16, Vec<u8>)>,
    },
    PageImage {
        page: PageId,
        bytes: Box<[u8; IMAGE_LEN]>,
    },
    MtrEnd,
    Begin {
        txn: u64,
    },
    Undo {
        txn: u64,
        prev: Lsn,
        tree: PageId,
        op: UndoOp,
    },
    Clr {
        txn: u64,
        prev: Lsn,
        undo_next: Lsn,
    },
    Commit {
        txn: u64,
        prev: Lsn,
    },
    Abort {
        txn: u64,
        prev: Lsn,
    },
}

fn put_u64(out: &mut Vec<u8>, v: u64) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn put_bytes(out: &mut Vec<u8>, b: &[u8]) {
    out.extend_from_slice(&(b.len() as u32).to_le_bytes());
    out.extend_from_slice(b);
}

fn encode_op(out: &mut Vec<u8>, op: &UndoOp) {
    match op {
        UndoOp::Put { key, old } => {
            out.push(0);
            put_bytes(out, key);
            match old {
                Some(v) => {
                    out.push(1);
                    put_bytes(out, v);
                }
                None => out.push(0),
            }
        }
        UndoOp::Del { key, old } => {
            out.push(1);
            put_bytes(out, key);
            put_bytes(out, old);
        }
        UndoOp::CreateTree => out.push(2),
    }
}

/// Encodes a record's kind byte and body.
fn encode_body(rec: &Record) -> (u8, Vec<u8>) {
    let mut b = Vec::new();
    let kind = match rec {
        Record::PageDiff { page, ranges } => {
            put_u64(&mut b, page.0);
            b.extend_from_slice(&(ranges.len() as u32).to_le_bytes());
            for (off, data) in ranges {
                b.extend_from_slice(&off.to_le_bytes());
                put_bytes(&mut b, data);
            }
            1
        }
        Record::PageImage { page, bytes } => {
            put_u64(&mut b, page.0);
            b.extend_from_slice(&bytes[..]);
            2
        }
        Record::MtrEnd => 3,
        Record::Begin { txn } => {
            put_u64(&mut b, *txn);
            4
        }
        Record::Undo {
            txn,
            prev,
            tree,
            op,
        } => {
            put_u64(&mut b, *txn);
            put_u64(&mut b, *prev);
            put_u64(&mut b, tree.0);
            encode_op(&mut b, op);
            5
        }
        Record::Clr {
            txn,
            prev,
            undo_next,
        } => {
            put_u64(&mut b, *txn);
            put_u64(&mut b, *prev);
            put_u64(&mut b, *undo_next);
            6
        }
        Record::Commit { txn, prev } => {
            put_u64(&mut b, *txn);
            put_u64(&mut b, *prev);
            7
        }
        Record::Abort { txn, prev } => {
            put_u64(&mut b, *txn);
            put_u64(&mut b, *prev);
            8
        }
    };
    (kind, b)
}

fn encode_frame(lsn: Lsn, rec: &Record) -> Vec<u8> {
    let (kind, body) = encode_body(rec);
    let len = FRAME_FIXED + body.len();
    let mut f = Vec::with_capacity(len);
    f.extend_from_slice(&(len as u32).to_le_bytes());
    f.extend_from_slice(&[0u8; 4]);
    f.extend_from_slice(&lsn.to_le_bytes());
    f.push(kind);
    f.extend_from_slice(&body);
    let crc = crc32(&f[8..]);
    f[4..8].copy_from_slice(&crc.to_le_bytes());
    f
}

/// Decodes the frame at the start of `data`, which must carry LSN `lsn`.
/// Returns the record and the frame length, or `None` if the frame is short,
/// CRC-bad, out of sequence or malformed.
fn parse_frame(data: &[u8], lsn: Lsn) -> Option<(Record, usize)> {
    let flen = u32::from_le_bytes(data.get(..4)?.try_into().ok()?) as usize;
    if flen < FRAME_FIXED {
        return None;
    }
    let frame = data.get(..flen)?;
    let crc = u32::from_le_bytes(frame[4..8].try_into().ok()?);
    if crc != crc32(&frame[8..]) {
        return None;
    }
    if u64::from_le_bytes(frame[8..16].try_into().ok()?) != lsn {
        return None;
    }
    Some((decode_body(frame[16], &frame[FRAME_FIXED..])?, flen))
}

/// Bounds-checked reader over a record body; every getter yields `None` on
/// truncation so a malformed body ends the scan instead of panicking.
struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let end = self.pos.checked_add(n)?;
        let s = self.buf.get(self.pos..end)?;
        self.pos = end;
        Some(s)
    }
    fn u8(&mut self) -> Option<u8> {
        Some(self.take(1)?[0])
    }
    fn u16(&mut self) -> Option<u16> {
        Some(u16::from_le_bytes(self.take(2)?.try_into().ok()?))
    }
    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }
    fn u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }
    fn bytes(&mut self) -> Option<Vec<u8>> {
        let n = self.u32()? as usize;
        Some(self.take(n)?.to_vec())
    }
}

fn decode_op(r: &mut Reader) -> Option<UndoOp> {
    Some(match r.u8()? {
        0 => {
            let key = r.bytes()?;
            let old = match r.u8()? {
                0 => None,
                1 => Some(r.bytes()?),
                _ => return None,
            };
            UndoOp::Put { key, old }
        }
        1 => UndoOp::Del {
            key: r.bytes()?,
            old: r.bytes()?,
        },
        2 => UndoOp::CreateTree,
        _ => return None,
    })
}

fn decode_body(kind: u8, body: &[u8]) -> Option<Record> {
    let mut r = Reader { buf: body, pos: 0 };
    let rec = match kind {
        1 => {
            let page = PageId(r.u64()?);
            let n = r.u32()? as usize;
            let mut ranges = Vec::new();
            for _ in 0..n {
                let off = r.u16()?;
                ranges.push((off, r.bytes()?));
            }
            Record::PageDiff { page, ranges }
        }
        2 => {
            let page = PageId(r.u64()?);
            let bytes: Box<[u8; IMAGE_LEN]> = r
                .take(IMAGE_LEN)?
                .to_vec()
                .into_boxed_slice()
                .try_into()
                .ok()?;
            Record::PageImage { page, bytes }
        }
        3 => Record::MtrEnd,
        4 => Record::Begin { txn: r.u64()? },
        5 => Record::Undo {
            txn: r.u64()?,
            prev: r.u64()?,
            tree: PageId(r.u64()?),
            op: decode_op(&mut r)?,
        },
        6 => Record::Clr {
            txn: r.u64()?,
            prev: r.u64()?,
            undo_next: r.u64()?,
        },
        7 => Record::Commit {
            txn: r.u64()?,
            prev: r.u64()?,
        },
        8 => Record::Abort {
            txn: r.u64()?,
            prev: r.u64()?,
        },
        _ => return None,
    };
    (r.pos == body.len()).then_some(rec)
}

struct Inner {
    file: Box<dyn FileIo>,
    base_lsn: u64,
    /// File offset up to which frames have been written to the file.
    file_end: u64,
    /// File offset up to which frames are known to be synced.
    durable_end: u64,
    /// Appended frames not yet written to the file.
    buf: Vec<u8>,
    /// An I/O failure while writing, syncing, truncating or resetting left
    /// the file in an unknown state: every later operation fails.
    poisoned: bool,
}

impl Inner {
    fn end_offset(&self) -> u64 {
        self.file_end + self.buf.len() as u64
    }

    fn lsn_at(&self, off: u64) -> Lsn {
        self.base_lsn + (off - HEADER_LEN)
    }

    fn check(&self) -> Result<()> {
        if self.poisoned {
            Err(Error::WalPoisoned)
        } else {
            Ok(())
        }
    }

    /// Passes `r` through, poisoning the log if it is an error.
    fn poison_on_err<T>(&mut self, r: Result<T>) -> Result<T> {
        if r.is_err() {
            self.poisoned = true;
        }
        r
    }

    fn write_header(&mut self) -> Result<()> {
        let mut h = [0u8; HEADER_LEN as usize];
        h[..8].copy_from_slice(MAGIC);
        h[8..16].copy_from_slice(&self.base_lsn.to_le_bytes());
        self.file.write_at(0, &h)
    }

    /// Reads valid frames from the file; returns them with the offset just
    /// past the last valid one.
    fn scan_file(&mut self) -> Result<(Vec<(Lsn, Record)>, u64)> {
        let len = self.file.len()?;
        let mut data = vec![0u8; len.saturating_sub(HEADER_LEN) as usize];
        let n = self.file.read_at(HEADER_LEN, &mut data)?;
        data.truncate(n);
        let mut out = Vec::new();
        let mut pos = 0usize;
        while let Some((rec, flen)) = parse_frame(&data[pos..], self.base_lsn + pos as u64) {
            out.push((self.base_lsn + pos as u64, rec));
            pos += flen;
        }
        Ok((out, HEADER_LEN + pos as u64))
    }

    fn truncate_at(&mut self, off: u64) -> Result<()> {
        self.file.set_len(off)?;
        self.file.sync()?;
        self.buf.clear();
        self.file_end = off;
        self.durable_end = off;
        Ok(())
    }

    /// Writes the whole buffer to the file (no sync).
    fn write_buf(&mut self) -> Result<()> {
        if self.buf.is_empty() {
            return Ok(());
        }
        let off = self.file_end;
        let buf = std::mem::take(&mut self.buf);
        if let Err(e) = self.file.write_at(off, &buf) {
            self.buf = buf;
            return Err(e);
        }
        self.file_end += buf.len() as u64;
        Ok(())
    }

    fn flush(&mut self) -> Result<()> {
        self.write_buf()?;
        self.file.sync()?;
        self.durable_end = self.file_end;
        Ok(())
    }

    /// Empties the log with `base_lsn` = the old end LSN. The new header is
    /// made durable *before* the file is shortened: a crash in between
    /// leaves the new base with stale frames whose LSNs no longer match (so
    /// they are never replayed, and the next open cuts them), never the old
    /// base with an empty log (LSNs going back).
    fn reset(&mut self) -> Result<()> {
        self.base_lsn = self.lsn_at(self.end_offset());
        self.buf.clear();
        self.write_header()?;
        self.file.sync()?;
        self.file.set_len(HEADER_LEN)?;
        self.file.sync()?;
        self.file_end = HEADER_LEN;
        self.durable_end = HEADER_LEN;
        Ok(())
    }
}

/// The write-ahead log. Appends are buffered; `flush_to` makes them durable.
///
/// After an I/O failure in `flush_to`, `write_to`, `truncate_to` or `reset`
/// the log is *poisoned*: what reached the file is unknown, so every later
/// operation fails with `Error::WalPoisoned` until the database is reopened
/// (and recovered).
pub struct Wal {
    inner: Mutex<Inner>,
}

impl Wal {
    /// Opens a log file, creating the header if the file is empty (or holds
    /// only a torn header). Any garbage after the last valid record is cut off.
    pub fn open(file: Box<dyn FileIo>) -> Result<Wal> {
        let mut inner = Inner {
            file,
            base_lsn: 0,
            file_end: HEADER_LEN,
            durable_end: HEADER_LEN,
            buf: Vec::new(),
            poisoned: false,
        };
        let len = inner.file.len()?;
        if len < HEADER_LEN {
            inner.file.set_len(0)?;
            inner.write_header()?;
            inner.file.sync()?;
        } else {
            let mut h = [0u8; HEADER_LEN as usize];
            if inner.file.read_at(0, &mut h)? < h.len() || &h[..8] != MAGIC {
                return Err(Error::Corrupt("bad write-ahead log header".into()));
            }
            inner.base_lsn = u64::from_le_bytes(h[8..16].try_into().expect("8 bytes"));
            let (_, end) = inner.scan_file()?;
            if end < len {
                inner.truncate_at(end)?;
            } else {
                // The bytes may have been written without a sync (NoSync
                // commit, kill before fsync, failed fsync): make them durable
                // before recovery trusts them and writes pages that depend on
                // them.
                inner.file.sync()?;
                inner.file_end = end;
                inner.durable_end = end;
            }
        }
        Ok(Wal {
            inner: Mutex::new(inner),
        })
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Buffers `recs` and returns each record's LSN. Does not touch the file.
    pub fn append(&self, recs: &[Record]) -> Result<Vec<Lsn>> {
        let mut g = self.lock();
        g.check()?;
        let mut lsns = Vec::with_capacity(recs.len());
        for rec in recs {
            let lsn = g.lsn_at(g.end_offset());
            let frame = encode_frame(lsn, rec);
            g.buf.extend_from_slice(&frame);
            lsns.push(lsn);
        }
        Ok(lsns)
    }

    /// The LSN the next appended record will get.
    pub fn end_lsn(&self) -> Lsn {
        let g = self.lock();
        g.lsn_at(g.end_offset())
    }

    /// The size of the log in bytes, header and buffered records included.
    pub fn size(&self) -> u64 {
        self.lock().end_offset()
    }

    /// The LSN up to which the log is durable: every record that starts
    /// below it is complete in the synced file.
    pub fn durable_lsn(&self) -> Lsn {
        let g = self.lock();
        g.lsn_at(g.durable_end)
    }

    /// Makes the log durable through `lsn` (the whole buffer is written).
    /// A no-op if that much is already durable.
    pub fn flush_to(&self, lsn: Lsn) -> Result<()> {
        let mut g = self.lock();
        g.check()?;
        if g.lsn_at(g.durable_end) >= lsn.min(g.lsn_at(g.end_offset())) {
            return Ok(());
        }
        let r = g.flush();
        g.poison_on_err(r)
    }

    /// Writes the buffered records to the file *without* syncing, if the
    /// file does not already hold everything below `lsn`. The records then
    /// survive a process crash but not a power loss (`FlushPolicy::NoSync`).
    pub fn write_to(&self, lsn: Lsn) -> Result<()> {
        let mut g = self.lock();
        g.check()?;
        if g.lsn_at(g.file_end) >= lsn {
            return Ok(());
        }
        let r = g.write_buf();
        g.poison_on_err(r)
    }

    /// Reads the record that starts at `lsn`, from the unflushed buffer or
    /// the file. Fails with `Corrupt` if no valid record starts there.
    pub fn read_at(&self, lsn: Lsn) -> Result<Record> {
        let mut g = self.lock();
        g.check()?;
        let bad = || Error::Corrupt(format!("no log record at lsn {lsn}"));
        if lsn < g.base_lsn || lsn >= g.lsn_at(g.end_offset()) {
            return Err(bad());
        }
        let off = HEADER_LEN + (lsn - g.base_lsn);
        if off >= g.file_end {
            let pos = (off - g.file_end) as usize;
            return parse_frame(&g.buf[pos..], lsn)
                .map(|(rec, _)| rec)
                .ok_or_else(bad);
        }
        let mut head = [0u8; 4];
        if g.file.read_at(off, &mut head)? < head.len() {
            return Err(bad());
        }
        let flen = u32::from_le_bytes(head) as usize;
        if flen < FRAME_FIXED || off + flen as u64 > g.file_end {
            return Err(bad());
        }
        let mut frame = vec![0u8; flen];
        if g.file.read_at(off, &mut frame)? < flen {
            return Err(bad());
        }
        parse_frame(&frame, lsn).map(|(rec, _)| rec).ok_or_else(bad)
    }

    /// Reads the records stored in the *file* (not the unflushed buffer); meant
    /// for recovery, when the buffer is empty. Stops at the first short,
    /// CRC-bad or out-of-sequence record.
    pub fn scan(&self) -> Result<Vec<(Lsn, Record)>> {
        let mut g = self.lock();
        g.check()?;
        Ok(g.scan_file()?.0)
    }

    /// Durably cuts the log at `lsn`, dropping buffered bytes beyond it too.
    pub fn truncate_to(&self, lsn: Lsn) -> Result<()> {
        let mut g = self.lock();
        g.check()?;
        if lsn < g.base_lsn || lsn > g.lsn_at(g.end_offset()) {
            return Err(Error::Corrupt(format!("cannot truncate log to lsn {lsn}")));
        }
        let off = HEADER_LEN + (lsn - g.base_lsn);
        if off > g.file_end {
            // The cut lies inside the unflushed buffer: the file is untouched.
            let keep = (off - g.file_end) as usize;
            g.buf.truncate(keep);
            Ok(())
        } else {
            let r = g.truncate_at(off);
            g.poison_on_err(r)
        }
    }

    /// Empties the log, keeping LSNs monotonic: the new `base_lsn` is the old
    /// end LSN. Buffered records are dropped: flush them first.
    pub fn reset(&self) -> Result<()> {
        let mut g = self.lock();
        g.check()?;
        let r = g.reset();
        g.poison_on_err(r)
    }
}

/// The log path for a data file: the data path with `.wal` appended.
pub fn log_path(data: &Path) -> PathBuf {
    let mut s = data.as_os_str().to_owned();
    s.push(".wal");
    PathBuf::from(s)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::io::SimDisk;

    fn samples() -> Vec<Record> {
        vec![
            Record::Begin { txn: 7 },
            Record::PageDiff {
                page: PageId(3),
                ranges: vec![(0, vec![1, 2, 3]), (500, vec![9; 40]), (9, vec![])],
            },
            Record::PageImage {
                page: PageId(4),
                bytes: Box::new([0xAB; PAGE_SIZE - 8]),
            },
            Record::MtrEnd,
            Record::Undo {
                txn: 7,
                prev: 12,
                tree: PageId(1),
                op: UndoOp::Put {
                    key: b"k".to_vec(),
                    old: Some(b"v".to_vec()),
                },
            },
            Record::Undo {
                txn: 7,
                prev: 13,
                tree: PageId(1),
                op: UndoOp::Put {
                    key: b"k".to_vec(),
                    old: None,
                },
            },
            Record::Undo {
                txn: 7,
                prev: 14,
                tree: PageId(2),
                op: UndoOp::Del {
                    key: b"a".to_vec(),
                    old: b"b".to_vec(),
                },
            },
            Record::Undo {
                txn: 7,
                prev: 15,
                tree: PageId(2),
                op: UndoOp::CreateTree,
            },
            Record::Clr {
                txn: 7,
                prev: 16,
                undo_next: 5,
            },
            Record::Commit { txn: 7, prev: 17 },
            Record::Abort { txn: 8, prev: 0 },
        ]
    }

    fn new_wal(disk: &SimDisk) -> Wal {
        Wal::open(Box::new(disk.file("w"))).unwrap()
    }

    #[test]
    fn records_round_trip() {
        let disk = SimDisk::new(1);
        let wal = new_wal(&disk);
        let recs = samples();
        let lsns = wal.append(&recs).unwrap();
        wal.flush_to(wal.end_lsn()).unwrap();
        let got = wal.scan().unwrap();
        assert_eq!(got.len(), recs.len());
        for (i, (lsn, rec)) in got.iter().enumerate() {
            assert_eq!(*lsn, lsns[i]);
            assert_eq!(*rec, recs[i]);
        }
    }

    #[test]
    fn lsns_are_byte_offsets() {
        let disk = SimDisk::new(1);
        let wal = new_wal(&disk);
        assert_eq!(wal.end_lsn(), 0);
        let l = wal
            .append(&[Record::MtrEnd, Record::Begin { txn: 1 }])
            .unwrap();
        assert_eq!(l[0], 0);
        assert_eq!(l[1], 17); // 4 + 4 + 8 + 1 + empty body
        assert_eq!(wal.end_lsn(), 17 + 25);
        wal.flush_to(wal.end_lsn()).unwrap();
        let mut f = disk.file("w");
        assert_eq!(f.len().unwrap(), 32 + 42);
    }

    #[test]
    fn torn_tail_stops_scan() {
        let disk = SimDisk::new(1);
        let wal = new_wal(&disk);
        let l = wal
            .append(&[Record::Begin { txn: 1 }, Record::Commit { txn: 1, prev: 0 }])
            .unwrap();
        wal.flush_to(wal.end_lsn()).unwrap();
        let full = wal.end_lsn();
        for cut in l[1]..full {
            let mut f = disk.file("w");
            f.set_len(32 + cut).unwrap();
            let got = wal.scan().unwrap();
            assert_eq!(got.len(), 1, "cut at {cut}");
        }
    }

    #[test]
    fn crc_mismatch_stops_scan() {
        let disk = SimDisk::new(1);
        let wal = new_wal(&disk);
        let l = wal
            .append(&[
                Record::Begin { txn: 1 },
                Record::Begin { txn: 2 },
                Record::Begin { txn: 3 },
            ])
            .unwrap();
        wal.flush_to(wal.end_lsn()).unwrap();
        let mut f = disk.file("w");
        let at = 32 + l[1] + 17; // inside the second record's body
        let mut b = [0u8; 1];
        f.read_at(at, &mut b).unwrap();
        f.write_at(at, &[b[0] ^ 0xFF]).unwrap();
        assert_eq!(wal.scan().unwrap().len(), 1);
    }

    #[test]
    fn reset_keeps_lsns_monotonic() {
        let disk = SimDisk::new(1);
        let wal = new_wal(&disk);
        wal.append(&samples()).unwrap();
        wal.flush_to(wal.end_lsn()).unwrap();
        let end = wal.end_lsn();
        wal.reset().unwrap();
        assert_eq!(wal.end_lsn(), end);
        assert!(wal.scan().unwrap().is_empty());
        let l = wal.append(&[Record::MtrEnd]).unwrap();
        assert!(l[0] >= end);
        wal.flush_to(wal.end_lsn()).unwrap();
        let got = wal.scan().unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].0, l[0]);
        // Reopening preserves the base.
        let wal2 = new_wal(&disk);
        assert_eq!(wal2.end_lsn(), wal.end_lsn());
    }

    #[test]
    fn reopen_syncs_unsynced_tail() {
        for seed in 0..20 {
            let disk = SimDisk::new(seed);
            let wal = new_wal(&disk);
            let recs = samples();
            wal.append(&recs).unwrap();
            wal.write_to(wal.end_lsn()).unwrap(); // written, never synced
            drop(wal);
            let _reopened = new_wal(&disk); // reopen without a crash
            disk.crash();
            let wal = new_wal(&disk);
            let got: Vec<Record> = wal.scan().unwrap().into_iter().map(|x| x.1).collect();
            assert_eq!(got, recs, "seed {seed}");
        }
    }

    #[test]
    fn stale_bytes_after_truncate_not_replayed() {
        for seed in 0..20 {
            let disk = SimDisk::new(seed);
            let wal = new_wal(&disk);
            let a = Record::Begin { txn: 1 };
            let b = Record::PageDiff {
                page: PageId(1),
                ranges: vec![(0, vec![0xEE; 300])],
            };
            let c = Record::MtrEnd;
            let l = wal.append(&[a.clone(), b.clone()]).unwrap();
            wal.flush_to(wal.end_lsn()).unwrap();
            wal.truncate_to(l[1]).unwrap();
            wal.append(std::slice::from_ref(&c)).unwrap();
            wal.flush_to(wal.end_lsn()).unwrap();
            disk.crash();
            let wal = new_wal(&disk);
            let got: Vec<Record> = wal.scan().unwrap().into_iter().map(|x| x.1).collect();
            assert_eq!(got, vec![a, c]);
        }
    }

    #[test]
    fn truncate_inside_unflushed_buffer() {
        let disk = SimDisk::new(3);
        let wal = new_wal(&disk);
        let a = Record::Begin { txn: 1 };
        let b = Record::Begin { txn: 2 };
        let c = Record::MtrEnd;
        let l = wal.append(&[a.clone(), b]).unwrap();
        wal.truncate_to(l[1]).unwrap();
        assert_eq!(wal.end_lsn(), l[1]);
        let l2 = wal.append(std::slice::from_ref(&c)).unwrap();
        assert_eq!(l2[0], l[1]);
        wal.flush_to(wal.end_lsn()).unwrap();
        let got: Vec<Record> = wal.scan().unwrap().into_iter().map(|x| x.1).collect();
        assert_eq!(got, vec![a, c]);
    }

    #[test]
    fn flush_to_is_durable_across_crash() {
        for seed in 0..20 {
            let disk = SimDisk::new(seed);
            let wal = new_wal(&disk);
            let recs = samples();
            wal.append(&recs).unwrap();
            wal.flush_to(wal.end_lsn()).unwrap();
            wal.append(&[Record::Begin { txn: 99 }]).unwrap(); // unflushed
            disk.crash();
            let wal = new_wal(&disk);
            let got: Vec<Record> = wal.scan().unwrap().into_iter().map(|x| x.1).collect();
            assert_eq!(got, recs);
        }
    }

    /// Ruling R4: any I/O failure while writing, syncing, truncating or
    /// resetting poisons the log; every later operation fails.
    #[test]
    fn io_failure_poisons_the_log() {
        type Op = fn(&Wal) -> Result<()>;
        let failing: [(&str, Op); 4] = [
            ("flush_to", |w| w.flush_to(w.end_lsn())),
            ("write_to", |w| w.write_to(w.end_lsn())),
            ("truncate_to", |w| w.truncate_to(w.end_lsn() - 17)),
            ("reset", |w| w.reset()),
        ];
        for (name, op) in failing {
            let disk = SimDisk::new(1);
            let wal = new_wal(&disk);
            wal.append(&samples()).unwrap();
            if name == "truncate_to" || name == "reset" {
                wal.flush_to(wal.end_lsn()).unwrap();
            }
            wal.append(&[Record::MtrEnd]).unwrap();
            disk.set_fail_after(Some(0));
            assert!(op(&wal).is_err(), "{name} fails");
            disk.set_fail_after(None);
            let poisoned = |r: Result<()>| matches!(r, Err(Error::WalPoisoned));
            assert!(
                poisoned(wal.append(&[Record::MtrEnd]).map(|_| ())),
                "{name}"
            );
            assert!(poisoned(wal.flush_to(wal.end_lsn() + 1)), "{name}");
            assert!(poisoned(wal.write_to(wal.end_lsn() + 1)), "{name}");
            assert!(poisoned(wal.reset()), "{name}");
            assert!(poisoned(wal.truncate_to(wal.end_lsn())), "{name}");
            assert!(poisoned(wal.scan().map(|_| ())), "{name}");
            assert!(poisoned(wal.read_at(0).map(|_| ())), "{name}");
            assert!(
                Error::WalPoisoned.to_string().contains("reopen"),
                "the message says what to do"
            );
        }
    }

    /// A crash anywhere inside `reset` never replays a stale record and never
    /// moves LSNs back: the old log is either kept whole or emptied.
    #[test]
    fn crash_during_reset_is_safe() {
        for seed in 0..20 {
            for n in 0..4 {
                let disk = SimDisk::new(seed);
                let wal = new_wal(&disk);
                let recs = samples();
                wal.append(&recs).unwrap();
                wal.flush_to(wal.end_lsn()).unwrap();
                let end = wal.end_lsn();
                disk.set_fail_after(Some(n));
                let _ = wal.reset();
                disk.set_fail_after(None);
                disk.crash();
                let wal = new_wal(&disk);
                let got: Vec<Record> = wal.scan().unwrap().into_iter().map(|x| x.1).collect();
                assert!(got.is_empty() || got == recs, "seed {seed} n {n}");
                if got.is_empty() {
                    assert_eq!(wal.end_lsn(), end, "LSNs never go back: seed {seed} n {n}");
                }
            }
        }
    }
}
