use std::path::Path;

use crate::error::{Error, Result};
use crate::io::{FileIo, OsFile};
use crate::page::{PAGE_SIZE, PageBuf, PageId};

/// Header page layout (page 0), all integers little-endian. The header is an
/// ordinary page cached by the buffer pool; these offsets are shared with it.
pub(crate) const MAGIC: [u8; 8] = *b"RUSTQL\0\x01";
pub(crate) const FORMAT_VERSION: u32 = 5;
/// The previous format, still opened: `BufferPool::open*` rewrites its
/// header version to `FORMAT_VERSION` (v5 only adds the statistics catalog
/// record, which v4 readers would take for a corrupt table).
pub(crate) const FORMAT_V4: u32 = 4;
pub(crate) const HDR_VERSION: usize = 8;
pub(crate) const HDR_PAGE_COUNT: usize = 12;
pub(crate) const HDR_FREE_HEAD: usize = 20;
pub(crate) const HDR_ROOT: usize = 28;
pub(crate) const HDR_NEXT_TXN: usize = 36;
/// The transaction-system page id (see `crate::undo`).
pub(crate) const HDR_TRX_SYS: usize = 44;
/// Bytes of the header page holding fields.
const HDR_LEN: usize = 52;

/// Raw page I/O over one data file. Page `id` lives at `id * PAGE_SIZE`.
///
/// It knows nothing of the header's fields beyond `check_format`: the
/// header page (page 0) is read and written like any other page, by the
/// buffer pool, through logged mini-transactions. A free page stores the
/// next free page id as u64 LE in bytes 0..8.
pub struct DiskManager {
    file: Box<dyn FileIo>,
    /// The file was empty when opened: a brand-new database.
    new: bool,
    /// Header fields as found on disk at open (zeros for a new file).
    head: [u8; HDR_LEN],
}

impl DiskManager {
    /// Opens (creating if missing) the data file at `path`.
    pub fn open(path: &Path) -> Result<DiskManager> {
        DiskManager::new(Box::new(OsFile::open(path)?))
    }

    /// Wraps `file` after `check_format`.
    pub fn new(mut file: Box<dyn FileIo>) -> Result<DiskManager> {
        let new = file.is_empty()?;
        let mut head = [0u8; HDR_LEN];
        if !new {
            file.read_at(0, &mut head)?;
            check_format(&head)?;
        }
        Ok(DiskManager { file, new, head })
    }

    /// True if the file was empty when opened.
    pub fn is_new(&self) -> bool {
        self.new
    }

    /// `page_count` as stored on disk when the file was opened (0 if new).
    pub(crate) fn initial_page_count(&self) -> u64 {
        read_u64(&self.head, HDR_PAGE_COUNT)
    }

    /// `root_pointer` as stored on disk when the file was opened.
    pub(crate) fn initial_root_pointer(&self) -> u64 {
        read_u64(&self.head, HDR_ROOT)
    }

    /// `trx_sys` as stored on disk when the file was opened.
    pub(crate) fn initial_trx_sys(&self) -> PageId {
        PageId(read_u64(&self.head, HDR_TRX_SYS))
    }

    /// Reads page `id` into `buf`. Bytes past the end of the file read as
    /// zeros: such a page was allocated but never written.
    pub fn read_page(&mut self, id: PageId, buf: &mut PageBuf) -> Result<()> {
        assert_no_pool_mutex();
        let n = self.file.read_at(id.0 * PAGE_SIZE as u64, buf)?;
        buf[n..].fill(0);
        Ok(())
    }

    /// Writes `buf` to page `id`.
    pub fn write_page(&mut self, id: PageId, buf: &PageBuf) -> Result<()> {
        assert_no_pool_mutex();
        self.file.write_at(id.0 * PAGE_SIZE as u64, buf)
    }

    /// The data file's length in bytes.
    pub(crate) fn len(&mut self) -> Result<u64> {
        assert_no_pool_mutex();
        self.file.len()
    }

    /// Flushes the file to stable storage.
    pub fn sync(&mut self) -> Result<()> {
        assert_no_pool_mutex();
        self.file.sync()
    }
}

/// No data-file I/O happens under a buffer pool's mutex (a debug check).
fn assert_no_pool_mutex() {
    debug_assert!(
        !crate::buffer::pool_mutex_held(),
        "data-file I/O under the buffer pool mutex"
    );
}

/// Checks only the magic and format version (`FORMAT_VERSION` or
/// `FORMAT_V4`) in the first bytes of the file (sector 0 survives a torn
/// write). An all-zero start (header never written) passes: recovery or
/// bootstrap fills it in.
fn check_format(head: &[u8; HDR_LEN]) -> Result<()> {
    if head[..12].iter().all(|&b| b == 0) {
        return Ok(());
    }
    if head[0..8] != MAGIC {
        return Err(Error::Corrupt("bad magic".to_string()));
    }
    match read_u32(head, HDR_VERSION) {
        FORMAT_VERSION | FORMAT_V4 => Ok(()),
        v @ 1..=3 => Err(Error::OldFormat(v)),
        v => Err(Error::Corrupt(format!("unsupported format version {v}"))),
    }
}

pub(crate) fn read_u32(buf: &[u8], at: usize) -> u32 {
    let mut b = [0u8; 4];
    b.copy_from_slice(&buf[at..at + 4]);
    u32::from_le_bytes(b)
}

pub(crate) fn read_u64(buf: &[u8], at: usize) -> u64 {
    let mut b = [0u8; 8];
    b.copy_from_slice(&buf[at..at + 8]);
    u64::from_le_bytes(b)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::io::{FileIo, SimDisk};
    use crate::test_util::tmp;

    fn sim(disk: &SimDisk) -> DiskManager {
        DiskManager::new(Box::new(disk.file("data"))).unwrap()
    }

    #[test]
    fn empty_file_is_new() {
        let d = SimDisk::new(1);
        let dm = sim(&d);
        assert!(dm.is_new());
    }

    #[test]
    fn write_read_roundtrip() {
        let d = SimDisk::new(1);
        let mut dm = sim(&d);
        let buf: PageBuf = [0xAB; PAGE_SIZE];
        dm.write_page(PageId(1), &buf).unwrap();
        let mut out = [0u8; PAGE_SIZE];
        dm.read_page(PageId(1), &mut out).unwrap();
        assert_eq!(out, buf);
    }

    #[test]
    fn read_past_eof_is_zero_page() {
        let d = SimDisk::new(1);
        let mut dm = sim(&d);
        dm.write_page(PageId(1), &[7; PAGE_SIZE]).unwrap();
        let mut out = [9u8; PAGE_SIZE];
        dm.read_page(PageId(5), &mut out).unwrap();
        assert_eq!(out, [0u8; PAGE_SIZE]);
    }

    #[test]
    fn v1_file_refused() {
        let d = SimDisk::new(1);
        let mut f = d.file("data");
        let mut hdr = [0u8; PAGE_SIZE];
        hdr[0..8].copy_from_slice(&MAGIC);
        hdr[8..12].copy_from_slice(&1u32.to_le_bytes());
        f.write_at(0, &hdr).unwrap();
        let err = DiskManager::new(Box::new(f)).err().expect("v1 refused");
        assert_eq!(
            err.to_string(),
            "database file format 1 is from an older RustQL; recreate it"
        );
    }

    #[test]
    fn bad_magic_refused() {
        let d = SimDisk::new(1);
        let mut f = d.file("data");
        f.write_at(0, b"NOTRUSTQL-at-all").unwrap();
        assert!(matches!(
            DiskManager::new(Box::new(f)),
            Err(Error::Corrupt(_))
        ));
    }

    #[test]
    fn reopen_preserves_pages() {
        let (_g, p) = tmp();
        {
            let mut dm = DiskManager::open(&p).unwrap();
            let mut hdr = [0u8; PAGE_SIZE];
            hdr[0..8].copy_from_slice(&MAGIC);
            hdr[8..12].copy_from_slice(&FORMAT_VERSION.to_le_bytes());
            hdr[HDR_PAGE_COUNT..HDR_PAGE_COUNT + 8].copy_from_slice(&4u64.to_le_bytes());
            hdr[HDR_ROOT..HDR_ROOT + 8].copy_from_slice(&42u64.to_le_bytes());
            dm.write_page(PageId::HEADER, &hdr).unwrap();
            for i in 1..=3u8 {
                dm.write_page(PageId(i as u64), &[i; PAGE_SIZE]).unwrap();
            }
            dm.sync().unwrap();
        }
        let mut dm = DiskManager::open(&p).unwrap();
        assert!(!dm.is_new());
        assert_eq!(dm.initial_page_count(), 4);
        assert_eq!(dm.initial_root_pointer(), 42);
        for i in 1..=3u8 {
            let mut out = [0u8; PAGE_SIZE];
            dm.read_page(PageId(i as u64), &mut out).unwrap();
            assert_eq!(out, [i; PAGE_SIZE]);
        }
    }
}
