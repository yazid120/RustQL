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
//! | 18..26  | first page only: the transaction id                        |
//! | 26..50  | first page only: the log's end, an `UndoLog`               |
//! | 56..    | records                                                    |
//!
//! The log's end (`first | last | count`) lives in its first page (format
//! v4) and is rewritten by every `append` and `pop`, in the same mtr as
//! the record itself. A transaction's undo log is changed only by its own
//! undo mtrs, separate from the index mtrs whose changes they describe
//! (see `crate::txn`).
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
//! | 32..   | `SLOTS` slots of 32 bytes: `txn u64` (0 = free), `first u64` (the log's first page), 16 bytes unused (zero) |
//!
//! A slot is written only when it is claimed (at the transaction's first
//! write) and freed (at commit or the end of a rollback): later writes
//! leave the page alone. Recovery reads each taken slot's log end from the
//! log's first page.
//!
//! An `UndoLog` is stored as `first u64 | last u64 | count u64`.
//!
//! # Latch order
//!
//! Undo-log pages are latched at `Level::Undo`, the transaction-system
//! page at `Level::TrxSys` (after them), the header at `Level::Alloc`
//! (last). `append` and `pop` latch the log's first page, then the page
//! they work on, before any allocation or free. `history_push` and
//! `history_pop` peek at the list's end in the transaction-system page,
//! release it, latch the undo pages they need, then latch it X and check
//! the end is still the one they peeked.

use crate::buffer::BufferPool;
use crate::disk::{read_u32, read_u64};
use crate::error::{Error, Result};
use crate::latch::Level;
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

/// Starts the undo log of transaction `txn`: its first page, holding the
/// end of an empty log. The page is fresh (see `Mtr::new_page`).
pub(crate) fn create_log(mtr: &Mtr, txn: u64) -> Result<UndoLog> {
    let mut g = mtr.new_page()?;
    init_undo_page(&mut g, PageId::HEADER);
    let log = UndoLog {
        first: g.page_id(),
        last: RollPtr::NONE,
        count: 0,
    };
    write_u64(&mut g[..], UNDO_TXN, txn);
    write_log(&mut g[..], UNDO_LOG, log);
    Ok(log)
}

/// Appends `rec` to `log` and returns the record's roll pointer. The
/// stored `prev` is `log.last` (the caller's `rec.prev` is ignored). The
/// log's new end is written into its first page, and into `log`; if the
/// mtr is later rolled back, so must the caller's copy of `log` be.
///
/// Latches the first page, then the tail page (`Level::Undo`), before a
/// new page is allocated (the header comes after them).
pub(crate) fn append(mtr: &Mtr, log: &mut UndoLog, rec: &UndoRec) -> Result<RollPtr> {
    let bytes = encode_rec(rec, log.last);
    if bytes.len() > UNDO_CAP {
        return Err(Error::EntryTooLarge {
            size: bytes.len(),
            max: UNDO_CAP,
        });
    }
    check_end(&*mtr.fetch_write_at(log.first, Level::Undo)?, *log)?;
    let cur = log.tail_page();
    let mut g = mtr.fetch_write_at(cur, Level::Undo)?;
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
    drop(g);
    let l = UndoLog {
        first: log.first,
        last: ptr,
        count: log.count + 1,
    };
    write_log(
        &mut mtr.fetch_write_at(l.first, Level::Undo)?[..],
        UNDO_LOG,
        l,
    );
    *log = l;
    Ok(ptr)
}

/// Checks that the end kept in a log's first page `g` is `log`, the
/// caller's copy: they differ only if the page is not that log's.
fn check_end(g: &PageBuf, log: UndoLog) -> Result<()> {
    let stored = read_log(g, UNDO_LOG);
    if stored != log {
        return Err(Error::Corrupt(format!(
            "undo log at page {} ends at {stored:?}, not {log:?}",
            log.first.0
        )));
    }
    Ok(())
}

/// The end of the log whose first page is `first`, read from that page.
pub(crate) fn read_end(pool: &BufferPool, first: PageId) -> Result<UndoLog> {
    let log = read_log(&pool.fetch_read(first)?[..], UNDO_LOG);
    if log.first != first || (log.count == 0) != log.last.is_none() {
        return Err(Error::Corrupt(format!(
            "undo log at page {} has a bad end {log:?}",
            first.0
        )));
    }
    Ok(log)
}

/// Reads the undo record `ptr` points at.
pub(crate) fn read(pool: &BufferPool, ptr: RollPtr) -> Result<UndoRec> {
    if ptr.is_none() {
        return Err(Error::Corrupt("read of a null roll pointer".to_string()));
    }
    let g = pool.fetch_read(ptr.page())?;
    decode_rec(&g, ptr)
}

/// Removes and returns the last record of `log`, writing the log's new end
/// into its first page and into `log`. A page other than the first that
/// this empties is freed. Latches the first page, then the record's page
/// (`Level::Undo`), before the free (the header comes after them).
pub(crate) fn pop(mtr: &Mtr, log: &mut UndoLog) -> Result<UndoRec> {
    if log.count == 0 || log.last.is_none() {
        return Err(Error::Corrupt("pop from an empty undo log".to_string()));
    }
    check_end(&*mtr.fetch_write_at(log.first, Level::Undo)?, *log)?;
    let ptr = log.last;
    let page = ptr.page();
    let off = usize::from(ptr.offset());
    let free = off == UNDO_DATA && page != log.first;
    let rec = {
        let mut g = mtr.fetch_write_at(page, Level::Undo)?;
        let rec = decode_rec(&g, ptr)?;
        if !free {
            g[UNDO_USED..UNDO_USED + 2].copy_from_slice(&(off as u16).to_le_bytes());
        }
        rec
    };
    let l = UndoLog {
        first: log.first,
        last: rec.prev,
        count: log.count - 1,
    };
    write_log(
        &mut mtr.fetch_write_at(l.first, Level::Undo)?[..],
        UNDO_LOG,
        l,
    );
    if free {
        mtr.free_page(page)?;
    }
    *log = l;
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

/// Latches the transaction-system page X (`Level::TrxSys`) and returns a
/// free slot, which stays free until `claim_slot` fills it in the same mtr
/// (no other mtr can take it meanwhile: the page stays latched). Fails
/// with `TooManyTransactions` when every slot is taken.
pub(crate) fn find_free_slot(mtr: &Mtr, sys: PageId) -> Result<usize> {
    let g = mtr.fetch_write_at(sys, Level::TrxSys)?;
    (0..SLOTS)
        .find(|&s| read_u64(&g[..], SYS_SLOTS + s * SLOT_LEN) == 0)
        .ok_or(Error::TooManyTransactions)
}

/// Takes the free slot `slot` for `txn` (non-zero), naming its log's first
/// page `first`. The slot's last 16 bytes stay zero (unused since v4).
pub(crate) fn claim_slot(
    mtr: &Mtr,
    sys: PageId,
    slot: usize,
    txn: u64,
    first: PageId,
) -> Result<()> {
    debug_assert_ne!(txn, 0, "txn 0 marks a free slot");
    let at = slot_at(slot)?;
    let mut g = mtr.fetch_write_at(sys, Level::TrxSys)?;
    if read_u64(&g[..], at) != 0 {
        return Err(Error::Corrupt(format!("transaction slot {slot} is taken")));
    }
    g[at..at + SLOT_LEN].fill(0);
    write_u64(&mut g[..], at, txn);
    write_u64(&mut g[..], at + 8, first.0);
    Ok(())
}

/// Frees slot `slot`.
pub(crate) fn free_slot(mtr: &Mtr, sys: PageId, slot: usize) -> Result<()> {
    let at = slot_at(slot)?;
    mtr.fetch_write_at(sys, Level::TrxSys)?[at..at + SLOT_LEN].fill(0);
    Ok(())
}

/// Every taken slot, in slot order: `(slot, txn, first page of its log)`.
pub(crate) fn slot_entries(pool: &BufferPool, sys: PageId) -> Result<Vec<(usize, u64, PageId)>> {
    let g = pool.fetch_read(sys)?;
    Ok((0..SLOTS)
        .filter_map(|s| {
            let at = SYS_SLOTS + s * SLOT_LEN;
            let txn = read_u64(&g[..], at);
            (txn != 0).then(|| (s, txn, PageId(read_u64(&g[..], at + 8))))
        })
        .collect())
}

/// Every taken slot, in slot order: `(slot, txn, log)`, each log's end
/// read from its first page.
pub(crate) fn active_slots(pool: &BufferPool, sys: PageId) -> Result<Vec<(usize, u64, UndoLog)>> {
    slot_entries(pool, sys)?
        .into_iter()
        .map(|(s, txn, first)| Ok((s, txn, read_end(pool, first)?)))
        .collect()
}

/// Reads one field of the transaction-system page through `mtr` and hands
/// the page back: a peek, so that the undo pages the field names can be
/// latched before the page itself (they come first in the latch order).
fn peek_sys(mtr: &Mtr, sys: PageId, field: usize) -> Result<u64> {
    let v = read_u64(&mtr.fetch_read_at(sys, Level::TrxSys)?[..], field);
    mtr.release_early(sys);
    Ok(v)
}

/// Appends `txn`'s committed log, whose first page is `first`, to the tail
/// of the history list; the link is kept in the logs' first pages. Call it
/// before the mtr latches the transaction-system page: it peeks at the
/// tail, latches `first` and the tail log's first page (`Level::Undo`),
/// then the transaction-system page X, and checks the tail is unchanged.
/// Returns false, having changed nothing, if another commit or a purge
/// changed it meanwhile: the caller drops the mtr and tries again.
pub(crate) fn history_push(mtr: &Mtr, sys: PageId, txn: u64, first: PageId) -> Result<bool> {
    let tail = peek_sys(mtr, sys, SYS_HIST_TAIL)?;
    if tail == first.0 {
        return Err(Error::Corrupt(format!(
            "undo log at page {} is already in the history list",
            first.0
        )));
    }
    drop(mtr.fetch_write_at(first, Level::Undo)?);
    if tail != 0 {
        drop(mtr.fetch_write_at(PageId(tail), Level::Undo)?);
    }
    let mut s = mtr.fetch_write_at(sys, Level::TrxSys)?;
    if read_u64(&s[..], SYS_HIST_TAIL) != tail {
        return Ok(false);
    }
    {
        let mut g = mtr.fetch_write_at(first, Level::Undo)?;
        write_u64(&mut g[..], UNDO_HIST_NEXT, 0);
        write_u64(&mut g[..], UNDO_TXN, txn);
    }
    if tail == 0 {
        write_u64(&mut s[..], SYS_HIST_HEAD, first.0);
    } else {
        write_u64(
            &mut mtr.fetch_write_at(PageId(tail), Level::Undo)?[..],
            UNDO_HIST_NEXT,
            first.0,
        );
    }
    write_u64(&mut s[..], SYS_HIST_TAIL, first.0);
    Ok(true)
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
/// `free_log`). Call it before the mtr latches the transaction-system
/// page: it peeks at the head, reads the head log's link under its latch
/// (`Level::Undo`), then latches the transaction-system page X. Only purge
/// pops, one at a time, and a push changes the head only of an empty list,
/// so the head can't change in between: if it did, the list is corrupt.
pub(crate) fn history_pop(mtr: &Mtr, sys: PageId) -> Result<()> {
    let head = peek_sys(mtr, sys, SYS_HIST_HEAD)?;
    if head == 0 {
        return Err(Error::Corrupt("pop from an empty history list".to_string()));
    }
    // Held S until commit: a push linking a log after this one waits.
    let next = read_u64(
        &mtr.fetch_read_at(PageId(head), Level::Undo)?[..],
        UNDO_HIST_NEXT,
    );
    let mut s = mtr.fetch_write_at(sys, Level::TrxSys)?;
    if read_u64(&s[..], SYS_HIST_HEAD) != head {
        return Err(Error::Corrupt(
            "the history list head changed under its pop".to_string(),
        ));
    }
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

    /// Appends `r` to `log` in its own mtr, creating the log if it is
    /// `None`.
    fn push(pool: &BufferPool, log: &mut Option<UndoLog>, r: &UndoRec) -> RollPtr {
        let mtr = pool.mtr();
        let mut l = match *log {
            Some(l) => l,
            None => create_log(&mtr, r.txn).unwrap(),
        };
        let ptr = append(&mtr, &mut l, r).unwrap();
        mtr.commit().unwrap();
        *log = Some(l);
        ptr
    }

    /// Pushes `log` of `txn` onto the history list in its own mtr.
    fn hist_push(pool: &BufferPool, txn: u64, log: UndoLog) {
        let mtr = pool.mtr();
        assert!(history_push(&mtr, pool.trx_sys(), txn, log.first).unwrap());
        mtr.commit().unwrap();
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

    #[test]
    fn slots_claim_free_and_exhaust() {
        let pool = pool();
        let sys = pool.trx_sys();
        // v4: a slot holds the transaction and its log's first page only.
        let claim = |txn: u64| {
            let mtr = pool.mtr();
            let r = find_free_slot(&mtr, sys).and_then(|slot| {
                claim_slot(&mtr, sys, slot, txn, PageId(txn))?;
                Ok(slot)
            });
            mtr.commit().unwrap();
            r
        };
        let mut want = Vec::new();
        for txn in 1..=256 {
            let slot = claim(txn).unwrap();
            want.push((slot, txn, PageId(txn)));
        }
        let mut txn = 257;
        loop {
            assert!(txn < 100_000, "slots never run out");
            match claim(txn) {
                Ok(slot) => want.push((slot, txn, PageId(txn))),
                Err(Error::TooManyTransactions) => break,
                Err(e) => panic!("unexpected {e}"),
            }
            txn += 1;
        }
        assert_eq!(slot_entries(&pool, sys).unwrap(), want);

        let (slot, _, _) = want.remove(3);
        let mtr = pool.mtr();
        free_slot(&mtr, sys, slot).unwrap();
        mtr.commit().unwrap();
        assert_eq!(slot_entries(&pool, sys).unwrap(), want);
        assert_eq!(claim(txn).unwrap(), slot);
        want.insert(3, (slot, txn, PageId(txn)));
        assert_eq!(slot_entries(&pool, sys).unwrap(), want);
        // A taken slot can't be claimed again.
        let mtr = pool.mtr();
        assert!(matches!(
            claim_slot(&mtr, sys, slot, 5, PageId(5)),
            Err(Error::Corrupt(_))
        ));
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
            hist_push(&pool, txn, log);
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
        hist_push(&pool, 11, log.unwrap());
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
            push(&pool, &mut log, &rec(UndoOp::CreateTree));
            hist_push(&pool, 42, log.unwrap());
            pool.close().unwrap();
            (sys, log.unwrap())
        };
        let pool = sim_pool(&disk, 64);
        assert_eq!(pool.trx_sys(), sys);
        assert!(active_slots(&pool, sys).unwrap().is_empty());
        assert_eq!(history_head(&pool, sys).unwrap(), Some((42, log)));
    }

    /// The taken slot of transaction `txn`: its raw bytes.
    fn slot_bytes(pool: &BufferPool, txn: u64) -> [u8; SLOT_LEN] {
        let g = pool.fetch_read(pool.trx_sys()).unwrap();
        let at = (0..SLOTS)
            .map(|s| SYS_SLOTS + s * SLOT_LEN)
            .find(|&at| read_u64(&g[..], at) == txn)
            .expect("the transaction has a slot");
        g[at..at + SLOT_LEN].try_into().unwrap()
    }

    /// v4: the log's end (first | last | count) is kept in its first page,
    /// updated by every append; the slot names only the first page.
    #[test]
    fn undo_end_lives_in_log_header() {
        let pool = pool();
        let mut t = crate::btree::BTree::create(Arc::clone(&pool), None).unwrap();
        let txn = pool.begin();
        for k in [b"a", b"b", b"c"] {
            t.insert(Some(&txn), k, b"v").unwrap();
        }
        let slot = slot_bytes(&pool, txn.id().unwrap());
        let first = PageId(read_u64(&slot, 8));
        assert_ne!(first, PageId::HEADER, "the slot names the log");
        assert_eq!(
            &slot[16..32],
            &[0u8; 16],
            "the slot's last/count are unused"
        );
        let end = read_log(&pool.fetch_read(first).unwrap()[..], UNDO_LOG);
        assert_eq!(end.first, first);
        assert_eq!(end.count, 3);
        assert_eq!(
            read(&pool, end.last).unwrap().op,
            UndoOp::Put {
                key: b"c".to_vec(),
                old: None,
            }
        );
        txn.rollback().unwrap();
        assert!(t.iter().unwrap().next().is_none());
    }

    /// After a transaction's first write, its later writes leave the
    /// transaction-system page alone: its LSN does not move.
    #[test]
    fn trx_sys_page_untouched_by_later_writes() {
        let pool = pool();
        let mut t = crate::btree::BTree::create(Arc::clone(&pool), None).unwrap();
        let txn = pool.begin();
        t.insert(Some(&txn), b"k0", b"v").unwrap();
        let sys_lsn = || crate::page::page_lsn(&pool.fetch_read(pool.trx_sys()).unwrap());
        let lsn = sys_lsn();
        for i in 1..50u32 {
            t.insert(Some(&txn), format!("k{i}").as_bytes(), &[7; 300])
                .unwrap();
        }
        assert_eq!(sys_lsn(), lsn, "later writes did not touch trx_sys");
        txn.commit().unwrap();
        assert!(sys_lsn() > lsn, "the commit did");
    }

    /// A version 3 file (the undo log's end in its slot) is refused.
    #[test]
    fn v3_file_refused() {
        let disk = SimDisk::new(1);
        let mut f = disk.file("data");
        let mut hdr = [0u8; PAGE_SIZE];
        hdr[0..8].copy_from_slice(&MAGIC);
        hdr[HDR_VERSION..HDR_VERSION + 4].copy_from_slice(&3u32.to_le_bytes());
        f.write_at(0, &hdr).unwrap();
        let err = BufferPool::open_with(
            Box::new(f),
            Box::new(disk.file("wal")),
            StorageOptions::default(),
        )
        .err()
        .expect("format 3 refused");
        assert!(matches!(err, Error::OldFormat(3)), "{err:?}");
        assert_eq!(
            err.to_string(),
            "database file format 3 is from an older RustQL; recreate it"
        );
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
