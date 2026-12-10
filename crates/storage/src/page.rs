use crate::wal::Lsn;

/// Size of every page in bytes (16 KiB, as InnoDB).
pub const PAGE_SIZE: usize = 16384;

/// Where the page LSN trailer starts: the last 8 bytes of every page hold the
/// LSN (u64 LE) of the last log record applied to it.
pub const PAGE_LSN_OFFSET: usize = PAGE_SIZE - 8;

/// Bytes of a page available to its contents: everything before the trailer.
/// Log records (`PageDiff`, `PageImage`) only ever cover `0..PAGE_USABLE`.
pub const PAGE_USABLE: usize = PAGE_SIZE - 8;

/// Identifies a page by its index in the database file.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PageId(pub u64);

impl PageId {
    /// The file header page. Id 0 also means "none" in on-disk pointers.
    pub const HEADER: PageId = PageId(0);
}

pub type PageBuf = [u8; PAGE_SIZE];

/// The page LSN stored in the trailer of `buf`.
pub fn page_lsn(buf: &PageBuf) -> Lsn {
    let mut b = [0u8; 8];
    b.copy_from_slice(&buf[PAGE_LSN_OFFSET..]);
    u64::from_le_bytes(b)
}

/// Stores `lsn` in the trailer of `buf`.
pub fn set_page_lsn(buf: &mut PageBuf, lsn: Lsn) {
    buf[PAGE_LSN_OFFSET..].copy_from_slice(&lsn.to_le_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_lsn_roundtrip_in_trailer() {
        let mut buf = [0u8; PAGE_SIZE];
        set_page_lsn(&mut buf, 0x0102_0304_0506_0708);
        assert_eq!(page_lsn(&buf), 0x0102_0304_0506_0708);
        assert_eq!(buf[PAGE_LSN_OFFSET], 0x08);
        assert!(buf[..PAGE_USABLE].iter().all(|&b| b == 0));
    }
}
