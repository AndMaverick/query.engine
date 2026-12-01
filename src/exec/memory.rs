//! Per query memory accounting and temporary spill files.

use crate::error::{Error, Result};
use crate::value::*;
use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

/// Shared byte budget for one query. Operators reserve before they buffer.
pub struct MemTracker {
    limit: usize,
    used: AtomicUsize,
    peak: AtomicUsize,
    pub spilled_bytes: AtomicU64,
    pub spill_files: AtomicU64,
    /// A per operator tracker reports its usage to the query level tracker as well.
    parent: Option<Arc<MemTracker>>,
}

impl MemTracker {
    pub fn new(limit: usize) -> Arc<MemTracker> {
        Arc::new(MemTracker { limit, used: AtomicUsize::new(0), peak: AtomicUsize::new(0), spilled_bytes: AtomicU64::new(0), spill_files: AtomicU64::new(0), parent: None })
    }
    /// A tracker with its own byte limit whose usage also counts toward this tracker's totals.
    /// Each buffering operator gets one, so concurrently running operators cannot starve each other.
    pub fn child(self: &Arc<Self>, limit: usize) -> Arc<MemTracker> {
        Arc::new(MemTracker { limit, used: AtomicUsize::new(0), peak: AtomicUsize::new(0), spilled_bytes: AtomicU64::new(0), spill_files: AtomicU64::new(0), parent: Some(self.clone()) })
    }
    pub fn limit(&self) -> usize {
        self.limit
    }
    pub fn used(&self) -> usize {
        self.used.load(Ordering::SeqCst)
    }
    pub fn peak(&self) -> usize {
        self.peak.load(Ordering::SeqCst)
    }
    fn try_reserve(&self, n: usize) -> bool {
        let mut cur = self.used.load(Ordering::SeqCst);
        loop {
            if cur + n > self.limit {
                return false;
            }
            match self.used.compare_exchange(cur, cur + n, Ordering::SeqCst, Ordering::SeqCst) {
                Ok(_) => {
                    self.peak.fetch_max(cur + n, Ordering::SeqCst);
                    if let Some(p) = &self.parent {
                        p.force_reserve(n);
                    }
                    return true;
                }
                Err(c) => cur = c,
            }
        }
    }
    fn force_reserve(&self, n: usize) {
        let v = self.used.fetch_add(n, Ordering::SeqCst) + n;
        self.peak.fetch_max(v, Ordering::SeqCst);
        if let Some(p) = &self.parent {
            p.force_reserve(n);
        }
    }
    fn release(&self, n: usize) {
        self.used.fetch_sub(n, Ordering::SeqCst);
        if let Some(p) = &self.parent {
            p.release(n);
        }
    }
}

/// RAII handle for bytes reserved from a [`MemTracker`].
pub struct Reservation {
    tracker: Arc<MemTracker>,
    bytes: usize,
}

impl Reservation {
    pub fn new(tracker: &Arc<MemTracker>) -> Reservation {
        Reservation { tracker: tracker.clone(), bytes: 0 }
    }
    /// Reserve more bytes; false (and no change) when the budget would be exceeded.
    pub fn try_grow(&mut self, n: usize) -> bool {
        if self.tracker.try_reserve(n) {
            self.bytes += n;
            true
        } else {
            false
        }
    }
    /// Reserve more bytes or fail with a resource error.
    pub fn grow(&mut self, n: usize, what: &str) -> Result<()> {
        if self.try_grow(n) {
            Ok(())
        } else {
            Err(Error::Resource(format!("{what} needs more than the {} byte query memory limit", self.tracker.limit)))
        }
    }
    /// Reserve unconditionally (used for the minimum working set of an operator).
    pub fn force_grow(&mut self, n: usize) {
        self.tracker.force_reserve(n);
        self.bytes += n;
    }
    pub fn shrink_all(&mut self) {
        self.tracker.release(self.bytes);
        self.bytes = 0;
    }
    pub fn bytes(&self) -> usize {
        self.bytes
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        self.tracker.release(self.bytes);
    }
}

/// Directory for spill files of one query; removed when dropped.
pub struct SpillDir {
    dir: PathBuf,
    next: AtomicU64,
    tracker: Arc<MemTracker>,
}

impl SpillDir {
    pub fn new(base: &Path, tracker: &Arc<MemTracker>) -> Result<Arc<SpillDir>> {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = base.join(format!("qe-spill-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::SeqCst)));
        Ok(Arc::new(SpillDir { dir, next: AtomicU64::new(0), tracker: tracker.clone() }))
    }
    pub fn create(self: &Arc<Self>) -> Result<SpillWriter> {
        std::fs::create_dir_all(&self.dir)?;
        let path = self.dir.join(format!("{}.run", self.next.fetch_add(1, Ordering::SeqCst)));
        let w = BufWriter::with_capacity(1 << 16, File::create(&path)?);
        self.tracker.spill_files.fetch_add(1, Ordering::Relaxed);
        Ok(SpillWriter { path, w: Some(w), rows: 0, bytes: 0, tracker: self.tracker.clone() })
    }
}

impl Drop for SpillDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

pub struct SpillWriter {
    path: PathBuf,
    w: Option<BufWriter<File>>,
    pub rows: u64,
    pub bytes: u64,
    tracker: Arc<MemTracker>,
}

impl SpillWriter {
    pub fn write_row(&mut self, row: &[Value]) -> Result<()> {
        let enc = encode_row(row);
        let w = self.w.as_mut().expect("spill file already finished");
        w.write_all(&(enc.len() as u32).to_le_bytes())?;
        w.write_all(&enc)?;
        self.rows += 1;
        self.bytes += enc.len() as u64 + 4;
        Ok(())
    }
    /// Flush and turn into a readable run.
    pub fn finish(mut self) -> Result<SpillRun> {
        let mut w = self.w.take().unwrap();
        w.flush()?;
        self.tracker.spilled_bytes.fetch_add(self.bytes, Ordering::Relaxed);
        let path = std::mem::take(&mut self.path);
        Ok(SpillRun { path, rows: self.rows })
    }
}

impl Drop for SpillWriter {
    fn drop(&mut self) {
        if self.w.is_some() {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

pub struct SpillRun {
    path: PathBuf,
    pub rows: u64,
}

impl SpillRun {
    pub fn reader(&self) -> Result<SpillReader> {
        Ok(SpillReader { r: BufReader::with_capacity(1 << 16, File::open(&self.path)?) })
    }
}

impl Drop for SpillRun {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

pub struct SpillReader {
    r: BufReader<File>,
}

impl SpillReader {
    pub fn next_row(&mut self) -> Result<Option<Row>> {
        let mut len = [0u8; 4];
        match self.r.read_exact(&mut len) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
            Err(e) => return Err(e.into()),
        }
        let mut buf = vec![0u8; u32::from_le_bytes(len) as usize];
        self.r.read_exact(&mut buf)?;
        Ok(Some(decode_row(&buf, None)?))
    }
}
