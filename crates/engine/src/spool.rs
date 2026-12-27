//! A disk spool behind a ring buffer: room for many times more than memory, on a fast drive
//! (an SSD), so a source slower than the tape drive is written in long bursts with few stops.
//!
//! Blocks are appended in order to segment files in a directory of the spool's own and read
//! back in the same order; a segment is deleted once the drive has taken everything in it, and
//! the directory when the spool goes. Directories left by processes that no longer run are
//! removed when a new spool starts.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::unix::fs::{DirBuilderExt, FileExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

/// Where a ring may spool, and how much.
#[derive(Debug, Clone, PartialEq)]
pub struct SpoolConfig {
    pub dir: PathBuf,
    pub size: u64,
}

/// Segment file size: a block never straddles two.
const SEGMENT: u64 = 1 << 30;
const PREFIX: &str = "ltoarc-spool-";

pub struct Spool {
    dir: PathBuf,
    segment: u64,
    /// Producer side: next offset, and the segment being written.
    tail: Mutex<(u64, Option<(u64, File)>)>,
    /// Consumer side: the segment being read, and a window of it read in one go.
    head: Mutex<Option<Head>>,
}

struct Head {
    seg: u64,
    file: File,
    /// Offset in the segment of `win`, the data read ahead.
    at: u64,
    win: Vec<u8>,
}

/// Spooled data is read in pieces this large: one block at a time, a SATA SSD delivered
/// about 200 MB/s, too slow to keep a tape drive at full speed.
const WINDOW: u64 = 32 << 20;

impl Spool {
    /// A new spool in a directory of its own under `root`.
    pub fn create(root: &Path) -> io::Result<Spool> {
        Spool::with_segments(root, SEGMENT)
    }

    fn with_segments(root: &Path, segment: u64) -> io::Result<Spool> {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        ltoarc_catalog::private::dir(root)?;
        remove_stale(root);
        let dir = root.join(format!("{PREFIX}{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
        // It holds the files being saved, as they are.
        std::fs::DirBuilder::new().mode(0o700).create(&dir)?;
        Ok(Spool { dir, segment, tail: Mutex::new((0, None)), head: Mutex::new(None) })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn segment(&self, n: u64) -> PathBuf {
        self.dir.join(format!("{n:08}"))
    }

    /// Append a block; its offset, to read it back with.
    pub fn append(&self, data: &[u8]) -> io::Result<u64> {
        let mut t = self.tail.lock().unwrap();
        let (len, size) = (data.len() as u64, self.segment);
        if t.0 % size + len > size {
            t.0 = (t.0 / size + 1) * size;
        }
        let (off, seg) = (t.0, t.0 / size);
        if t.1.as_ref().map(|f| f.0) != Some(seg) {
            let f = OpenOptions::new().create(true).write(true).truncate(false).mode(0o600).open(self.segment(seg))?;
            t.1 = Some((seg, f));
        }
        t.1.as_ref().unwrap().1.write_all_at(data, off % size)?;
        t.0 = off + len;
        Ok(off)
    }

    /// Read back `len` bytes appended at `off`. Reads go in order: segments before the one read
    /// are written out, and are deleted. A segment is read in windows of [`WINDOW`], and the
    /// next one is announced to the kernel, which reads it ahead.
    pub fn read(&self, off: u64, len: usize) -> io::Result<Vec<u8>> {
        let mut h = self.head.lock().unwrap();
        let seg = off / self.segment;
        if h.as_ref().map(|f| f.seg) != Some(seg) {
            if let Some(old) = h.take() {
                for s in old.seg..seg {
                    let _ = std::fs::remove_file(self.segment(s));
                }
            }
            let file = File::open(self.segment(seg))?;
            advise(&file, libc::POSIX_FADV_SEQUENTIAL);
            if let Ok(next) = File::open(self.segment(seg + 1)) {
                advise(&next, libc::POSIX_FADV_WILLNEED);
            }
            *h = Some(Head { seg, file, at: 0, win: Vec::new() });
        }
        let head = h.as_mut().unwrap();
        let (pos, end) = (off % self.segment, off % self.segment + len as u64);
        if pos < head.at || end > head.at + head.win.len() as u64 {
            // A new window from here: as far as the segment has been written.
            let have = head.file.metadata()?.len();
            let n = (WINDOW.max(len as u64)).min(have.saturating_sub(pos)).max(len as u64);
            head.win.resize(n as usize, 0);
            head.file.read_exact_at(&mut head.win, pos)?;
            head.at = pos;
        }
        let from = (pos - head.at) as usize;
        Ok(head.win[from..from + len].to_vec())
    }
}

/// A hint to the kernel about how a file will be read (it may ignore it).
fn advise(f: &File, how: libc::c_int) {
    use std::os::fd::AsRawFd;
    // SAFETY: posix_fadvise only reads the descriptor, which `f` keeps open.
    unsafe {
        libc::posix_fadvise(f.as_raw_fd(), 0, 0, how);
    }
}

impl Drop for Spool {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Remove spool directories of processes that no longer run (a crash, a kill).
fn remove_stale(root: &Path) {
    let Ok(entries) = std::fs::read_dir(root) else { return };
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let Some(pid) = name.strip_prefix(PREFIX).and_then(|r| r.split('-').next()).and_then(|p| p.parse::<u32>().ok()) else { continue };
        if !Path::new(&format!("/proc/{pid}")).exists() {
            let _ = std::fs::remove_dir_all(e.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_come_back_in_order_and_segments_go() {
        let root = tempfile::tempdir().unwrap();
        // A stale spool of a process that no longer runs is cleared.
        std::fs::create_dir(root.path().join(format!("{PREFIX}4294967-0"))).unwrap();
        let seg = 1 << 20;
        let s = Spool::with_segments(root.path(), seg).unwrap();
        assert!(!root.path().join(format!("{PREFIX}4294967-0")).exists());
        let block = |i: u64, n: usize| (0..n).map(|k| (i as usize * 31 + k) as u8).collect::<Vec<u8>>();
        // 600 KiB blocks: the second does not fit in the first 1 MiB segment and starts the next.
        let big = 600 << 10;
        let offs: Vec<u64> = (0..3).map(|i| s.append(&block(i, big)).unwrap()).collect();
        assert_eq!(offs, vec![0, seg, 2 * seg]);
        assert_eq!(s.read(offs[0], big).unwrap(), block(0, big));
        assert!(s.segment(0).exists());
        for p in [s.dir().to_path_buf(), s.segment(0)] {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&p).unwrap().permissions().mode() & 0o077, 0, "{}", p.display());
        }
        // Reading into the next segment deletes the first.
        assert_eq!(s.read(offs[1], big).unwrap(), block(1, big));
        assert!(!s.segment(0).exists());
        assert_eq!(s.read(offs[2], big).unwrap(), block(2, big));
        let dir = s.dir().to_path_buf();
        drop(s);
        assert!(!dir.exists());
    }
}
