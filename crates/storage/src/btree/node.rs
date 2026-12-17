//! Slotted-page layout of a B+tree node inside one 16 KiB page. Pure byte
//! manipulation, no I/O.
//!
//! A node uses the page's first `PAGE_USABLE` bytes; the last 8 are the page
//! LSN trailer, which node code never touches.
//!
//! Layout (all integers little-endian):
//!
//! ```text
//! 0      type        u8   (1 = leaf, 2 = internal)
//! 1      pad         u8
//! 2..4   cell_count  u16
//! 4..6   free_start  u16  end of the slot array (16 + 2 * cell_count)
//! 6..8   free_end    u16  start of the cell area (cells grow down from PAGE_USABLE)
//! 8..16  aux         u64  leaf: next leaf; internal: leftmost child
//! 16..   slot array: u16 cell offsets, sorted by key, growing up
//! ...    cells, growing down from the page end
//! leaf cell:     key_len u16, val_len u16, key, value
//! internal cell: key_len u16, child u64, key
//! ```
//!
//! Corruption policy: every read goes through bounds-checked helpers that
//! yield 0 / an empty slice for out-of-range offsets, so accessors never
//! panic on a corrupt page (they just return garbage). `validate()` is the
//! real validation entry point: the tree calls it on every node page it reads,
//! so a corrupt page becomes `Error::Corrupt` before any accessor sees it.
//! Mutators return `false` / do nothing rather than panic on bad headers.

use std::cmp::Ordering;

use crate::error::{Error, Result};
use crate::page::{PAGE_USABLE, PageBuf, PageId};

pub(crate) const MAX_KEY: usize = 1024;
/// The largest key + value: the engine's 4000-byte row limit plus a
/// versioned record's header.
pub(crate) const MAX_ENTRY: usize = 4000 + crate::mvcc::VERSION_HDR;

/// Bytes of node header before the slot array (an empty node uses exactly this).
pub(crate) const HEADER: usize = 16;
const SLOT: usize = 2;
const TYPE_LEAF: u8 = 1;
const TYPE_INTERNAL: u8 = 2;

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) enum NodeKind {
    Leaf,
    Internal,
}

fn rd16(buf: &PageBuf, p: usize) -> usize {
    match buf.get(p..p + 2) {
        Some(b) => u16::from_le_bytes([b[0], b[1]]) as usize,
        None => 0,
    }
}

fn rd64(buf: &PageBuf, p: usize) -> u64 {
    match buf.get(p..p + 8) {
        Some(b) => {
            let mut a = [0u8; 8];
            a.copy_from_slice(b);
            u64::from_le_bytes(a)
        }
        None => 0,
    }
}

/// Callers guarantee `p + 2 <= PAGE_USABLE` and `v <= u16::MAX`.
fn wr16(buf: &mut PageBuf, p: usize, v: usize) {
    buf[p..p + 2].copy_from_slice(&(v as u16).to_le_bytes());
}

fn is_leaf(buf: &PageBuf) -> bool {
    buf[0] == TYPE_LEAF
}

pub(crate) fn init(buf: &mut PageBuf, kind: NodeKind) {
    buf[..PAGE_USABLE].fill(0);
    buf[0] = match kind {
        NodeKind::Leaf => TYPE_LEAF,
        NodeKind::Internal => TYPE_INTERNAL,
    };
    wr16(buf, 4, HEADER);
    wr16(buf, 6, PAGE_USABLE);
}

pub(crate) fn kind(buf: &PageBuf) -> Result<NodeKind> {
    match buf[0] {
        TYPE_LEAF => Ok(NodeKind::Leaf),
        TYPE_INTERNAL => Ok(NodeKind::Internal),
        other => Err(Error::Corrupt(format!("unknown node type byte {other}"))),
    }
}

pub(crate) fn len(buf: &PageBuf) -> usize {
    rd16(buf, 2)
}

/// Checks the header and every slot of a node page, so that afterwards the
/// accessors read real cells: the type byte is known, `free_start` is exactly
/// the end of the slot array, `free_start <= free_end <= PAGE_USABLE`, and every
/// cell lies within `[free_end, PAGE_USABLE)` with key and entry sizes within
/// `MAX_KEY` / `MAX_ENTRY` (which the split algorithm relies on).
pub(crate) fn validate(buf: &PageBuf) -> Result<()> {
    let leaf = kind(buf)? == NodeKind::Leaf;
    let n = len(buf);
    let free_start = rd16(buf, 4);
    let free_end = rd16(buf, 6);
    if free_start != HEADER + SLOT * n || free_start > free_end || free_end > PAGE_USABLE {
        return Err(Error::Corrupt(format!(
            "bad node header: {n} cells, free_start {free_start}, free_end {free_end}"
        )));
    }
    let fixed = if leaf { 4 } else { 10 };
    for i in 0..n {
        let off = slot_off(buf, i);
        if off < free_end || off + fixed > PAGE_USABLE {
            return Err(Error::Corrupt(format!(
                "slot {i} offset {off} outside cell area [{free_end}, {PAGE_USABLE})"
            )));
        }
        let klen = rd16(buf, off);
        let vlen = if leaf { rd16(buf, off + 2) } else { 0 };
        if klen > MAX_KEY || klen + vlen > MAX_ENTRY || off + fixed + klen + vlen > PAGE_USABLE {
            return Err(Error::Corrupt(format!(
                "slot {i} cell at {off} (key {klen}, value {vlen} bytes) is oversized or overruns the page"
            )));
        }
    }
    Ok(())
}

/// Bytes a leaf entry occupies in a page: slot plus cell.
pub(crate) fn leaf_cell_need(key_len: usize, value_len: usize) -> usize {
    SLOT + 4 + key_len + value_len
}

/// Bytes an internal entry occupies in a page: slot plus cell.
pub(crate) fn internal_cell_need(key_len: usize) -> usize {
    SLOT + 10 + key_len
}

fn slot_off(buf: &PageBuf, i: usize) -> usize {
    rd16(buf, HEADER + SLOT * i)
}

pub(crate) fn key_at(buf: &PageBuf, i: usize) -> &[u8] {
    debug_assert!(i < len(buf));
    let off = slot_off(buf, i);
    let klen = rd16(buf, off);
    let start = off + if is_leaf(buf) { 4 } else { 10 };
    buf.get(start..start + klen).unwrap_or(&[])
}

pub(crate) fn value_at(buf: &PageBuf, i: usize) -> &[u8] {
    debug_assert!(i < len(buf));
    let off = slot_off(buf, i);
    let klen = rd16(buf, off);
    let vlen = rd16(buf, off + 2);
    let start = off + 4 + klen;
    buf.get(start..start + vlen).unwrap_or(&[])
}

pub(crate) fn child_at(buf: &PageBuf, i: usize) -> PageId {
    debug_assert!(i < len(buf));
    PageId(rd64(buf, slot_off(buf, i) + 2))
}

pub(crate) fn search(buf: &PageBuf, key: &[u8]) -> std::result::Result<usize, usize> {
    let (mut lo, mut hi) = (0, len(buf));
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        match key_at(buf, mid).cmp(key) {
            Ordering::Less => lo = mid + 1,
            Ordering::Greater => hi = mid,
            Ordering::Equal => return Ok(mid),
        }
    }
    Err(lo)
}

pub(crate) fn aux(buf: &PageBuf) -> PageId {
    PageId(rd64(buf, 8))
}

pub(crate) fn set_aux(buf: &mut PageBuf, id: PageId) {
    buf[8..16].copy_from_slice(&id.0.to_le_bytes());
}

fn cell_size(buf: &PageBuf, i: usize) -> usize {
    let off = slot_off(buf, i);
    let klen = rd16(buf, off);
    if is_leaf(buf) {
        4 + klen + rd16(buf, off + 2)
    } else {
        10 + klen
    }
}

/// Header + slot array + live cells (dead cell space is not counted).
pub(crate) fn used_bytes(buf: &PageBuf) -> usize {
    let n = len(buf);
    let cells: usize = (0..n).map(|i| cell_size(buf, i)).sum();
    HEADER + SLOT * n + cells
}

pub(crate) fn free_bytes(buf: &PageBuf) -> usize {
    PAGE_USABLE.saturating_sub(used_bytes(buf))
}

/// Rewrites all live cells contiguously at the page end. Returns false (the
/// page is then corrupt) if offsets or sizes do not fit the page.
fn compact(buf: &mut PageBuf) -> bool {
    let n = len(buf);
    let slots_end = HEADER + SLOT * n;
    if slots_end > PAGE_USABLE {
        return false;
    }
    let old: PageBuf = *buf;
    let mut end = PAGE_USABLE;
    for i in 0..n {
        let off = slot_off(&old, i);
        let size = cell_size(&old, i);
        if off + size > PAGE_USABLE || end < slots_end + size {
            return false;
        }
        end -= size;
        buf[end..end + size].copy_from_slice(&old[off..off + size]);
        wr16(buf, HEADER + SLOT * i, end);
    }
    wr16(buf, 4, slots_end);
    wr16(buf, 6, end);
    true
}

fn insert_cell(buf: &mut PageBuf, i: usize, cell: &[u8]) -> bool {
    let count = len(buf);
    let slots_end = HEADER + SLOT * count;
    let need = cell.len() + SLOT;
    if i > count || slots_end > PAGE_USABLE || free_bytes(buf) < need {
        return false;
    }
    let mut free_end = rd16(buf, 6);
    if free_end > PAGE_USABLE || free_end < slots_end + need {
        if !compact(buf) {
            return false;
        }
        free_end = rd16(buf, 6);
        if free_end < slots_end + need {
            return false;
        }
    }
    let start = free_end - cell.len();
    buf[start..free_end].copy_from_slice(cell);
    let slot_pos = HEADER + SLOT * i;
    buf.copy_within(slot_pos..slots_end, slot_pos + SLOT);
    wr16(buf, slot_pos, start);
    wr16(buf, 2, count + 1);
    wr16(buf, 4, slots_end + SLOT);
    wr16(buf, 6, start);
    true
}

pub(crate) fn leaf_insert_at(buf: &mut PageBuf, i: usize, key: &[u8], value: &[u8]) -> bool {
    if key.len() > MAX_KEY || key.len() + value.len() > MAX_ENTRY {
        return false;
    }
    let mut cell = Vec::with_capacity(4 + key.len() + value.len());
    cell.extend_from_slice(&(key.len() as u16).to_le_bytes());
    cell.extend_from_slice(&(value.len() as u16).to_le_bytes());
    cell.extend_from_slice(key);
    cell.extend_from_slice(value);
    insert_cell(buf, i, &cell)
}

pub(crate) fn internal_insert_at(buf: &mut PageBuf, i: usize, key: &[u8], child: PageId) -> bool {
    if key.len() > MAX_KEY {
        return false;
    }
    let mut cell = Vec::with_capacity(10 + key.len());
    cell.extend_from_slice(&(key.len() as u16).to_le_bytes());
    cell.extend_from_slice(&child.0.to_le_bytes());
    cell.extend_from_slice(key);
    insert_cell(buf, i, &cell)
}

/// Removes slot `i` (no-op if out of range). The cell bytes become dead
/// space, reclaimed by compaction on a later insert.
pub(crate) fn remove_at(buf: &mut PageBuf, i: usize) {
    let count = len(buf);
    let slots_end = HEADER + SLOT * count;
    if i >= count || slots_end > PAGE_USABLE {
        return;
    }
    let slot_pos = HEADER + SLOT * i;
    buf.copy_within(slot_pos + SLOT..slots_end, slot_pos);
    wr16(buf, 2, count - 1);
    wr16(buf, 4, slots_end - SLOT);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::page::PAGE_SIZE;

    fn leaf_put(buf: &mut PageBuf, key: &[u8], value: &[u8]) -> bool {
        let pos = search(buf, key).unwrap_or_else(|p| p);
        leaf_insert_at(buf, pos, key, value)
    }

    #[test]
    fn leaf_insert_keeps_sorted_order() {
        let mut buf = [0u8; PAGE_SIZE];
        init(&mut buf, NodeKind::Leaf);
        for (k, v) in [(b"c", b"3"), (b"a", b"1"), (b"b", b"2")] {
            assert!(leaf_put(&mut buf, k, v));
        }
        assert_eq!(len(&buf), 3);
        assert_eq!(key_at(&buf, 0), b"a");
        assert_eq!(key_at(&buf, 1), b"b");
        assert_eq!(key_at(&buf, 2), b"c");
        assert_eq!(value_at(&buf, 0), b"1");
        assert_eq!(value_at(&buf, 1), b"2");
        assert_eq!(value_at(&buf, 2), b"3");
        assert_eq!(search(&buf, b"b"), Ok(1));
        assert_eq!(search(&buf, b"bb"), Err(2));
    }

    #[test]
    fn internal_children_route() {
        let mut buf = [0u8; PAGE_SIZE];
        init(&mut buf, NodeKind::Internal);
        set_aux(&mut buf, PageId(10));
        let pos = search(&buf, b"m").unwrap_or_else(|p| p);
        assert!(internal_insert_at(&mut buf, pos, b"m", PageId(20)));
        assert_eq!(child_at(&buf, 0), PageId(20));
        assert_eq!(key_at(&buf, 0), b"m");
        assert_eq!(aux(&buf), PageId(10));
    }

    #[test]
    fn fills_until_false() {
        let mut buf = [0u8; PAGE_SIZE];
        init(&mut buf, NodeKind::Leaf);
        let value = [7u8; 94]; // 4 + 2 + 94 = 100-byte cell
        let mut i: u16 = 0;
        while leaf_put(&mut buf, &i.to_be_bytes(), &value) {
            i += 1;
        }
        assert!(i > 100);
        assert!(free_bytes(&buf) < 100 + SLOT);
        assert_eq!(len(&buf), i as usize);
    }

    #[test]
    fn remove_then_compaction_reuses_space() {
        let mut buf = [0u8; PAGE_SIZE];
        init(&mut buf, NodeKind::Leaf);
        let value = [7u8; 94];
        let mut n: u8 = 0;
        while leaf_put(&mut buf, &[0, n], &value) {
            n += 1;
        }
        // Remove every other entry, back to front so indexes stay valid.
        let mut removed = 0;
        for i in (0..len(&buf)).rev().filter(|i| i % 2 == 1) {
            remove_at(&mut buf, i);
            removed += 1;
        }
        // Each freed entry gave back 100 cell + 2 slot bytes; leave one spare.
        for j in 0..removed - 1 {
            assert!(leaf_put(&mut buf, &[0xFF, j as u8], &value), "insert {j}");
        }
        assert!(len(&buf) > n as usize / 2);
    }

    #[test]
    fn validate_rejects_bad_offsets() {
        let mut buf = [0u8; PAGE_SIZE];
        init(&mut buf, NodeKind::Leaf);
        assert!(leaf_insert_at(&mut buf, 0, b"k", b"v"));
        assert!(validate(&buf).is_ok());
        let good = buf;
        // Slot 0 pointing into the header (below free_end).
        wr16(&mut buf, HEADER, 3);
        assert!(matches!(validate(&buf), Err(Error::Corrupt(_))));
        // Slot 0 pointing so close to the page end that the cell overruns it.
        buf = good;
        wr16(&mut buf, HEADER, PAGE_USABLE - 2);
        assert!(matches!(validate(&buf), Err(Error::Corrupt(_))));
    }

    #[test]
    fn unknown_type_is_corrupt() {
        let buf = [0u8; PAGE_SIZE];
        assert!(matches!(kind(&buf), Err(Error::Corrupt(_))));
    }
}
