//! Undo logs and the transaction-system page: InnoDB-style undo kept in
//! data-file pages, changed only through redo-logged mtrs.
//!
//! # Undo logs
//!
//! An undo log is a chain of pages owned by one transaction. Records are
//! appended at the end and removed from the end (`pop`), so the log can be
//! walked backwards; each record knows where the previous one in the same
//! log starts. A record never spans pages: one that does not fit in the
//! current page starts a new one. The largest record (a `MAX_KEY` key plus
//! a `MAX_ENTRY` old record plus the fixed header) fits in one page.
//!
//! Undo page layout (all integers little-endian):
//!
//! | bytes   | field                                                      |
//! |---------|------------------------------------------------------------|
//! | 0..8    | previous page of the log (0 on the first page)             |
//! | 8..10   | `used`: end of the records in this page (u16)              |
//! | 10..18  | first page only: next log in the history list (0 = none)   |
//! | 18..26  | first page only: the transaction id, set by `history_push` |
//! | 26..50  | first page only: the `UndoLog`, set by `history_push`      |
//! | 56..    | records                                                    |
//!
//! A record: `len u32` (the whole record) | `txn u64` | `tree u64` |
//! `prev u64` (a `RollPtr`) | the operation (see `encode_op`).
//!
//! # Transaction-system page
//!
//! Named by the header's `trx_sys` field and created at bootstrap.
//!
//! | bytes  | field                                                     |
//! |--------|-----------------------------------------------------------|
//! | 0..8   | history list head: the first page of the oldest log       |
//! | 8..16  | history list tail: the first page of the newest log       |
//! | 32..   | `SLOTS` slots of 32 bytes: `txn u64` (0 = free), `UndoLog` |
//!
//! An `UndoLog` is stored as `first u64 | last u64 | count u64`.

use crate::buffer::BufferPool;
use crate::disk::{read_u32, read_u64};
use crate::error::{Error, Result};
use crate::mtr::Mtr;
use crate::page::{PAGE_USABLE, PageBuf, PageId};
use crate::wal::{Reader, put_bytes, put_u64};

/// Points at an undo record: `page_id << 16 | offset`. 0 means "no older
/// version".
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RollPtr(pub u64);

impl RollPtr {
    pub const NONE: RollPtr = RollPtr(0);

    pub(crate) fn new(page: PageId, offset: u16) -> RollPtr {
        RollPtr(page.0 << 16 | u64::from(offset))
    }

    /// The undo page holding the record.
    pub(crate) fn page(self) -> PageId {
        PageId(self.0 >> 16)
    }

    /// The record's offset in its page.
    pub(crate) fn offset(self) -> u16 {
        self.0 as u16
    }

    pub(crate) fn is_none(self) -> bool {
        self.0 == 0
    }
}

/// Logical undo information for a change to one tree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UndoOp {
    Put {
        key: Vec<u8>,
        old: Option<Vec<u8>>,
    },
    Del {
        key: Vec<u8>,
        old: Vec<u8>,
    },
    CreateTree,
    /// A change to a versioned record. `old` is the whole previous record,
    /// version header included; `None` means the key had no record.
    Version {
        key: Vec<u8>,
        old: Option<Vec<u8>>,
    },
    /// A secondary-index entry left in place for purge. The record's `tree`
    /// is the secondary index; rollback ignores it, purge consumes it.
    LeftEntry {
        table: PageId,
        row_key: Vec<u8>,
        entry: Vec<u8>,
    },
}

/// One undo record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct UndoRec {
    pub(crate) txn: u64,
    /// The tree's meta page.
    pub(crate) tree: PageId,
    /// The previous record in the same log (`RollPtr::NONE` for the first).
    pub(crate) prev: RollPtr,
    pub(crate) op: UndoOp,
}

/// Where a transaction's undo log is: its first page, its last record
/// (`RollPtr::NONE` when empty) and its record count.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct UndoLog {
    pub(crate) first: PageId,
    pub(crate) last: RollPtr,
    pub(crate) count: u64,
}

impl UndoLog {
    /// The page appends go to: the last record's page, or the first page of
    /// an empty log (every other page has been freed).
    fn tail_page(&self) -> PageId {
        if self.last.is_none() {
            self.first
        } else {
            self.last.page()
        }
    }
}

const UNDO_PREV: usize = 0;
const UNDO_USED: usize = 8;
const UNDO_HIST_NEXT: usize = 10;
const UNDO_TXN: usize = 18;
const UNDO_LOG: usize = 26;
/// Where records start in an undo page.
const UNDO_DATA: usize = 56;
/// Bytes of an undo page available to records.
const UNDO_CAP: usize = PAGE_USABLE - UNDO_DATA;
/// Fixed record bytes before the operation: len, txn, tree, prev.
const REC_FIXED: usize = 4 + 8 + 8 + 8;

const SYS_HIST_HEAD: usize = 0;
const SYS_HIST_TAIL: usize = 8;
const SYS_SLOTS: usize = 32;
const SLOT_LEN: usize = 32;
/// Transaction-table slots in the trx-sys page.
pub(crate) const SLOTS: usize = (PAGE_USABLE - SYS_SLOTS) / SLOT_LEN;
/// `free_log` frees at most this many pages per mtr.
const FREE_BATCH: usize = 16;

const _: () = assert!(SLOTS >= 256);
const _: () = assert!(
    REC_FIXED + 1 + 4 + crate::btree::node::MAX_KEY + 1 + 4 + crate::btree::node::MAX_ENTRY
        <= UNDO_CAP
);

fn read_u16(buf: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([buf[at], buf[at + 1]])
}

fn write_u64(buf: &mut [u8], at: usize, v: u64) {
    buf[at..at + 8].copy_from_slice(&v.to_le_bytes());
}

fn read_log(buf: &[u8], at: usize) -> UndoLog {
    UndoLog {
        first: PageId(read_u64(buf, at)),
        last: RollPtr(read_u64(buf, at + 8)),
        count: read_u64(buf, at + 16),
    }
}

fn write_log(buf: &mut [u8], at: usize, log: UndoLog) {
    write_u64(buf, at, log.first.0);
    write_u64(buf, at + 8, log.last.0);
    write_u64(buf, at + 16, log.count);
}

/// Encodes `op` (a tag byte, then its fields).
pub(crate) fn encode_op(out: &mut Vec<u8>, op: &UndoOp) {
    fn opt(out: &mut Vec<u8>, v: &Option<Vec<u8>>) {
        match v {
            Some(v) => {
                out.push(1);
                put_bytes(out, v);
            }
            None => out.push(0),
        }
    }
    match op {
        UndoOp::Put { key, old } => {
            out.push(0);
            put_bytes(out, key);
            opt(out, old);
        }
        UndoOp::Del { key, old } => {
            out.push(1);
            put_bytes(out, key);
            put_bytes(out, old);
        }
        UndoOp::CreateTree => out.push(2),
        UndoOp::Version { key, old } => {
            out.push(3);
            put_bytes(out, key);
            opt(out, old);
        }
        UndoOp::LeftEntry {
            table,
            row_key,
            entry,
        } => {
            out.push(4);
            put_u64(out, table.0);
            put_bytes(out, row_key);
            put_bytes(out, entry);
        }
    }
}

/// Decodes what `encode_op` wrote; `None` if malformed.
pub(crate) fn decode_op(r: &mut Reader) -> Option<UndoOp> {
    fn opt(r: &mut Reader) -> Option<Option<Vec<u8>>> {
        match r.u8()? {
            0 => Some(None),
            1 => Some(Some(r.bytes()?)),
            _ => None,
        }
    }
    Some(match r.u8()? {
        0 => UndoOp::Put {
            key: r.bytes()?,
            old: opt(r)?,
        },
        1 => UndoOp::Del {
            key: r.bytes()?,
            old: r.bytes()?,
        },
        2 => UndoOp::CreateTree,
        3 => UndoOp::Version {
            key: r.bytes()?,
            old: opt(r)?,
        },
        4 => UndoOp::LeftEntry {
            table: PageId(r.u64()?),
            row_key: r.bytes()?,
            entry: r.bytes()?,
        },
        _ => return None,
    })
}

/// Encodes `rec` with `prev` in place of `rec.prev`.
fn encode_rec(rec: &UndoRec, prev: RollPtr) -> Vec<u8> {
    let mut out = vec![0u8; 4];
    put_u64(&mut out, rec.txn);
    put_u64(&mut out, rec.tree.0);
    put_u64(&mut out, prev.0);
    encode_op(&mut out, &rec.op);
    let len = out.len() as u32;
    out[0..4].copy_from_slice(&len.to_le_bytes());
    out
}

/// Decodes the record `ptr` points at in its page `buf`.
fn decode_rec(buf: &PageBuf, ptr: RollPtr) -> Result<UndoRec> {
    let bad = || Error::Corrupt(format!("bad undo record at {:?}", ptr));
    let off = usize::from(ptr.offset());
    if ptr.is_none() || off < UNDO_DATA || off + REC_FIXED > PAGE_USABLE {
        return Err(bad());
    }
    // A record at or past `used` was popped: its bytes are stale.
    let used = usize::from(read_u16(&buf[..], UNDO_USED)).min(PAGE_USABLE);
    let len = read_u32(buf, off) as usize;
    if len < REC_FIXED || off + len > used {
        return Err(bad());
    }
    let mut r = Reader::new(&buf[off + 4..off + len]);
    let decoded = (|| {
        let txn = r.u64()?;
        let tree = PageId(r.u64()?);
        let prev = RollPtr(r.u64()?);
        let op = decode_op(&mut r)?;
        Some(UndoRec {
            txn,
            tree,
            prev,
            op,
        })
    })();
    match decoded {
        Some(rec) if r.done() => Ok(rec),
        _ => Err(bad()),
    }
}

/// Starts an undo page in `g` whose previous page is `prev` (0 for none).
fn init_undo_page(g: &mut PageBuf, prev: PageId) {
    write_u64(g, UNDO_PREV, prev.0);
    g[UNDO_USED..UNDO_USED + 2].copy_from_slice(&(UNDO_DATA as u16).to_le_bytes());
}

/// Appends `rec` to `log`, creating the log's first page when `log` is
/// `None`, and returns the record's roll pointer. The stored `prev` is
/// `log.last` (the caller's `rec.prev` is ignored). `log` is updated; if
/// the mtr is later rolled back, so must the caller's copy of `log` be.
pub(crate) fn append(mtr: &Mtr, log: &mut Option<UndoLog>, rec: &UndoRec) -> Result<RollPtr> {
    let prev = log.map_or(RollPtr::NONE, |l| l.last);
    let bytes = encode_rec(rec, prev);
    if bytes.len() > UNDO_CAP {
        return Err(Error::EntryTooLarge {
            size: bytes.len(),
            max: UNDO_CAP,
        });
    }
    let mut l = match *log {
        Some(l) => l,
        None => {
            let mut g = mtr.new_page()?;
            init_undo_page(&mut g, PageId::HEADER);
            UndoLog {
                first: g.page_id(),
                last: RollPtr::NONE,
                count: 0,
            }
        }
    };
    let cur = l.tail_page();
    let mut g = mtr.fetch_write(cur)?;
    let mut used = usize::from(read_u16(&g[..], UNDO_USED));
    if !(UNDO_DATA..=PAGE_USABLE).contains(&used) {
        return Err(Error::Corrupt(format!(
            "undo page {} has bad used offset {used}",
            cur.0
        )));
    }
    if used + bytes.len() > PAGE_USABLE {
        drop(g);
        g = mtr.new_page()?;
        init_undo_page(&mut g, cur);
        used = UNDO_DATA;
    }
    let end = used + bytes.len();
    g[used..end].copy_from_slice(&bytes);
    g[UNDO_USED..UNDO_USED + 2].copy_from_slice(&(end as u16).to_le_bytes());
    let ptr = RollPtr::new(g.page_id(), used as u16);
    l.last = ptr;
    l.count += 1;
    *log = Some(l);
    Ok(ptr)
}

/// Reads the undo record `ptr` points at.
pub(crate) fn read(pool: &BufferPool, ptr: RollPtr) -> Result<UndoRec> {
    if ptr.is_none() {
        return Err(Error::Corrupt("read of a null roll pointer".to_string()));
    }
    let g = pool.fetch_read(ptr.page())?;
    decode_rec(&g, ptr)
}

/// Removes and returns the last record of `log`. A page other than the
/// first that this empties is freed.
pub(crate) fn pop(mtr: &Mtr, log: &mut UndoLog) -> Result<UndoRec> {
    if log.count == 0 || log.last.is_none() {
        return Err(Error::Corrupt("pop from an empty undo log".to_string()));
    }
    let ptr = log.last;
    let page = ptr.page();
    let off = usize::from(ptr.offset());
    let free = off == UNDO_DATA && page != log.first;
    let rec = {
        let mut g = mtr.fetch_write(page)?;
        let rec = decode_rec(&g, ptr)?;
        if !free {
            g[UNDO_USED..UNDO_USED + 2].copy_from_slice(&(off as u16).to_le_bytes());
        }
        rec
    };
    if free {
        mtr.free_page(page)?;
    }
    log.last = rec.prev;
    log.count -= 1;
    Ok(rec)
}

/// Frees every page of `log`, at most `FREE_BATCH` per mtr, walking back
/// from its last page; the first page is freed last.
///
/// Call it only once the log is unreachable: its slot was freed, or its
/// history entry popped, in an earlier mtr that has committed. It is not
/// resumable: run again on a partly freed log, it would follow the free
/// list (a freed page keeps the next free page's id where `UNDO_PREV`
/// was). A crash between unlinking the log and freeing its pages leaks
/// them; they are unreachable, not corrupt.
pub(crate) fn free_log(pool: &BufferPool, log: UndoLog) -> Result<()> {
    let pages = log_pages(pool, log)?;
    for batch in pages.chunks(FREE_BATCH) {
        let mtr = pool.mtr();
        for &p in batch {
            mtr.free_page(p)?;
        }
        mtr.commit()?;
    }
    Ok(())
}

/// Every page of `log`, from its last page back to its first.
fn log_pages(pool: &BufferPool, log: UndoLog) -> Result<Vec<PageId>> {
    let mut pages = Vec::new();
    let mut id = log.tail_page();
    while id != log.first {
        if id == PageId::HEADER || pages.len() as u64 >= pool.page_count() {
            return Err(Error::Corrupt(format!(
                "undo log at page {} has a broken page chain",
                log.first.0
            )));
        }
        pages.push(id);
        id = PageId(read_u64(&pool.fetch_read(id)?[..], UNDO_PREV));
    }
    pages.push(log.first);
    Ok(pages)
}

/// The pages held by the logs in the history list (committed, awaiting
/// purge).
pub(crate) fn history_pages(pool: &BufferPool, sys: PageId) -> Result<u64> {
    let mut pages = 0;
    let mut logs = 0;
    let mut head = read_u64(&pool.fetch_read(sys)?[..], SYS_HIST_HEAD);
    while head != 0 {
        if logs >= pool.page_count() {
            return Err(Error::Corrupt("the history list loops".to_string()));
        }
        let (log, next) = {
            let g = pool.fetch_read(PageId(head))?;
            (read_log(&g[..], UNDO_LOG), read_u64(&g[..], UNDO_HIST_NEXT))
        };
        pages += log_pages(pool, log)?.len() as u64;
        logs += 1;
        head = next;
    }
    Ok(pages)
}

/// The number of logs in the history list.
pub(crate) fn history_len(pool: &BufferPool, sys: PageId) -> Result<usize> {
    let mut logs = 0usize;
    let mut head = read_u64(&pool.fetch_read(sys)?[..], SYS_HIST_HEAD);
    while head != 0 {
        if logs as u64 >= pool.page_count() {
            return Err(Error::Corrupt("the history list loops".to_string()));
        }
        logs += 1;
        head = read_u64(&pool.fetch_read(PageId(head))?[..], UNDO_HIST_NEXT);
    }
    Ok(logs)
}

/// Creates an empty transaction-system page (all slots free, no history).
pub(crate) fn create_trx_sys(mtr: &Mtr) -> Result<PageId> {
    Ok(mtr.new_page()?.page_id())
}

fn slot_at(slot: usize) -> Result<usize> {
    if slot >= SLOTS {
        return Err(Error::Corrupt(format!(
            "transaction slot {slot} out of range"
        )));
    }
    Ok(SYS_SLOTS + slot * SLOT_LEN)
}

/// Takes a free slot for `txn` (non-zero) with `log`; returns its index.
/// Fails with `TooManyTransactions` when every slot is taken.
pub(crate) fn claim_slot(mtr: &Mtr, sys: PageId, txn: u64, log: UndoLog) -> Result<usize> {
    debug_assert_ne!(txn, 0, "txn 0 marks a free slot");
    let mut g = mtr.fetch_write(sys)?;
    let slot = (0..SLOTS)
        .find(|&s| read_u64(&g[..], SYS_SLOTS + s * SLOT_LEN) == 0)
        .ok_or(Error::TooManyTransactions)?;
    let at = slot_at(slot)?;
    write_u64(&mut g[..], at, txn);
    write_log(&mut g[..], at + 8, log);
    Ok(slot)
}

/// Stores `log` in the taken slot `slot`.
pub(crate) fn update_slot(mtr: &Mtr, sys: PageId, slot: usize, log: UndoLog) -> Result<()> {
    let at = slot_at(slot)?;
    let mut g = mtr.fetch_write(sys)?;
    if read_u64(&g[..], at) == 0 {
        return Err(Error::Corrupt(format!("transaction slot {slot} is free")));
    }
    write_log(&mut g[..], at + 8, log);
    Ok(())
}

/// Frees slot `slot`.
pub(crate) fn free_slot(mtr: &Mtr, sys: PageId, slot: usize) -> Result<()> {
    let at = slot_at(slot)?;
    mtr.fetch_write(sys)?[at..at + SLOT_LEN].fill(0);
    Ok(())
}

/// Every taken slot, in slot order: `(slot, txn, log)`.
pub(crate) fn active_slots(pool: &BufferPool, sys: PageId) -> Result<Vec<(usize, u64, UndoLog)>> {
    let g = pool.fetch_read(sys)?;
    Ok((0..SLOTS)
        .filter_map(|s| {
            let at = SYS_SLOTS + s * SLOT_LEN;
            let txn = read_u64(&g[..], at);
            (txn != 0).then(|| (s, txn, read_log(&g[..], at + 8)))
        })
        .collect())
}

/// Appends `txn`'s committed `log` to the tail of the history list. The
/// link and the log's position are kept in the log's first page.
pub(crate) fn history_push(mtr: &Mtr, sys: PageId, txn: u64, log: UndoLog) -> Result<()> {
    {
        let mut g = mtr.fetch_write(log.first)?;
        write_u64(&mut g[..], UNDO_HIST_NEXT, 0);
        write_u64(&mut g[..], UNDO_TXN, txn);
        write_log(&mut g[..], UNDO_LOG, log);
    }
    let tail = {
        let mut s = mtr.fetch_write(sys)?;
        let tail = read_u64(&s[..], SYS_HIST_TAIL);
        if tail == 0 {
            write_u64(&mut s[..], SYS_HIST_HEAD, log.first.0);
        }
        write_u64(&mut s[..], SYS_HIST_TAIL, log.first.0);
        tail
    };
    if tail != 0 {
        write_u64(
            &mut mtr.fetch_write(PageId(tail))?[..],
            UNDO_HIST_NEXT,
            log.first.0,
        );
    }
    Ok(())
}

/// The oldest log in the history list, with its transaction id.
pub(crate) fn history_head(pool: &BufferPool, sys: PageId) -> Result<Option<(u64, UndoLog)>> {
    let head = read_u64(&pool.fetch_read(sys)?[..], SYS_HIST_HEAD);
    if head == 0 {
        return Ok(None);
    }
    let g = pool.fetch_read(PageId(head))?;
    Ok(Some((
        read_u64(&g[..], UNDO_TXN),
        read_log(&g[..], UNDO_LOG),
    )))
}

/// Unlinks the oldest log from the history list (its pages stay; see
/// `free_log`).
pub(crate) fn history_pop(mtr: &Mtr, sys: PageId) -> Result<()> {
    let head = read_u64(&mtr.fetch_write(sys)?[..], SYS_HIST_HEAD);
    if head == 0 {
        return Err(Error::Corrupt("pop from an empty history list".to_string()));
    }
    let next = read_u64(&mtr.fetch_write(PageId(head))?[..], UNDO_HIST_NEXT);
    let mut s = mtr.fetch_write(sys)?;
    write_u64(&mut s[..], SYS_HIST_HEAD, next);
    if next == 0 {
        write_u64(&mut s[..], SYS_HIST_TAIL, 0);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::sync::Arc;

    use super::*;
    use crate::btree::node::{MAX_ENTRY, MAX_KEY};
    use crate::buffer::{BufferPool, StorageOptions};
    use crate::disk::{HDR_FREE_HEAD, HDR_VERSION, MAGIC, read_u64};
    use crate::error::Error;
    use crate::io::{FileIo, SimDisk};
    use crate::page::{PAGE_SIZE, PageId};
    use crate::test_util::sim_pool;

    fn pool() -> Arc<BufferPool> {
        sim_pool(&SimDisk::new(1), 64)
    }

    fn rec(op: UndoOp) -> UndoRec {
        UndoRec {
            txn: 7,
            tree: PageId(3),
            prev: RollPtr::NONE,
            op,
        }
    }

    /// Appends `r` to `log` in its own mtr.
    fn push(pool: &BufferPool, log: &mut Option<UndoLog>, r: &UndoRec) -> RollPtr {
        let mtr = pool.mtr();
        let ptr = append(&mtr, log, r).unwrap();
        mtr.commit().unwrap();
        ptr
    }

    fn free_list(pool: &BufferPool) -> BTreeSet<PageId> {
        let mut out = BTreeSet::new();
        let mut id = read_u64(&pool.fetch_read(PageId::HEADER).unwrap()[..], HDR_FREE_HEAD);
        while id != 0 {
            assert!(out.insert(PageId(id)), "free list loops");
            id = read_u64(&pool.fetch_read(PageId(id)).unwrap()[..], 0);
        }
        out
    }

    #[test]
    fn append_read_roundtrip_all_ops() {
        let pool = pool();
        let ops = vec![
            UndoOp::Put {
                key: b"k1".to_vec(),
                old: None,
            },
            UndoOp::Put {
                key: b"k2".to_vec(),
                old: Some(b"v2".to_vec()),
            },
            UndoOp::Del {
                key: b"k3".to_vec(),
                old: b"v3".to_vec(),
            },
            UndoOp::CreateTree,
            UndoOp::Version {
                key: b"k4".to_vec(),
                old: None,
            },
            UndoOp::Version {
                key: b"k5".to_vec(),
                old: Some(vec![5; 40]),
            },
            UndoOp::LeftEntry {
                table: PageId(9),
                row_key: b"row".to_vec(),
                entry: b"idx-entry".to_vec(),
            },
        ];
        let mut log = None;
        let mut prev = RollPtr::NONE;
        let mut got = Vec::new();
        for op in ops {
            let mut r = rec(op);
            // The caller's `prev` is ignored.
            r.prev = RollPtr(12345);
            let ptr = push(&pool, &mut log, &r);
            r.prev = prev;
            got.push((ptr, r));
            prev = ptr;
        }
        assert_eq!(got[0].1.prev, RollPtr::NONE);
        for (ptr, want) in &got {
            assert_eq!(&read(&pool, *ptr).unwrap(), want);
        }
        let log = log.unwrap();
        assert_eq!(log.count, 7);
        assert_eq!(log.last, prev);
        assert_eq!(log.last.page(), log.first);
    }

    #[test]
    fn log_spans_pages_and_pops_back() {
        let pool = pool();
        let mut log = None;
        let mut pages = BTreeSet::new();
        for i in 0..40u8 {
            let r = rec(UndoOp::Version {
                key: vec![i],
                old: Some(vec![i; 1000]),
            });
            pages.insert(push(&pool, &mut log, &r).page());
        }
        let mut log = log.unwrap();
        assert!(pages.len() > 1, "the log spans pages");
        assert!(pages.contains(&log.first));
        for i in (0..40u8).rev() {
            let mtr = pool.mtr();
            let r = pop(&mtr, &mut log).unwrap();
            mtr.commit().unwrap();
            assert_eq!(
                r.op,
                UndoOp::Version {
                    key: vec![i],
                    old: Some(vec![i; 1000]),
                }
            );
        }
        assert_eq!(log.count, 0);
        assert_eq!(log.last, RollPtr::NONE);
        pages.remove(&log.first);
        assert_eq!(free_list(&pool), pages);
        // The emptied log takes appends again, from its first page.
        let mut again = Some(log);
        let ptr = push(&pool, &mut again, &rec(UndoOp::CreateTree));
        assert_eq!(ptr.page(), log.first);
    }

    #[test]
    fn largest_record_fits() {
        let pool = pool();
        let mut log = None;
        let r = rec(UndoOp::Version {
            key: vec![1; MAX_KEY],
            old: Some(vec![2; MAX_ENTRY]),
        });
        // Several: later ones have to start new pages.
        for _ in 0..4 {
            let ptr = push(&pool, &mut log, &r);
            assert_eq!(read(&pool, ptr).unwrap().op, r.op);
        }
    }

    #[test]
    fn free_log_frees_every_page() {
        let pool = pool();
        let mut log = None;
        let mut pages = BTreeSet::new();
        // Eight records of 2038 bytes fit a page: 18 pages, two batches.
        for i in 0..140u8 {
            let r = rec(UndoOp::Del {
                key: vec![i],
                old: vec![i; 2000],
            });
            pages.insert(push(&pool, &mut log, &r).page());
        }
        assert!(pages.len() > 16, "more than one batch");
        free_log(&pool, log.unwrap()).unwrap();
        assert_eq!(free_list(&pool), pages);
    }

    fn dummy_log(n: u64) -> UndoLog {
        UndoLog {
            first: PageId(n),
            last: RollPtr(n << 16 | 64),
            count: n,
        }
    }

    #[test]
    fn slots_claim_free_and_exhaust() {
        let pool = pool();
        let sys = pool.trx_sys();
        let claim = |txn: u64| {
            let mtr = pool.mtr();
            let r = claim_slot(&mtr, sys, txn, dummy_log(txn));
            mtr.commit().unwrap();
            r
        };
        let mut want = Vec::new();
        for txn in 1..=256 {
            let slot = claim(txn).unwrap();
            want.push((slot, txn, dummy_log(txn)));
        }
        let mut txn = 257;
        loop {
            assert!(txn < 100_000, "slots never run out");
            match claim(txn) {
                Ok(slot) => want.push((slot, txn, dummy_log(txn))),
                Err(Error::TooManyTransactions) => break,
                Err(e) => panic!("unexpected {e}"),
            }
            txn += 1;
        }
        assert_eq!(active_slots(&pool, sys).unwrap(), want);

        let (slot, _, _) = want.remove(3);
        let mtr = pool.mtr();
        free_slot(&mtr, sys, slot).unwrap();
        mtr.commit().unwrap();
        assert_eq!(active_slots(&pool, sys).unwrap(), want);
        assert_eq!(claim(txn).unwrap(), slot);
        want.insert(3, (slot, txn, dummy_log(txn)));

        let mtr = pool.mtr();
        update_slot(&mtr, sys, slot, dummy_log(99)).unwrap();
        mtr.commit().unwrap();
        want[3].2 = dummy_log(99);
        assert_eq!(active_slots(&pool, sys).unwrap(), want);
    }

    #[test]
    fn history_fifo() {
        let pool = pool();
        let sys = pool.trx_sys();
        let mut logs = Vec::new();
        for txn in [5u64, 7, 9] {
            let mut log = None;
            for _ in 0..txn {
                push(&pool, &mut log, &rec(UndoOp::CreateTree));
            }
            let log = log.unwrap();
            let mtr = pool.mtr();
            history_push(&mtr, sys, txn, log).unwrap();
            mtr.commit().unwrap();
            logs.push((txn, log));
        }
        for want in logs {
            assert_eq!(history_head(&pool, sys).unwrap(), Some(want));
            let mtr = pool.mtr();
            history_pop(&mtr, sys).unwrap();
            mtr.commit().unwrap();
        }
        assert_eq!(history_head(&pool, sys).unwrap(), None);
        // The emptied list takes pushes again.
        let mut log = None;
        push(&pool, &mut log, &rec(UndoOp::CreateTree));
        let mtr = pool.mtr();
        history_push(&mtr, sys, 11, log.unwrap()).unwrap();
        mtr.commit().unwrap();
        assert_eq!(history_head(&pool, sys).unwrap(), Some((11, log.unwrap())));
    }

    #[test]
    fn trx_sys_survives_reopen() {
        let disk = SimDisk::new(3);
        let (sys, log) = {
            let pool = sim_pool(&disk, 64);
            let sys = pool.trx_sys();
            assert_ne!(sys, PageId::HEADER);
            let mut log = None;
            let mtr = pool.mtr();
            append(&mtr, &mut log, &rec(UndoOp::CreateTree)).unwrap();
            history_push(&mtr, sys, 42, log.unwrap()).unwrap();
            mtr.commit().unwrap();
            pool.close().unwrap();
            (sys, log.unwrap())
        };
        let pool = sim_pool(&disk, 64);
        assert_eq!(pool.trx_sys(), sys);
        assert!(active_slots(&pool, sys).unwrap().is_empty());
        assert_eq!(history_head(&pool, sys).unwrap(), Some((42, log)));
    }

    #[test]
    fn old_formats_refused() {
        for v in [1u32, 2] {
            let disk = SimDisk::new(1);
            let mut f = disk.file("data");
            let mut hdr = [0u8; PAGE_SIZE];
            hdr[0..8].copy_from_slice(&MAGIC);
            hdr[HDR_VERSION..HDR_VERSION + 4].copy_from_slice(&v.to_le_bytes());
            f.write_at(0, &hdr).unwrap();
            let err = BufferPool::open_with(
                Box::new(f),
                Box::new(disk.file("wal")),
                StorageOptions::default(),
            )
            .err()
            .expect("old format refused");
            assert!(matches!(err, Error::OldFormat(n) if n == v));
            assert_eq!(
                err.to_string(),
                format!("database file format {v} is from an older RustQL; recreate it")
            );
        }
    }
}
