use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;

use crate::error::{Error, Result};
use crate::page::{PAGE_SIZE, PageBuf, PageId};

const MAGIC: [u8; 8] = *b"RUSTQL\0\x01";
const FORMAT_VERSION: u32 = 1;

/// Reads and writes fixed-size pages in a single file.
///
/// Page 0 is a private header: magic (0..8), format version u32 (8..12),
/// page_count u64 (12..20), free_list_head u64 (20..28), root_pointer u64
/// (28..36), all little-endian. The root pointer is an opaque value for the
/// layers above (0 = unset). A free page stores the next free page id as u64
/// LE in bytes 0..8.
pub struct DiskManager {
    file: File,
    page_count: u64,
    free_list_head: u64,
    root_pointer: u64,
}

impl DiskManager {
    /// Opens the database file, creating it with a header if missing or empty.
    pub fn open(path: &Path) -> Result<DiskManager> {
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        let len = file.metadata()?.len();
        if len == 0 {
            let mut dm = DiskManager {
                file,
                page_count: 1,
                free_list_head: 0,
                root_pointer: 0,
            };
            dm.write_header()?;
            return Ok(dm);
        }
        if len < PAGE_SIZE as u64 {
            return Err(Error::Corrupt(format!(
                "file is {len} bytes, shorter than one page"
            )));
        }
        if len % PAGE_SIZE as u64 != 0 {
            return Err(Error::Corrupt(format!(
                "file is {len} bytes, not a whole number of pages"
            )));
        }
        let mut hdr = [0u8; PAGE_SIZE];
        file.seek(SeekFrom::Start(0))?;
        file.read_exact(&mut hdr)?;
        if hdr[0..8] != MAGIC {
            return Err(Error::Corrupt("bad magic".to_string()));
        }
        let version = read_u32(&hdr, 8);
        if version != FORMAT_VERSION {
            return Err(Error::Corrupt(format!(
                "unsupported format version {version}"
            )));
        }
        let page_count = read_u64(&hdr, 12);
        let free_list_head = read_u64(&hdr, 20);
        let root_pointer = read_u64(&hdr, 28);
        if page_count == 0 {
            return Err(Error::Corrupt("page count is zero".to_string()));
        }
        let expected = page_count.checked_mul(PAGE_SIZE as u64);
        if expected.is_none_or(|e| len < e) {
            return Err(Error::Corrupt(format!(
                "file is {len} bytes but header claims {page_count} pages"
            )));
        }
        if free_list_head >= page_count {
            return Err(Error::Corrupt(format!(
                "free list head {free_list_head} out of range"
            )));
        }
        Ok(DiskManager {
            file,
            page_count,
            free_list_head,
            root_pointer,
        })
    }

    fn check_data_page(&self, id: PageId) -> Result<()> {
        if id == PageId::HEADER || id.0 >= self.page_count {
            return Err(Error::PageOutOfBounds(id));
        }
        Ok(())
    }

    fn raw_read(&mut self, id: PageId, buf: &mut PageBuf) -> Result<()> {
        self.file.seek(SeekFrom::Start(id.0 * PAGE_SIZE as u64))?;
        self.file.read_exact(buf)?;
        Ok(())
    }

    fn raw_write(&mut self, id: PageId, buf: &PageBuf) -> Result<()> {
        self.file.seek(SeekFrom::Start(id.0 * PAGE_SIZE as u64))?;
        self.file.write_all(buf)?;
        Ok(())
    }

    fn write_header(&mut self) -> Result<()> {
        let mut hdr = [0u8; PAGE_SIZE];
        hdr[0..8].copy_from_slice(&MAGIC);
        hdr[8..12].copy_from_slice(&FORMAT_VERSION.to_le_bytes());
        hdr[12..20].copy_from_slice(&self.page_count.to_le_bytes());
        hdr[20..28].copy_from_slice(&self.free_list_head.to_le_bytes());
        hdr[28..36].copy_from_slice(&self.root_pointer.to_le_bytes());
        self.raw_write(PageId::HEADER, &hdr)
    }

    /// The opaque root pointer stored in the header (0 if never set).
    pub fn root_pointer(&self) -> u64 {
        self.root_pointer
    }

    /// Sets the root pointer and writes the header immediately.
    pub fn set_root_pointer(&mut self, v: u64) -> Result<()> {
        self.root_pointer = v;
        self.write_header()
    }

    /// Reads data page `id` into `buf`. The header page is not readable.
    pub fn read_page(&mut self, id: PageId, buf: &mut PageBuf) -> Result<()> {
        self.check_data_page(id)?;
        self.raw_read(id, buf)
    }

    /// Writes `buf` to data page `id`. The header page is not writable.
    pub fn write_page(&mut self, id: PageId, buf: &PageBuf) -> Result<()> {
        self.check_data_page(id)?;
        self.raw_write(id, buf)
    }

    /// Pops the free list, else appends a page. The returned page is zeroed.
    pub fn allocate_page(&mut self) -> Result<PageId> {
        let zero = [0u8; PAGE_SIZE];
        if self.free_list_head != 0 {
            let id = PageId(self.free_list_head);
            let mut buf = [0u8; PAGE_SIZE];
            self.raw_read(id, &mut buf)?;
            let next = read_u64(&buf, 0);
            if next >= self.page_count {
                return Err(Error::Corrupt(format!(
                    "free list link {next} out of range"
                )));
            }
            self.raw_write(id, &zero)?;
            self.free_list_head = next;
            self.write_header()?;
            Ok(id)
        } else {
            let id = PageId(self.page_count);
            self.raw_write(id, &zero)?;
            self.page_count += 1;
            self.write_header()?;
            Ok(id)
        }
    }

    /// Pushes data page `id` onto the free list.
    pub fn deallocate_page(&mut self, id: PageId) -> Result<()> {
        self.check_data_page(id)?;
        let mut buf = [0u8; PAGE_SIZE];
        buf[0..8].copy_from_slice(&self.free_list_head.to_le_bytes());
        self.raw_write(id, &buf)?;
        self.free_list_head = id.0;
        self.write_header()
    }

    /// Total pages in the file, including the header page.
    pub fn page_count(&self) -> u64 {
        self.page_count
    }

    /// Writes the header and flushes the file to stable storage.
    pub fn sync(&mut self) -> Result<()> {
        self.write_header()?;
        self.file.sync_all()?;
        Ok(())
    }
}

fn read_u32(buf: &[u8], at: usize) -> u32 {
    let mut b = [0u8; 4];
    b.copy_from_slice(&buf[at..at + 4]);
    u32::from_le_bytes(b)
}

fn read_u64(buf: &[u8], at: usize) -> u64 {
    let mut b = [0u8; 8];
    b.copy_from_slice(&buf[at..at + 8]);
    u64::from_le_bytes(b)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_util::tmp;

    #[test]
    fn new_file_has_only_header() {
        let (_g, p) = tmp();
        let dm = DiskManager::open(&p).unwrap();
        assert_eq!(dm.page_count(), 1);
    }

    #[test]
    fn root_pointer_defaults_to_zero() {
        let (_g, p) = tmp();
        let dm = DiskManager::open(&p).unwrap();
        assert_eq!(dm.root_pointer(), 0);
    }

    #[test]
    fn root_pointer_persists() {
        let (_g, p) = tmp();
        {
            let mut dm = DiskManager::open(&p).unwrap();
            dm.set_root_pointer(42).unwrap();
        }
        let dm = DiskManager::open(&p).unwrap();
        assert_eq!(dm.root_pointer(), 42);
    }

    #[test]
    fn write_read_roundtrip() {
        let (_g, p) = tmp();
        let mut dm = DiskManager::open(&p).unwrap();
        let id = dm.allocate_page().unwrap();
        assert_eq!(id, PageId(1));
        let buf: PageBuf = [0xAB; PAGE_SIZE];
        dm.write_page(id, &buf).unwrap();
        let mut out = [0u8; PAGE_SIZE];
        dm.read_page(id, &mut out).unwrap();
        assert_eq!(out, buf);
    }

    #[test]
    fn reopen_preserves_pages() {
        let (_g, p) = tmp();
        {
            let mut dm = DiskManager::open(&p).unwrap();
            for i in 1..=3u8 {
                let id = dm.allocate_page().unwrap();
                dm.write_page(id, &[i; PAGE_SIZE]).unwrap();
            }
            dm.sync().unwrap();
        }
        let mut dm = DiskManager::open(&p).unwrap();
        assert_eq!(dm.page_count(), 4);
        for i in 1..=3u8 {
            let mut out = [0u8; PAGE_SIZE];
            dm.read_page(PageId(i as u64), &mut out).unwrap();
            assert_eq!(out, [i; PAGE_SIZE]);
        }
    }

    #[test]
    fn deallocate_then_allocate_reuses() {
        let (_g, p) = tmp();
        let mut dm = DiskManager::open(&p).unwrap();
        for _ in 0..3 {
            dm.allocate_page().unwrap();
        }
        dm.write_page(PageId(2), &[7; PAGE_SIZE]).unwrap();
        dm.deallocate_page(PageId(2)).unwrap();
        let id = dm.allocate_page().unwrap();
        assert_eq!(id, PageId(2));
        let mut out = [1u8; PAGE_SIZE];
        dm.read_page(id, &mut out).unwrap();
        assert_eq!(out, [0u8; PAGE_SIZE]);
        assert_eq!(dm.page_count(), 4);
    }

    #[test]
    fn read_out_of_bounds() {
        let (_g, p) = tmp();
        let mut dm = DiskManager::open(&p).unwrap();
        let mut out = [0u8; PAGE_SIZE];
        assert!(matches!(
            dm.read_page(PageId(99), &mut out),
            Err(Error::PageOutOfBounds(PageId(99)))
        ));
        assert!(matches!(
            dm.read_page(PageId::HEADER, &mut out),
            Err(Error::PageOutOfBounds(PageId::HEADER))
        ));
    }

    #[test]
    fn open_rejects_bad_magic() {
        let (_g, p) = tmp();
        std::fs::write(&p, vec![0u8; PAGE_SIZE]).unwrap();
        assert!(matches!(DiskManager::open(&p), Err(Error::Corrupt(_))));
    }

    #[test]
    fn open_rejects_truncated_file() {
        let (_g, p) = tmp();
        {
            let mut dm = DiskManager::open(&p).unwrap();
            dm.allocate_page().unwrap();
            dm.sync().unwrap();
        }
        let f = std::fs::OpenOptions::new().write(true).open(&p).unwrap();
        f.set_len(PAGE_SIZE as u64 + 100).unwrap();
        drop(f);
        assert!(matches!(DiskManager::open(&p), Err(Error::Corrupt(_))));
    }

    #[test]
    fn open_rejects_partial_trailing_page() {
        let (_g, p) = tmp();
        {
            let mut dm = DiskManager::open(&p).unwrap();
            dm.allocate_page().unwrap();
            dm.sync().unwrap();
        }
        // The header still claims 2 pages, which the file does hold in full,
        // but a torn third page trails them.
        let f = std::fs::OpenOptions::new().write(true).open(&p).unwrap();
        f.set_len(2 * PAGE_SIZE as u64 + 100).unwrap();
        drop(f);
        assert!(matches!(DiskManager::open(&p), Err(Error::Corrupt(_))));
    }
}
