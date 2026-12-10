//! File I/O abstraction: a real OS file and a crashable in-memory simulation.

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};

use crate::error::{Error, Result};

const SECTOR: usize = 512;

/// Positional file access with explicit durability.
pub trait FileIo: Send {
    /// Reads into `buf` at `off`; returns bytes read (short only at EOF).
    fn read_at(&mut self, off: u64, buf: &mut [u8]) -> Result<usize>;
    fn write_at(&mut self, off: u64, buf: &[u8]) -> Result<()>;
    fn sync(&mut self) -> Result<()>;
    fn len(&mut self) -> Result<u64>;
    fn is_empty(&mut self) -> Result<bool> {
        Ok(self.len()? == 0)
    }
    fn set_len(&mut self, len: u64) -> Result<()>;
}

/// A file on the real file system.
pub struct OsFile {
    file: File,
}

impl OsFile {
    /// Opens `path` for reading and writing, creating it if missing.
    pub fn open(path: impl AsRef<Path>) -> Result<OsFile> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        Ok(OsFile { file })
    }
}

impl FileIo for OsFile {
    fn read_at(&mut self, off: u64, buf: &mut [u8]) -> Result<usize> {
        self.file.seek(SeekFrom::Start(off))?;
        let mut n = 0;
        while n < buf.len() {
            let r = self.file.read(&mut buf[n..])?;
            if r == 0 {
                break;
            }
            n += r;
        }
        Ok(n)
    }

    fn write_at(&mut self, off: u64, buf: &[u8]) -> Result<()> {
        self.file.seek(SeekFrom::Start(off))?;
        self.file.write_all(buf)?;
        Ok(())
    }

    fn sync(&mut self) -> Result<()> {
        self.file.sync_all()?;
        Ok(())
    }

    fn len(&mut self) -> Result<u64> {
        Ok(self.file.metadata()?.len())
    }

    fn set_len(&mut self, len: u64) -> Result<()> {
        self.file.set_len(len)?;
        Ok(())
    }
}

enum PendingOp {
    Write { off: u64, data: Vec<u8> },
    SetLen(u64),
}

#[derive(Default)]
struct SimState {
    /// What reads see: durable content plus all pending operations.
    live: Vec<u8>,
    /// What is guaranteed to survive a crash.
    synced: Vec<u8>,
    pending: Vec<PendingOp>,
}

struct DiskInner {
    rng: u64,
    files: HashMap<String, SimState>,
    /// Operations still allowed before failures start.
    fail_remaining: Option<u64>,
}

impl DiskInner {
    fn next_u64(&mut self) -> u64 {
        // xorshift64*
        let mut x = self.rng;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.rng = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn count_op(&mut self) -> Result<()> {
        if let Some(r) = &mut self.fail_remaining {
            if *r == 0 {
                return Err(Error::Io(std::io::Error::other("simulated I/O failure")));
            }
            *r -= 1;
        }
        Ok(())
    }
}

fn apply_write(buf: &mut Vec<u8>, off: u64, data: &[u8]) {
    let off = off as usize;
    let end = off + data.len();
    if buf.len() < end {
        buf.resize(end, 0);
    }
    buf[off..end].copy_from_slice(data);
}

/// A simulated disk holding named files that can crash and tear writes.
#[derive(Clone)]
pub struct SimDisk {
    inner: Arc<Mutex<DiskInner>>,
}

impl SimDisk {
    pub fn new(seed: u64) -> SimDisk {
        // xorshift must not start at zero.
        let rng = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ 0xD1B5_4A32_D192_ED03;
        SimDisk {
            inner: Arc::new(Mutex::new(DiskInner {
                rng: if rng == 0 { 1 } else { rng },
                files: HashMap::new(),
                fail_remaining: None,
            })),
        }
    }

    fn lock(&self) -> MutexGuard<'_, DiskInner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Returns a handle to the named file, creating it empty if missing.
    pub fn file(&self, name: &str) -> SimFile {
        self.lock().files.entry(name.to_string()).or_default();
        SimFile {
            disk: self.clone(),
            name: name.to_string(),
        }
    }

    /// Simulates power loss: keeps synced state plus a seeded random subset of
    /// pending writes (per 512-byte sector) and pending length changes (whole).
    pub fn crash(&self) {
        let mut guard = self.lock();
        let inner = &mut *guard;
        let mut names: Vec<String> = inner.files.keys().cloned().collect();
        names.sort();
        for name in names {
            let mut st = std::mem::take(inner.files.get_mut(&name).expect("file exists"));
            let mut result = std::mem::take(&mut st.synced);
            for op in st.pending.drain(..) {
                match op {
                    PendingOp::SetLen(len) => {
                        if inner.next_u64() & 1 == 1 {
                            result.resize(len as usize, 0);
                        }
                    }
                    PendingOp::Write { off, data } => {
                        let end = off + data.len() as u64;
                        let mut pos = off;
                        while pos < end {
                            let sector_end = (pos / SECTOR as u64 + 1) * SECTOR as u64;
                            let chunk_end = sector_end.min(end);
                            if inner.next_u64() & 1 == 1 {
                                let a = (pos - off) as usize;
                                let b = (chunk_end - off) as usize;
                                apply_write(&mut result, pos, &data[a..b]);
                            }
                            pos = chunk_end;
                        }
                    }
                }
            }
            st.live = result.clone();
            st.synced = result;
            inner.files.insert(name, st);
        }
    }

    /// After `Some(n)`, the (n+1)-th later write, sync or set_len fails.
    pub fn set_fail_after(&self, ops: Option<u64>) {
        self.lock().fail_remaining = ops;
    }
}

/// A handle to one file of a [`SimDisk`].
pub struct SimFile {
    disk: SimDisk,
    name: String,
}

impl SimFile {
    fn with_state<T>(&self, f: impl FnOnce(&mut DiskInner, &str) -> Result<T>) -> Result<T> {
        let mut guard = self.disk.lock();
        f(&mut guard, &self.name)
    }
}

impl FileIo for SimFile {
    fn read_at(&mut self, off: u64, buf: &mut [u8]) -> Result<usize> {
        self.with_state(|d, name| {
            let live = &d.files[name].live;
            let off = off as usize;
            if off >= live.len() {
                return Ok(0);
            }
            let n = buf.len().min(live.len() - off);
            buf[..n].copy_from_slice(&live[off..off + n]);
            Ok(n)
        })
    }

    fn write_at(&mut self, off: u64, buf: &[u8]) -> Result<()> {
        self.with_state(|d, name| {
            d.count_op()?;
            let st = d.files.get_mut(name).expect("file exists");
            apply_write(&mut st.live, off, buf);
            st.pending.push(PendingOp::Write {
                off,
                data: buf.to_vec(),
            });
            Ok(())
        })
    }

    fn sync(&mut self) -> Result<()> {
        self.with_state(|d, name| {
            d.count_op()?;
            let st = d.files.get_mut(name).expect("file exists");
            st.synced = st.live.clone();
            st.pending.clear();
            Ok(())
        })
    }

    fn len(&mut self) -> Result<u64> {
        self.with_state(|d, name| Ok(d.files[name].live.len() as u64))
    }

    fn set_len(&mut self, len: u64) -> Result<()> {
        self.with_state(|d, name| {
            d.count_op()?;
            let st = d.files.get_mut(name).expect("file exists");
            st.live.resize(len as usize, 0);
            st.pending.push(PendingOp::SetLen(len));
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_path(name: &str) -> std::path::PathBuf {
        let mut p = std::env::temp_dir();
        p.push(format!("rustql-io-{}-{name}", std::process::id()));
        p
    }

    #[test]
    fn simfile_reads_back_writes() {
        let disk = SimDisk::new(1);
        let mut f = disk.file("a");
        f.write_at(10, b"hello").unwrap();
        let mut buf = [0u8; 5];
        assert_eq!(f.read_at(10, &mut buf).unwrap(), 5);
        assert_eq!(&buf, b"hello");
        assert_eq!(f.len().unwrap(), 15);
        let mut z = [1u8; 10];
        f.read_at(0, &mut z).unwrap();
        assert_eq!(z, [0u8; 10]);
    }

    #[test]
    fn simfile_short_read_past_eof() {
        let disk = SimDisk::new(1);
        let mut f = disk.file("a");
        f.write_at(0, b"abcd").unwrap();
        let mut buf = [0u8; 8];
        assert_eq!(f.read_at(2, &mut buf).unwrap(), 2);
        assert_eq!(&buf[..2], b"cd");
        assert_eq!(f.read_at(100, &mut buf).unwrap(), 0);
    }

    #[test]
    fn synced_writes_survive_crash() {
        let disk = SimDisk::new(7);
        let mut f = disk.file("a");
        f.write_at(0, &[9u8; 2000]).unwrap();
        f.sync().unwrap();
        disk.crash();
        let mut g = disk.file("a");
        let mut buf = vec![0u8; 2000];
        assert_eq!(g.read_at(0, &mut buf).unwrap(), 2000);
        assert!(buf.iter().all(|&b| b == 9));
    }

    #[test]
    fn unsynced_writes_may_tear() {
        let mut saw_mix = false;
        for seed in 0..50 {
            let disk = SimDisk::new(seed);
            let mut f = disk.file("a");
            f.write_at(0, &vec![1u8; 16384]).unwrap();
            f.sync().unwrap();
            f.write_at(0, &vec![2u8; 16384]).unwrap();
            disk.crash();
            let mut g = disk.file("a");
            let mut buf = vec![0u8; 16384];
            assert_eq!(g.read_at(0, &mut buf).unwrap(), 16384);
            let mut kinds = [false; 2];
            for s in buf.chunks(512) {
                assert!(s.iter().all(|&b| b == s[0]));
                assert!(s[0] == 1 || s[0] == 2);
                kinds[(s[0] - 1) as usize] = true;
            }
            if kinds[0] && kinds[1] {
                saw_mix = true;
            }
        }
        assert!(saw_mix);
    }

    #[test]
    fn pending_set_len_all_or_nothing() {
        let mut kept = 0;
        let mut dropped = 0;
        for seed in 0..50 {
            let disk = SimDisk::new(seed);
            let mut f = disk.file("a");
            f.write_at(0, &[5u8; 4096]).unwrap();
            f.sync().unwrap();
            f.set_len(1024).unwrap();
            disk.crash();
            let mut g = disk.file("a");
            match g.len().unwrap() {
                1024 => kept += 1,
                4096 => dropped += 1,
                n => panic!("partial set_len: {n}"),
            }
        }
        assert!(kept > 0 && dropped > 0);
    }

    #[test]
    fn fail_after_injects_io_error() {
        let disk = SimDisk::new(1);
        let mut f = disk.file("a");
        let mut h = disk.file("b");
        disk.set_fail_after(Some(2));
        f.write_at(0, b"x").unwrap();
        h.sync().unwrap();
        assert!(matches!(f.write_at(0, b"y"), Err(crate::Error::Io(_))));
        assert!(matches!(f.set_len(0), Err(crate::Error::Io(_))));
        disk.set_fail_after(None);
        f.write_at(0, b"z").unwrap();
    }

    #[test]
    fn osfile_roundtrip() {
        let path = temp_path("roundtrip");
        let _ = std::fs::remove_file(&path);
        {
            let mut f = OsFile::open(&path).unwrap();
            assert_eq!(f.len().unwrap(), 0);
            f.write_at(4, b"data").unwrap();
            f.sync().unwrap();
            assert_eq!(f.len().unwrap(), 8);
            let mut buf = [0u8; 16];
            assert_eq!(f.read_at(4, &mut buf).unwrap(), 4);
            assert_eq!(&buf[..4], b"data");
            f.set_len(2).unwrap();
            assert_eq!(f.len().unwrap(), 2);
        }
        let _ = std::fs::remove_file(&path);
    }
}
