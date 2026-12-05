/// Size of every page in bytes (16 KiB, as InnoDB).
pub const PAGE_SIZE: usize = 16384;

/// Identifies a page by its index in the database file.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PageId(pub u64);

impl PageId {
    /// The file header page. Id 0 also means "none" in on-disk pointers.
    pub const HEADER: PageId = PageId(0);
}

pub type PageBuf = [u8; PAGE_SIZE];
