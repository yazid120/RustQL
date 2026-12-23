//! Write-ahead log file: framed, checksummed records addressed by LSN.
//!
//! File layout: a 32-byte header (`RQLWAL\0\x01`, `base_lsn` u64 LE, zeros)
//! followed by frames `len u32 | crc32 u32 | lsn u64 | kind u8 | body`.
//! `len` is the whole frame; the CRC covers everything after the crc field.
//! An LSN is `base_lsn + (file offset - 32)`.

use std::path::{Path, PathBuf};
use std::sync::{Condvar, Mutex};

use crate::crc::crc32;
use crate::error::{Error, Result};
use crate::io::FileIo;
use crate::latch::{Level, OrderedGuard};
use crate::page::{PAGE_SIZE, PageId};

/// Log sequence number: a byte position in the logical, ever-growing log.
pub type Lsn = u64;

const MAGIC: &[u8; 8] = b"RQLWAL\0\x01";
const HEADER_LEN: u64 = 32;
/// len + crc + lsn + kind.
const FRAME_FIXED: usize = 17;
const IMAGE_LEN: usize = PAGE_SIZE - 8;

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
    /// The transaction record of a commit's mtr (see `crate::txn`): the
    /// log is redo-only, and this is the only transaction record.
    Commit {
        txn: u64,
    },
}

pub(crate) fn put_u64(out: &mut Vec<u8>, v: u64) {
    out.extend_from_slice(&v.to_le_bytes());
}

pub(crate) fn put_bytes(out: &mut Vec<u8>, b: &[u8]) {
    out.extend_from_slice(&(b.len() as u32).to_le_bytes());
    out.extend_from_slice(b);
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
        Record::Commit { txn } => {
            put_u64(&mut b, *txn);
            7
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
pub(crate) struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    pub(crate) fn new(buf: &'a [u8]) -> Reader<'a> {
        Reader { buf, pos: 0 }
    }
    /// True once every byte has been read.
    pub(crate) fn done(&self) -> bool {
        self.pos == self.buf.len()
    }
    pub(crate) fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let end = self.pos.checked_add(n)?;
        let s = self.buf.get(self.pos..end)?;
        self.pos = end;
        Some(s)
    }
    pub(crate) fn u8(&mut self) -> Option<u8> {
        Some(self.take(1)?[0])
    }
    pub(crate) fn u16(&mut self) -> Option<u16> {
        Some(u16::from_le_bytes(self.take(2)?.try_into().ok()?))
    }
    pub(crate) fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }
    pub(crate) fn u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }
    pub(crate) fn bytes(&mut self) -> Option<Vec<u8>> {
        let n = self.u32()? as usize;
        Some(self.take(n)?.to_vec())
    }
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
        // Kinds 4, 5, 6 and 8 were M4's Begin, Undo, Clr and Abort.
        7 => Record::Commit { txn: r.u64()? },
        _ => return None,
    };
    (r.pos == body.len()).then_some(rec)
}

/// What the append mutex guards: the buffer and every LSN boundary.
///
/// `base_lsn <= written <= end_lsn()`. Records below `written` are in the
/// file; `buf` holds the bytes from `written` on, so the buffer and the file
/// between them always cover `base_lsn..end_lsn()` with no gap.
struct State {
    /// The LSN of the first frame in the file (stored in its header).
    base_lsn: Lsn,
    /// Everything below this LSN has been written to the file.
    written: Lsn,
    /// Everything below this LSN is in the synced file.
    durable: Lsn,
    /// Appended frames from `written` on. A flush leader writes a copy and
    /// drops the bytes only once they are in the file.
    buf: Vec<u8>,
    /// One thread owns the file for I/O: a flush leader, `truncate_to` or
    /// `reset`. Everyone else who needs the file waits on `durable_cv`.
    flushing: bool,
    /// An I/O failure while writing, syncing, truncating or resetting left
    /// the file in an unknown state: every later operation fails.
    poisoned: bool,
}

impl State {
    fn end_lsn(&self) -> Lsn {
        self.written + self.buf.len() as u64
    }

    /// The file offset of `lsn`.
    fn offset(&self, lsn: Lsn) -> u64 {
        HEADER_LEN + (lsn - self.base_lsn)
    }

    fn check(&self) -> Result<()> {
        if self.poisoned {
            Err(Error::WalPoisoned)
        } else {
            Ok(())
        }
    }
}

fn write_header(file: &mut dyn FileIo, base_lsn: Lsn) -> Result<()> {
    let mut h = [0u8; HEADER_LEN as usize];
    h[..8].copy_from_slice(MAGIC);
    h[8..16].copy_from_slice(&base_lsn.to_le_bytes());
    file.write_at(0, &h)
}

/// Reads valid frames from the file; returns them with the offset just past
/// the last valid one.
fn scan_file(file: &mut dyn FileIo, base_lsn: Lsn) -> Result<(Vec<(Lsn, Record)>, u64)> {
    let len = file.len()?;
    let mut data = vec![0u8; len.saturating_sub(HEADER_LEN) as usize];
    let n = file.read_at(HEADER_LEN, &mut data)?;
    data.truncate(n);
    let mut out = Vec::new();
    let mut pos = 0usize;
    while let Some((rec, flen)) = parse_frame(&data[pos..], base_lsn + pos as u64) {
        out.push((base_lsn + pos as u64, rec));
        pos += flen;
    }
    Ok((out, HEADER_LEN + pos as u64))
}

/// The write-ahead log. Appends are buffered; `flush_to` makes them durable,
/// with group commit.
///
/// **Two mutexes, never held together.** The *append mutex* guards
/// [`State`]: the buffer and the LSN boundaries. An append encodes its frames
/// under it and never does I/O. The *file mutex* guards the file handle and
/// is taken only for I/O. Whoever holds the file for I/O first sets
/// `flushing` under the append mutex, so at most one thread does log I/O at
/// a time, and nobody waits on the file mutex while holding the append
/// mutex (or any other lock).
///
/// **Group commit** (`flush_to(lsn)`; `write_to` is the same without the
/// fsync):
/// 1. Under the append mutex: if `durable >= lsn`, return.
/// 2. If `flushing` is set, wait on `durable_cv` and go back to 1.
/// 3. Otherwise become the *leader*: set `flushing`, copy the whole buffer,
///    and release the append mutex.
/// 4. Write the copy and fsync, under the file mutex only. Appends carry on
///    meanwhile; their bytes stay in the buffer behind the copy.
/// 5. Re-take the append mutex: drop the written bytes from the front of the
///    buffer, advance `written` and `durable` past them, clear `flushing`
///    and wake every waiter. One fsync made every waiter's records durable.
///
/// Because the leader drops the bytes only after they are in the file,
/// `read_at` always finds a record either in the buffer or in the file.
///
/// **Poison.** After an I/O failure (or a panic) in `flush_to`, `write_to`,
/// `truncate_to` or `reset`, what reached the file is unknown. The failing thread poisons
/// the log, clears `flushing`, wakes every waiter and returns its error; the
/// waiters, and every later operation, fail with `Error::WalPoisoned` until
/// the database is reopened (and recovered).
pub struct Wal {
    /// The append mutex.
    state: Mutex<State>,
    /// Signalled whenever `flushing` is cleared.
    durable_cv: Condvar,
    /// The file mutex.
    file: Mutex<Box<dyn FileIo>>,
    /// Fsyncs issued by `flush_to`.
    #[cfg(test)]
    syncs: std::sync::atomic::AtomicU64,
    /// Runs in the leader just before its fsync, under the file mutex.
    #[cfg(test)]
    sync_hook: Mutex<Option<SyncHook>>,
}

#[cfg(test)]
type SyncHook = Box<dyn Fn() + Send + Sync>;

/// The claimed file (`flushing` set): one thread's right to do log I/O.
/// `release` hands it back. Dropped without `release` (the I/O panicked),
/// it poisons the log, clears `flushing` and wakes every waiter, so they
/// fail with `Error::WalPoisoned` instead of waiting forever.
///
/// Declare it before the state guard it comes with (`let (claim, g)`), so
/// that an unwind drops the guard first and the claim can lock the state.
struct FileClaim<'a> {
    wal: &'a Wal,
}

impl FileClaim<'_> {
    /// Hands the file back: clears `flushing`, poisons the log if the I/O
    /// failed, and wakes every waiter.
    fn release(self, mut g: OrderedGuard<'_, State>, failed: bool) {
        g.flushing = false;
        if failed {
            g.poisoned = true;
        }
        drop(g);
        self.wal.durable_cv.notify_all();
        std::mem::forget(self);
    }
}

impl Drop for FileClaim<'_> {
    fn drop(&mut self) {
        let mut g = self.wal.lock_state();
        g.poisoned = true;
        g.flushing = false;
        drop(g);
        self.wal.durable_cv.notify_all();
    }
}

impl Wal {
    /// Opens a log file, creating the header if the file is empty (or holds
    /// only a torn header). Any garbage after the last valid record is cut off.
    pub fn open(mut file: Box<dyn FileIo>) -> Result<Wal> {
        let len = file.len()?;
        let (base_lsn, end) = if len < HEADER_LEN {
            file.set_len(0)?;
            write_header(&mut *file, 0)?;
            file.sync()?;
            (0, HEADER_LEN)
        } else {
            let mut h = [0u8; HEADER_LEN as usize];
            if file.read_at(0, &mut h)? < h.len() || &h[..8] != MAGIC {
                return Err(Error::Corrupt("bad write-ahead log header".into()));
            }
            let base_lsn = u64::from_le_bytes(h[8..16].try_into().expect("8 bytes"));
            let (_, end) = scan_file(&mut *file, base_lsn)?;
            if end < len {
                file.set_len(end)?;
            }
            // Cut garbage durably. And the bytes may have been written
            // without a sync (NoSync commit, kill before fsync, failed
            // fsync): make them durable before recovery trusts them and
            // writes pages that depend on them.
            file.sync()?;
            (base_lsn, end)
        };
        let end_lsn = base_lsn + (end - HEADER_LEN);
        Ok(Wal {
            state: Mutex::new(State {
                base_lsn,
                written: end_lsn,
                durable: end_lsn,
                buf: Vec::new(),
                flushing: false,
                poisoned: false,
            }),
            durable_cv: Condvar::new(),
            file: Mutex::new(file),
            #[cfg(test)]
            syncs: Default::default(),
            #[cfg(test)]
            sync_hook: Mutex::new(None),
        })
    }

    /// The append mutex (`Level::WalAppend` in the latch order).
    fn lock_state(&self) -> OrderedGuard<'_, State> {
        OrderedGuard::lock(&self.state, Level::WalAppend, "WAL append mutex")
    }

    /// The file mutex (`Level::WalFile`); never held with the append mutex.
    fn lock_file(&self) -> OrderedGuard<'_, Box<dyn FileIo>> {
        OrderedGuard::lock(&self.file, Level::WalFile, "WAL file mutex")
    }

    /// Waits until either `done` holds (returns `None`) or the file is free,
    /// then claims it by setting `flushing` (returns the claim and the state
    /// guard). Fails if the log is poisoned, also when that happens while
    /// waiting.
    fn claim_file(
        &self,
        done: impl Fn(&State) -> bool,
    ) -> Result<Option<(FileClaim<'_>, OrderedGuard<'_, State>)>> {
        let mut g = self.lock_state();
        loop {
            g.check()?;
            if done(&g) {
                return Ok(None);
            }
            if !g.flushing {
                g.flushing = true;
                return Ok(Some((FileClaim { wal: self }, g)));
            }
            g = g.wait(&self.durable_cv);
        }
    }

    /// Claims the file unconditionally (for `truncate_to` and `reset`).
    fn claim_file_now(&self) -> Result<(FileClaim<'_>, OrderedGuard<'_, State>)> {
        Ok(self.claim_file(|_| false)?.expect("never done"))
    }

    /// Buffers `recs` and returns each record's LSN. Does not touch the file,
    /// and never waits on a flush.
    pub fn append(&self, recs: &[Record]) -> Result<Vec<Lsn>> {
        let mut g = self.lock_state();
        g.check()?;
        let mut lsns = Vec::with_capacity(recs.len());
        for rec in recs {
            let lsn = g.end_lsn();
            let frame = encode_frame(lsn, rec);
            g.buf.extend_from_slice(&frame);
            lsns.push(lsn);
        }
        Ok(lsns)
    }

    /// The LSN the next appended record will get.
    pub fn end_lsn(&self) -> Lsn {
        self.lock_state().end_lsn()
    }

    /// The size of the log in bytes, header and buffered records included.
    pub fn size(&self) -> u64 {
        let g = self.lock_state();
        g.offset(g.end_lsn())
    }

    /// The LSN up to which the log is durable: every record that starts
    /// below it is complete in the synced file.
    pub fn durable_lsn(&self) -> Lsn {
        self.lock_state().durable
    }

    /// Makes the log durable through `lsn` (the whole buffer is written).
    /// A no-op if that much is already durable. Concurrent callers share
    /// one fsync (see [`Wal`]).
    pub fn flush_to(&self, lsn: Lsn) -> Result<()> {
        debug_assert!(
            !crate::buffer::pool_mutex_held(),
            "WAL flush under the buffer pool mutex"
        );
        self.write_out(lsn, true)
    }

    /// Writes the buffered records to the file *without* syncing, if the
    /// file does not already hold everything below `lsn`. The records then
    /// survive a process crash but not a power loss (`FlushPolicy::NoSync`).
    pub fn write_to(&self, lsn: Lsn) -> Result<()> {
        debug_assert!(
            !crate::buffer::pool_mutex_held(),
            "WAL write under the buffer pool mutex"
        );
        self.write_out(lsn, false)
    }

    /// The group-commit protocol shared by `flush_to` and `write_to`.
    fn write_out(&self, lsn: Lsn, sync: bool) -> Result<()> {
        let done = |s: &State| {
            if sync {
                s.durable >= lsn.min(s.end_lsn())
            } else {
                s.written >= lsn
            }
        };
        let Some((claim, g)) = self.claim_file(done)? else {
            return Ok(());
        };
        let start = g.written;
        let off = g.offset(start);
        let bytes = g.buf.clone();
        drop(g);
        let r = self.write_file(off, &bytes, sync);
        let mut g = self.lock_state();
        if r.is_ok() {
            g.buf.drain(..bytes.len());
            g.written = start + bytes.len() as u64;
            if sync {
                g.durable = g.written;
            }
        }
        claim.release(g, r.is_err());
        r
    }

    /// The leader's I/O, under the file mutex only.
    fn write_file(&self, off: u64, bytes: &[u8], sync: bool) -> Result<()> {
        let mut f = self.lock_file();
        if !bytes.is_empty() {
            f.write_at(off, bytes)?;
        }
        if sync {
            #[cfg(test)]
            self.before_sync();
            f.sync()?;
        }
        Ok(())
    }

    /// Reads the record that starts at `lsn`, from the unflushed buffer or
    /// the file. Fails with `Corrupt` if no valid record starts there.
    ///
    /// A concurrent `reset` may remove the record between the check and the
    /// file read; it moves `base_lsn` past every old LSN, so the frame's LSN
    /// and CRC checks then report the record as missing rather than return
    /// another one. `truncate_to` keeps `base_lsn`, so a reader racing it
    /// could find a *new* record appended at the same LSN: it is
    /// recovery-only, and must not run alongside readers.
    pub fn read_at(&self, lsn: Lsn) -> Result<Record> {
        let bad = || Error::Corrupt(format!("no log record at lsn {lsn}"));
        let (off, file_end) = {
            let g = self.lock_state();
            g.check()?;
            if lsn < g.base_lsn || lsn >= g.end_lsn() {
                return Err(bad());
            }
            if lsn >= g.written {
                let pos = (lsn - g.written) as usize;
                return parse_frame(&g.buf[pos..], lsn)
                    .map(|(rec, _)| rec)
                    .ok_or_else(bad);
            }
            (g.offset(lsn), g.offset(g.written))
        };
        let mut f = self.lock_file();
        let mut head = [0u8; 4];
        if f.read_at(off, &mut head)? < head.len() {
            return Err(bad());
        }
        let flen = u32::from_le_bytes(head) as usize;
        if flen < FRAME_FIXED || off + flen as u64 > file_end {
            return Err(bad());
        }
        let mut frame = vec![0u8; flen];
        if f.read_at(off, &mut frame)? < flen {
            return Err(bad());
        }
        parse_frame(&frame, lsn).map(|(rec, _)| rec).ok_or_else(bad)
    }

    /// Reads the records stored in the *file* (not the unflushed buffer); meant
    /// for recovery, when the buffer is empty. Stops at the first short,
    /// CRC-bad or out-of-sequence record.
    pub fn scan(&self) -> Result<Vec<(Lsn, Record)>> {
        let base_lsn = {
            let g = self.lock_state();
            g.check()?;
            g.base_lsn
        };
        Ok(scan_file(&mut **self.lock_file(), base_lsn)?.0)
    }

    /// Durably cuts the log at `lsn`, dropping buffered bytes beyond it too.
    /// Recovery-only: it keeps `base_lsn`, so it must not race `read_at`
    /// (see there).
    pub fn truncate_to(&self, lsn: Lsn) -> Result<()> {
        let (claim, mut g) = self.claim_file_now()?;
        if lsn < g.base_lsn || lsn > g.end_lsn() {
            claim.release(g, false);
            return Err(Error::Corrupt(format!("cannot truncate log to lsn {lsn}")));
        }
        if lsn > g.written {
            // The cut lies inside the unflushed buffer: the file is untouched.
            let keep = (lsn - g.written) as usize;
            g.buf.truncate(keep);
            claim.release(g, false);
            return Ok(());
        }
        // Later appends land at the cut, so the new state applies at once.
        let off = g.offset(lsn);
        g.buf.clear();
        g.written = lsn;
        g.durable = g.durable.min(lsn);
        drop(g);
        let r = {
            let mut f = self.lock_file();
            f.set_len(off).and_then(|()| f.sync())
        };
        let mut g = self.lock_state();
        if r.is_ok() {
            g.durable = lsn;
        }
        claim.release(g, r.is_err());
        r
    }

    /// Empties the log, keeping LSNs monotonic: the new `base_lsn` is the old
    /// end LSN. Buffered records are dropped: flush them first. Records
    /// appended while the reset runs are kept, at the start of the new log.
    ///
    /// The new header is made durable *before* the file is shortened: a
    /// crash in between leaves the new base with stale frames whose LSNs no
    /// longer match (so they are never replayed, and the next open cuts
    /// them), never the old base with an empty log (LSNs going back).
    pub fn reset(&self) -> Result<()> {
        let (claim, mut g) = self.claim_file_now()?;
        let base = g.end_lsn();
        g.base_lsn = base;
        g.written = base;
        g.buf.clear();
        drop(g);
        let r = {
            let mut f = self.lock_file();
            write_header(&mut **f, base)
                .and_then(|()| f.sync())
                .and_then(|()| f.set_len(HEADER_LEN))
                .and_then(|()| f.sync())
        };
        let mut g = self.lock_state();
        if r.is_ok() {
            g.durable = base;
        }
        claim.release(g, r.is_err());
        r
    }

    #[cfg(test)]
    fn before_sync(&self) {
        self.syncs
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if let Some(hook) = &*self.sync_hook.lock().unwrap_or_else(|e| e.into_inner()) {
            hook();
        }
    }

    /// The number of fsyncs `flush_to` has issued.
    #[cfg(test)]
    pub(crate) fn sync_count(&self) -> u64 {
        self.syncs.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Installs a hook the flush leader runs just before each fsync.
    #[cfg(test)]
    fn set_sync_hook(&self, hook: impl Fn() + Send + Sync + 'static) {
        *self.sync_hook.lock().unwrap_or_else(|e| e.into_inner()) = Some(Box::new(hook));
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
            Record::Commit { txn: 7 },
            Record::PageDiff {
                page: PageId(3),
                ranges: vec![(0, vec![1, 2, 3]), (500, vec![9; 40]), (9, vec![])],
            },
            Record::PageImage {
                page: PageId(4),
                bytes: Box::new([0xAB; PAGE_SIZE - 8]),
            },
            Record::PageDiff {
                page: PageId(1),
                ranges: vec![(16, vec![7; 100])],
            },
            Record::MtrEnd,
            Record::Commit { txn: 7 },
            Record::MtrEnd,
            Record::Commit { txn: u64::MAX },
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
            .append(&[Record::MtrEnd, Record::Commit { txn: 1 }])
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
            .append(&[Record::Commit { txn: 1 }, Record::Commit { txn: 2 }])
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
                Record::Commit { txn: 1 },
                Record::Commit { txn: 2 },
                Record::Commit { txn: 3 },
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
            let a = Record::Commit { txn: 1 };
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
        let a = Record::Commit { txn: 1 };
        let b = Record::Commit { txn: 2 };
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
            wal.append(&[Record::Commit { txn: 99 }]).unwrap(); // unflushed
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

    /// Joins `h`, failing the test if it has not finished within a generous
    /// guard. The guard only prevents a hang; it is never the assertion.
    fn join_within<T>(h: std::thread::JoinHandle<T>) -> T {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while !h.is_finished() {
            assert!(
                std::time::Instant::now() < deadline,
                "thread did not finish"
            );
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        h.join().expect("thread panicked")
    }

    /// While the leader is blocked inside its fsync, another thread's append
    /// returns, with an LSN past the leader's target, and a record in the
    /// flight is still readable.
    #[test]
    fn appends_proceed_during_flush() {
        use std::sync::mpsc;
        let disk = SimDisk::new(1);
        let wal = std::sync::Arc::new(new_wal(&disk));
        let (entered_tx, entered_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let entered_tx = Mutex::new(entered_tx);
        let release_rx = Mutex::new(release_rx);
        wal.set_sync_hook(move || {
            entered_tx.lock().unwrap().send(()).unwrap();
            let _ = release_rx
                .lock()
                .unwrap()
                .recv_timeout(std::time::Duration::from_secs(30));
        });
        let target = wal.append(&[Record::Commit { txn: 1 }]).unwrap()[0] + 1;
        let leader = {
            let wal = wal.clone();
            std::thread::spawn(move || wal.flush_to(target))
        };
        entered_rx
            .recv_timeout(std::time::Duration::from_secs(30))
            .expect("leader reached its fsync");
        // The leader holds the file in its fsync: this append must not wait.
        let other = wal.append(&[Record::Commit { txn: 2 }]).unwrap()[0];
        assert!(other >= target, "{other} past the leader's target {target}");
        assert_eq!(wal.read_at(0).unwrap(), Record::Commit { txn: 1 });
        assert_eq!(wal.read_at(other).unwrap(), Record::Commit { txn: 2 });
        assert!(wal.durable_lsn() < target, "not durable before the fsync");
        release_tx.send(()).unwrap();
        join_within(leader).unwrap();
        assert!(wal.durable_lsn() >= target);
        assert!(
            wal.durable_lsn() <= other,
            "the later append is not durable"
        );
        assert_eq!(wal.read_at(other).unwrap(), Record::Commit { txn: 2 });
        wal.set_sync_hook(|| {});
        wal.flush_to(wal.end_lsn()).unwrap();
        let got: Vec<Record> = wal.scan().unwrap().into_iter().map(|x| x.1).collect();
        assert_eq!(
            got,
            vec![Record::Commit { txn: 1 }, Record::Commit { txn: 2 }]
        );
    }

    /// Concurrent committers share fsyncs: fewer syncs than flushes, and
    /// every appended record ends up durable.
    #[test]
    fn group_commit_batches_syncs() {
        let disk = SimDisk::new(1);
        let wal = std::sync::Arc::new(new_wal(&disk));
        // Widen the fsync so that the other committers queue behind it.
        wal.set_sync_hook(|| std::thread::sleep(std::time::Duration::from_millis(1)));
        let handles: Vec<_> = (0..8u64)
            .map(|t| {
                let wal = wal.clone();
                std::thread::spawn(move || {
                    let mut lsns = Vec::new();
                    for i in 0..50u64 {
                        let l = wal.append(&[Record::Commit { txn: t * 1000 + i }]).unwrap()[0];
                        wal.flush_to(l + 1).unwrap();
                        lsns.push(l);
                    }
                    lsns
                })
            })
            .collect();
        let lsns: Vec<Lsn> = handles.into_iter().flat_map(join_within).collect();
        assert_eq!(lsns.len(), 400);
        let durable = wal.durable_lsn();
        assert!(lsns.iter().all(|&l| l < durable), "every record durable");
        let syncs = wal.sync_count();
        assert!(syncs < 400, "{syncs} fsyncs for 400 flushes");
        disk.crash();
        let wal = new_wal(&disk);
        assert_eq!(wal.scan().unwrap().len(), 400, "all survive a crash");
    }

    /// A failed leader fsync fails the leader and every waiter, and poisons
    /// the log for later calls.
    #[test]
    fn leader_fsync_failure_fails_all_waiters() {
        use std::sync::Barrier;
        let disk = SimDisk::new(1);
        let wal = std::sync::Arc::new(new_wal(&disk));
        // Hold the fsync open a little so that the others queue as waiters.
        wal.set_sync_hook(|| std::thread::sleep(std::time::Duration::from_millis(20)));
        let appended = std::sync::Arc::new(Barrier::new(5));
        let armed = std::sync::Arc::new(Barrier::new(5));
        let handles: Vec<_> = (0..4u64)
            .map(|t| {
                let (wal, appended, armed) = (wal.clone(), appended.clone(), armed.clone());
                std::thread::spawn(move || {
                    let l = wal.append(&[Record::Commit { txn: t }]).unwrap()[0];
                    appended.wait();
                    armed.wait();
                    wal.flush_to(l + 1)
                })
            })
            .collect();
        appended.wait();
        // The leader's write is the next operation, its sync the one after.
        disk.set_fail_after(Some(1));
        armed.wait();
        for h in handles {
            assert!(join_within(h).is_err(), "every flusher fails");
        }
        disk.set_fail_after(None);
        assert!(matches!(
            wal.flush_to(wal.end_lsn() + 1),
            Err(Error::WalPoisoned)
        ));
        assert!(matches!(
            wal.append(&[Record::MtrEnd]),
            Err(Error::WalPoisoned)
        ));
    }

    /// A panic inside the leader's I/O poisons the log: a waiter queued
    /// behind it fails instead of waiting forever for `flushing` to clear.
    #[test]
    fn leader_panic_fails_waiters() {
        use std::sync::mpsc;
        let disk = SimDisk::new(1);
        let wal = std::sync::Arc::new(new_wal(&disk));
        let (entered_tx, entered_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let entered_tx = Mutex::new(entered_tx);
        let release_rx = Mutex::new(release_rx);
        wal.set_sync_hook(move || {
            entered_tx.lock().unwrap().send(()).unwrap();
            let _ = release_rx
                .lock()
                .unwrap()
                .recv_timeout(std::time::Duration::from_secs(30));
            // `resume_unwind` skips the panic hook: no noise in test output.
            std::panic::resume_unwind(Box::new("injected leader panic"));
        });
        let target = wal.append(&[Record::Commit { txn: 1 }]).unwrap()[0] + 1;
        let leader = {
            let wal = wal.clone();
            std::thread::spawn(move || wal.flush_to(target))
        };
        entered_rx
            .recv_timeout(std::time::Duration::from_secs(30))
            .expect("leader reached its fsync");
        let waiter = {
            let wal = wal.clone();
            std::thread::spawn(move || wal.flush_to(target))
        };
        release_tx.send(()).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while !leader.is_finished() {
            assert!(std::time::Instant::now() < deadline, "leader finished");
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert!(leader.join().is_err(), "the leader panicked");
        assert!(matches!(join_within(waiter), Err(Error::WalPoisoned)));
        assert!(matches!(
            wal.append(&[Record::MtrEnd]),
            Err(Error::WalPoisoned)
        ));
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
