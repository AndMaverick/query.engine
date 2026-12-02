//! Pager: page file + write-ahead log, snapshot readers, single writer,
//! buffer pool and crash recovery.
//!
//! Durability model: a commit appends full page images to the WAL followed by a
//! commit marker (the last frame of the batch carries the database size) and
//! fsyncs. The main file is only modified by a checkpoint, which runs when no
//! reader is active. Recovery replays the WAL up to the last complete commit
//! and discards any torn tail; a damaged frame followed by a valid commit is
//! reported as corruption rather than silently dropped.

use super::btree;
use super::page::*;
use crate::error::{Error, Result};
use std::collections::{BTreeMap, HashMap};
use std::fs::{File, OpenOptions};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};

const MAGIC: &[u8; 8] = b"QENGDB01";
const WAL_MAGIC: &[u8; 8] = b"QEWAL001";
pub const FORMAT_VERSION: u32 = 1;
const WAL_HDR: u64 = 16;
const FRAME_HDR: usize = 24;
const FRAME_SIZE: u64 = (FRAME_HDR + PAGE_SIZE) as u64;
const POOL_SHARDS: usize = 8;

#[derive(Clone, Debug)]
pub struct Options {
    /// fsync the WAL on every commit and the main file on checkpoint.
    pub sync: bool,
    /// Checkpoint automatically once the WAL holds this many frames (and no reader is active).
    pub checkpoint_frames: u32,
    pub pool_pages: usize,
    /// Upper bound on pages a single transaction may dirty.
    pub max_dirty_pages: usize,
}

impl Default for Options {
    fn default() -> Self {
        Options { sync: true, checkpoint_frames: 2048, pool_pages: 4096, max_dirty_pages: 65536 }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DbHeader {
    pub db_pages: u32,
    pub freelist_head: u32,
    pub freelist_len: u32,
    pub catalog_root: u32,
}

impl DbHeader {
    fn to_page(self) -> Page {
        let mut p = Page::zeroed();
        p.set_kind(T_HEADER);
        p.0[8..16].copy_from_slice(MAGIC);
        p.set_u32(16, FORMAT_VERSION);
        p.set_u32(20, PAGE_SIZE as u32);
        p.set_u32(24, self.db_pages);
        p.set_u32(28, self.freelist_head);
        p.set_u32(32, self.catalog_root);
        p.set_u32(36, self.freelist_len);
        p
    }
    fn from_page(p: &Page) -> Result<DbHeader> {
        if p.kind() != T_HEADER || &p.0[8..16] != MAGIC {
            return Err(Error::corrupt("not a query.engine database file (bad magic)"));
        }
        if p.u32_at(16) != FORMAT_VERSION {
            return Err(Error::corrupt(format!("unsupported format version {}", p.u32_at(16))));
        }
        if p.u32_at(20) as usize != PAGE_SIZE {
            return Err(Error::corrupt("unsupported page size"));
        }
        Ok(DbHeader { db_pages: p.u32_at(24), freelist_head: p.u32_at(28), catalog_root: p.u32_at(32), freelist_len: p.u32_at(36) })
    }
}

#[derive(Default)]
pub struct PagerStats {
    pub pool_hits: AtomicU64,
    pub pool_misses: AtomicU64,
    pub commits: AtomicU64,
    pub checkpoints: AtomicU64,
    pub frames_written: AtomicU64,
    pub recovered_frames: AtomicU64,
    /// Automatic checkpoints that failed after their commit was already durable.
    pub checkpoint_failures: AtomicU64,
}

struct Slot {
    key: u64,
    page: Arc<Page>,
    referenced: bool,
}

/// One CLOCK (second chance) shard of the buffer pool.
#[derive(Default)]
struct Shard {
    slots: Vec<Slot>,
    map: HashMap<u64, usize>,
    hand: usize,
}

struct Pool {
    shards: Vec<Mutex<Shard>>,
    cap_per_shard: usize,
}

impl Pool {
    fn new(pages: usize) -> Pool {
        Pool { shards: (0..POOL_SHARDS).map(|_| Mutex::new(Shard::default())).collect(), cap_per_shard: (pages / POOL_SHARDS).max(2) }
    }
    fn shard(&self, key: u64) -> &Mutex<Shard> {
        &self.shards[(key.wrapping_mul(0x9E3779B97F4A7C15) >> 32) as usize % POOL_SHARDS]
    }
    fn get(&self, key: u64) -> Option<Arc<Page>> {
        let mut s = self.shard(key).lock().unwrap();
        let i = *s.map.get(&key)?;
        s.slots[i].referenced = true;
        Some(s.slots[i].page.clone())
    }
    fn put(&self, key: u64, page: Arc<Page>) {
        let cap = self.cap_per_shard;
        let mut s = self.shard(key).lock().unwrap();
        if let Some(&i) = s.map.get(&key) {
            s.slots[i] = Slot { key, page, referenced: true };
            return;
        }
        if s.slots.len() < cap {
            let i = s.slots.len();
            s.slots.push(Slot { key, page, referenced: true });
            s.map.insert(key, i);
            return;
        }
        loop {
            let h = s.hand;
            s.hand = (h + 1) % cap;
            if s.slots[h].referenced {
                s.slots[h].referenced = false;
            } else {
                let old = s.slots[h].key;
                s.map.remove(&old);
                s.slots[h] = Slot { key, page, referenced: true };
                s.map.insert(key, h);
                return;
            }
        }
    }
    fn clear(&self) {
        for s in &self.shards {
            let mut s = s.lock().unwrap();
            s.slots.clear();
            s.map.clear();
            s.hand = 0;
        }
    }
}

struct WalMeta {
    salt: u32,
    /// Number of valid (committed) frames in the log.
    frames: u32,
}

struct State {
    /// page -> ascending list of (commit seq, frame number)
    index: HashMap<PageId, Vec<(u64, u32)>>,
    seq: u64,
    /// Incremented every time a checkpoint restarts `seq` at zero, so (epoch, seq) identifies
    /// one committed state for the life of the process.
    epoch: u64,
    header: DbHeader,
}

pub struct Pager {
    path: PathBuf,
    file: File,
    wal_file: File,
    wal: Mutex<WalMeta>,
    state: RwLock<State>,
    readers: Mutex<BTreeMap<u64, usize>>,
    pool: Pool,
    gate: (Mutex<bool>, Condvar),
    pub opts: Options,
    poisoned: AtomicBool,
    pub stats: PagerStats,
    /// Test hook: abort (simulating a crash) after writing N bytes of the next WAL append.
    crash_after_bytes: AtomicU64,
    /// Test hook: make the next checkpoint fail with an I/O error.
    fail_next_checkpoint: AtomicBool,
}

fn wal_path(p: &Path) -> PathBuf {
    let mut s = p.as_os_str().to_owned();
    s.push("-wal");
    PathBuf::from(s)
}

fn frame_crc(hdr20: &[u8], data: &[u8]) -> u32 {
    let mut h = crc32fast::Hasher::new();
    h.update(hdr20);
    h.update(data);
    h.finalize()
}

fn encode_frame(buf: &mut Vec<u8>, id: PageId, seq: u64, commit_pages: u32, salt: u32, page: &Page) {
    let mut h = [0u8; FRAME_HDR];
    h[0..4].copy_from_slice(&id.to_le_bytes());
    h[4..12].copy_from_slice(&seq.to_le_bytes());
    h[12..16].copy_from_slice(&commit_pages.to_le_bytes());
    h[16..20].copy_from_slice(&salt.to_le_bytes());
    let c = frame_crc(&h[..20], &page.0[..]);
    h[20..24].copy_from_slice(&c.to_le_bytes());
    buf.extend_from_slice(&h);
    buf.extend_from_slice(&page.0[..]);
}

struct Frame {
    id: PageId,
    seq: u64,
    commit_pages: u32,
}

/// Validate a frame buffer (header + page). Returns None when invalid.
fn decode_frame(buf: &[u8], salt: u32) -> Option<Frame> {
    if buf.len() != FRAME_SIZE as usize {
        return None;
    }
    let stored = u32::from_le_bytes(buf[20..24].try_into().unwrap());
    if stored != frame_crc(&buf[..20], &buf[FRAME_HDR..]) {
        return None;
    }
    if u32::from_le_bytes(buf[16..20].try_into().unwrap()) != salt {
        return None;
    }
    Some(Frame {
        id: u32::from_le_bytes(buf[0..4].try_into().unwrap()),
        seq: u64::from_le_bytes(buf[4..12].try_into().unwrap()),
        commit_pages: u32::from_le_bytes(buf[12..16].try_into().unwrap()),
    })
}

fn new_salt() -> u32 {
    use std::time::{SystemTime, UNIX_EPOCH};
    let t = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(1);
    crc32fast::hash(&(t ^ (std::process::id() as u64) << 32).to_le_bytes()) | 1
}

fn write_wal_header(f: &File, salt: u32) -> Result<()> {
    let mut h = [0u8; WAL_HDR as usize];
    h[0..8].copy_from_slice(WAL_MAGIC);
    h[8..12].copy_from_slice(&salt.to_le_bytes());
    let c = crc32fast::hash(&h[..12]);
    h[12..16].copy_from_slice(&c.to_le_bytes());
    f.write_all_at(&h, 0)?;
    Ok(())
}

impl Pager {
    pub fn open(path: &Path, opts: Options) -> Result<Arc<Pager>> {
        let file = OpenOptions::new().read(true).write(true).create(true).truncate(false).open(path)?;
        match file.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => return Err(Error::Txn(format!("database '{}' is locked by another process", path.display()))),
            Err(std::fs::TryLockError::Error(e)) => return Err(e.into()),
        }
        let wp = wal_path(path);
        let wal_file = OpenOptions::new().read(true).write(true).create(true).truncate(false).open(&wp)?;
        let len = file.metadata()?.len();
        if len == 0 {
            // New database: header page plus an empty catalog tree.
            let hdr = DbHeader { db_pages: 2, freelist_head: 0, freelist_len: 0, catalog_root: 1 };
            let mut p0 = hdr.to_page();
            p0.seal();
            let mut p1 = btree::new_leaf();
            p1.seal();
            file.write_all_at(&p0.0[..], 0)?;
            file.write_all_at(&p1.0[..], PAGE_SIZE as u64)?;
            file.sync_all()?;
            wal_file.set_len(0)?;
        } else if len % PAGE_SIZE as u64 != 0 && len < 2 * PAGE_SIZE as u64 {
            return Err(Error::corrupt("database file is truncated"));
        }
        let pager_hdr = DbHeader { db_pages: 0, freelist_head: 0, freelist_len: 0, catalog_root: 0 };
        let pager = Arc::new(Pager {
            path: path.to_path_buf(),
            file,
            wal_file,
            wal: Mutex::new(WalMeta { salt: 0, frames: 0 }),
            state: RwLock::new(State { index: HashMap::new(), seq: 0, epoch: 0, header: pager_hdr }),
            readers: Mutex::new(BTreeMap::new()),
            pool: Pool::new(opts.pool_pages),
            gate: (Mutex::new(false), Condvar::new()),
            opts,
            poisoned: AtomicBool::new(false),
            stats: PagerStats::default(),
            crash_after_bytes: AtomicU64::new(u64::MAX),
            fail_next_checkpoint: AtomicBool::new(false),
        });
        pager.recover()?;
        // After recovery the main file is authoritative (the WAL has been checkpointed).
        let mut buf = vec![0u8; PAGE_SIZE];
        pager.file.read_exact_at(&mut buf, 0).map_err(|_| Error::corrupt("cannot read database header"))?;
        let p0 = Page::from_slice(&buf);
        let h = DbHeader::from_page(&p0)?;
        p0.verify(0, "main file")?;
        pager.state.write().unwrap().header = h;
        Ok(pager)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Scan the WAL, load committed frames into the index, truncate any torn tail and checkpoint.
    fn recover(&self) -> Result<()> {
        let wlen = self.wal_file.metadata()?.len();
        let mut meta = self.wal.lock().unwrap();
        let mut hdr = [0u8; WAL_HDR as usize];
        let valid_hdr = wlen >= WAL_HDR && self.wal_file.read_exact_at(&mut hdr, 0).is_ok() && &hdr[..8] == WAL_MAGIC && u32::from_le_bytes(hdr[12..16].try_into().unwrap()) == crc32fast::hash(&hdr[..12]);
        if !valid_hdr {
            if wlen > WAL_HDR + FRAME_SIZE {
                return Err(Error::corrupt("write-ahead log header is damaged but the log is not empty"));
            }
            // Empty or never-initialised log (crash during creation or reset).
            self.wal_file.set_len(0)?;
            let salt = new_salt();
            write_wal_header(&self.wal_file, salt)?;
            if self.opts.sync {
                self.wal_file.sync_all()?;
            }
            meta.salt = salt;
            meta.frames = 0;
            return Ok(());
        }
        let salt = u32::from_le_bytes(hdr[8..12].try_into().unwrap());
        let nframes = (wlen - WAL_HDR) / FRAME_SIZE;
        let mut buf = vec![0u8; FRAME_SIZE as usize];
        let mut pending: Vec<(PageId, u64, u32)> = Vec::new();
        let mut index: HashMap<PageId, Vec<(u64, u32)>> = HashMap::new();
        let mut committed_frames = 0u32;
        let mut last_seq = 0u64;
        let mut last_pages = 0u32;
        let mut bad_at: Option<u64> = None;
        for n in 0..nframes {
            let off = WAL_HDR + n * FRAME_SIZE;
            if self.wal_file.read_exact_at(&mut buf, off).is_err() {
                bad_at.get_or_insert(n);
                break;
            }
            match decode_frame(&buf, salt) {
                Some(f) if bad_at.is_none() => {
                    pending.push((f.id, f.seq, n as u32));
                    if f.commit_pages != 0 {
                        for (id, seq, fno) in pending.drain(..) {
                            index.entry(id).or_default().push((seq, fno));
                        }
                        committed_frames = n as u32 + 1;
                        last_seq = f.seq;
                        last_pages = f.commit_pages;
                    }
                }
                Some(f) => {
                    // A valid frame after a damaged one. Only one batch can be unacknowledged: the
                    // one right after the last commit marker, whose pages may reach the disk in any
                    // order, so damage followed by valid frames of that same batch is a torn tail.
                    // A frame of a later batch proves the damaged batch was acknowledged (the next
                    // commit only starts after the previous fsync): that is corruption.
                    if f.seq > last_seq + 1 {
                        return Err(Error::corrupt(format!("write-ahead log frame {} is damaged but later commits exist", bad_at.unwrap())));
                    }
                }
                None => {
                    bad_at.get_or_insert(n);
                }
            }
        }
        // Drop everything after the last commit marker.
        self.wal_file.set_len(WAL_HDR + committed_frames as u64 * FRAME_SIZE)?;
        meta.salt = salt;
        meta.frames = committed_frames;
        self.stats.recovered_frames.store(committed_frames as u64, Ordering::Relaxed);
        {
            let mut st = self.state.write().unwrap();
            st.index = index;
            st.seq = last_seq;
            if committed_frames > 0 {
                st.header.db_pages = last_pages;
            }
        }
        drop(meta);
        if committed_frames > 0 {
            self.checkpoint_locked()?;
        }
        Ok(())
    }

    // ------------------------------------------------------------- reading

    fn load(&self, id: PageId, seq: u64) -> Result<Arc<Page>> {
        let loc = {
            let st = self.state.read().unwrap();
            st.index.get(&id).and_then(|v| {
                let i = v.partition_point(|e| e.0 <= seq);
                if i == 0 { None } else { Some(v[i - 1].1) }
            })
        };
        let key = match loc {
            Some(f) => (1u64 << 40) | f as u64,
            None => id as u64,
        };
        if let Some(p) = self.pool.get(key) {
            self.stats.pool_hits.fetch_add(1, Ordering::Relaxed);
            return Ok(p);
        }
        self.stats.pool_misses.fetch_add(1, Ordering::Relaxed);
        let page = match loc {
            Some(f) => {
                let mut buf = vec![0u8; FRAME_SIZE as usize];
                self.wal_file.read_exact_at(&mut buf, WAL_HDR + f as u64 * FRAME_SIZE).map_err(|e| Error::corrupt(format!("cannot read WAL frame {f}: {e}")))?;
                let p = Page::from_slice(&buf[FRAME_HDR..]);
                if frame_crc(&buf[..20], &buf[FRAME_HDR..]) != u32::from_le_bytes(buf[20..24].try_into().unwrap()) || !p.checksum_ok() {
                    return Err(Error::corrupt(format!("checksum mismatch on page {id} (WAL frame {f})")));
                }
                p
            }
            None => {
                let mut buf = vec![0u8; PAGE_SIZE];
                self.file.read_exact_at(&mut buf, id as u64 * PAGE_SIZE as u64).map_err(|_| Error::corrupt(format!("page {id} is beyond the end of the database file")))?;
                let p = Page::from_slice(&buf);
                p.verify(id, "main file")?;
                p
            }
        };
        let page = Arc::new(page);
        self.pool.put(key, page.clone());
        Ok(page)
    }

    pub fn snapshot(self: &Arc<Pager>) -> Snapshot {
        let st = self.state.read().unwrap();
        let seq = st.seq;
        *self.readers.lock().unwrap().entry(seq).or_insert(0) += 1;
        Snapshot { pager: self.clone(), seq, epoch: st.epoch, header: st.header, registered: true }
    }

    /// Snapshot that does not hold back checkpoints (used by the writer, which owns the gate).
    fn writer_snapshot(self: &Arc<Pager>) -> Snapshot {
        let st = self.state.read().unwrap();
        Snapshot { pager: self.clone(), seq: st.seq, epoch: st.epoch, header: st.header, registered: false }
    }

    pub fn active_readers(&self) -> usize {
        self.readers.lock().unwrap().values().sum()
    }

    pub fn wal_frames(&self) -> u32 {
        self.wal.lock().unwrap().frames
    }

    pub fn commit_seq(&self) -> u64 {
        self.state.read().unwrap().seq
    }

    pub fn header(&self) -> DbHeader {
        self.state.read().unwrap().header
    }

    // ------------------------------------------------------------- writing

    pub fn begin_write(self: &Arc<Pager>) -> Result<WriteTx> {
        self.begin_write_timeout(None)
    }

    /// Like [`Pager::begin_write`] but gives up with a transaction error after `wait` when the
    /// single writer gate is still held by another transaction.
    pub fn begin_write_timeout(self: &Arc<Pager>, wait: Option<std::time::Duration>) -> Result<WriteTx> {
        if self.poisoned.load(Ordering::SeqCst) {
            return Err(Error::Io(std::io::Error::other("pager is poisoned by an earlier failed write; reopen the database")));
        }
        let deadline = wait.map(|w| std::time::Instant::now() + w);
        let mut g = self.gate.0.lock().unwrap();
        while *g {
            match deadline {
                None => g = self.gate.1.wait(g).unwrap(),
                Some(d) => {
                    let now = std::time::Instant::now();
                    if now >= d {
                        return Err(Error::Txn("timed out waiting for the writer lock held by another transaction".into()));
                    }
                    g = self.gate.1.wait_timeout(g, d - now).unwrap().0;
                }
            }
        }
        *g = true;
        drop(g);
        let snap = self.writer_snapshot();
        let header = snap.header;
        Ok(WriteTx { snap, pager: self.clone(), inner: Mutex::new(TxInner { pages: HashMap::new(), header, undo: Vec::new(), undo_seen: std::collections::HashSet::new(), sp_gen: 0, sp_active: false }), released: AtomicBool::new(false) })
    }

    fn release_gate(&self) {
        *self.gate.0.lock().unwrap() = false;
        self.gate.1.notify_one();
    }

    fn append_commit(&self, pages: Vec<(PageId, Page)>, header: DbHeader) -> Result<()> {
        let mut meta = self.wal.lock().unwrap();
        let seq = self.state.read().unwrap().seq + 1;
        let first = meta.frames;
        let mut buf = Vec::with_capacity(pages.len() * FRAME_SIZE as usize);
        let n = pages.len();
        for (i, (id, p)) in pages.iter().enumerate() {
            encode_frame(&mut buf, *id, seq, if i + 1 == n { header.db_pages } else { 0 }, meta.salt, p);
        }
        let off = WAL_HDR + first as u64 * FRAME_SIZE;
        let limit = self.crash_after_bytes.swap(u64::MAX, Ordering::SeqCst);
        let res = if limit != u64::MAX {
            let cut = (limit as usize).min(buf.len());
            let r = self.wal_file.write_all_at(&buf[..cut], off);
            let _ = self.wal_file.sync_all();
            // Simulated crash: stop without cleaning up, like a killed process.
            let _ = r;
            std::process::abort();
        } else {
            self.wal_file.write_all_at(&buf, off).and_then(|_| if self.opts.sync { self.wal_file.sync_data() } else { Ok(()) })
        };
        if let Err(e) = res {
            if self.wal_file.set_len(off).is_err() {
                self.poisoned.store(true, Ordering::SeqCst);
            }
            return Err(e.into());
        }
        meta.frames = first + n as u32;
        let mut st = self.state.write().unwrap();
        for (i, (id, p)) in pages.into_iter().enumerate() {
            let fno = first + i as u32;
            st.index.entry(id).or_default().push((seq, fno));
            self.pool.put((1u64 << 40) | fno as u64, Arc::new(p));
        }
        st.seq = seq;
        st.header = header;
        self.stats.commits.fetch_add(1, Ordering::Relaxed);
        self.stats.frames_written.fetch_add(n as u64, Ordering::Relaxed);
        Ok(())
    }

    /// Copy the latest version of every logged page into the main file and reset the log.
    /// Does nothing when a reader is active.
    fn checkpoint_locked(&self) -> Result<bool> {
        let mut st = self.state.write().unwrap();
        if !self.readers.lock().unwrap().is_empty() {
            return Ok(false);
        }
        let mut meta = self.wal.lock().unwrap();
        if meta.frames == 0 {
            return Ok(true);
        }
        if self.fail_next_checkpoint.swap(false, Ordering::SeqCst) {
            return Err(Error::Io(std::io::Error::other("injected checkpoint failure")));
        }
        let mut ids: Vec<(PageId, u32)> = st.index.iter().map(|(id, v)| (*id, v.last().unwrap().1)).collect();
        ids.sort_unstable();
        let mut buf = vec![0u8; FRAME_SIZE as usize];
        for (id, fno) in ids {
            self.wal_file.read_exact_at(&mut buf, WAL_HDR + fno as u64 * FRAME_SIZE)?;
            if !Page::from_slice(&buf[FRAME_HDR..]).checksum_ok() {
                return Err(Error::corrupt(format!("checksum mismatch on page {id} during checkpoint")));
            }
            self.file.write_all_at(&buf[FRAME_HDR..], id as u64 * PAGE_SIZE as u64)?;
        }
        self.file.set_len(st.header.db_pages as u64 * PAGE_SIZE as u64)?;
        if self.opts.sync {
            self.file.sync_all()?;
        }
        // Reset the log with a fresh salt so stale frames can never be replayed.
        self.wal_file.set_len(0)?;
        let salt = new_salt();
        write_wal_header(&self.wal_file, salt)?;
        if self.opts.sync {
            self.wal_file.sync_all()?;
        }
        meta.salt = salt;
        meta.frames = 0;
        st.index.clear();
        st.seq = 0;
        st.epoch += 1;
        self.pool.clear();
        self.stats.checkpoints.fetch_add(1, Ordering::Relaxed);
        Ok(true)
    }

    /// Public checkpoint; takes the writer gate so it cannot race a writer.
    pub fn checkpoint(self: &Arc<Pager>) -> Result<bool> {
        let tx = self.begin_write()?;
        let r = self.checkpoint_locked();
        drop(tx);
        r
    }

    /// Arrange for the next commit to write only `bytes` bytes of its WAL batch and then abort the process.
    /// Make the next checkpoint fail with an I/O error (tests).
    pub fn inject_checkpoint_failure(&self) {
        self.fail_next_checkpoint.store(true, Ordering::SeqCst);
    }

    pub fn inject_crash_after_wal_bytes(&self, bytes: u64) {
        self.crash_after_bytes.store(bytes, Ordering::SeqCst);
    }

    pub fn pool_stats(&self) -> (u64, u64) {
        (self.stats.pool_hits.load(Ordering::Relaxed), self.stats.pool_misses.load(Ordering::Relaxed))
    }

    /// Raw verification of every page in the main file and every committed WAL frame.
    pub fn verify_checksums(self: &Arc<Pager>) -> Result<u64> {
        let snap = self.snapshot();
        let mut n = 0;
        for id in 0..snap.header.db_pages {
            snap.read_page(id)?;
            n += 1;
        }
        Ok(n)
    }
}

impl Drop for Pager {
    fn drop(&mut self) {
        if !self.poisoned.load(Ordering::SeqCst) && self.readers.lock().map(|r| r.is_empty()).unwrap_or(false) {
            let _ = self.checkpoint_locked();
        }
        let _ = self.file.unlock();
    }
}

// ------------------------------------------------------------------ views

pub trait PageRead: Send + Sync {
    fn read_page(&self, id: PageId) -> Result<Arc<Page>>;
    fn page_count(&self) -> u32;
}

pub struct Snapshot {
    pager: Arc<Pager>,
    seq: u64,
    epoch: u64,
    pub header: DbHeader,
    registered: bool,
}

impl Snapshot {
    /// Identifies the committed state this snapshot sees, unique for the life of the process.
    /// The commit sequence number alone is not enough: a checkpoint restarts it at zero.
    pub fn version(&self) -> (u64, u64) {
        (self.epoch, self.seq)
    }

    pub fn seq(&self) -> u64 {
        self.seq
    }
    pub fn pager(&self) -> &Arc<Pager> {
        &self.pager
    }
}

impl PageRead for Snapshot {
    fn read_page(&self, id: PageId) -> Result<Arc<Page>> {
        if id >= self.header.db_pages {
            return Err(Error::corrupt(format!("page id {id} out of range ({} pages)", self.header.db_pages)));
        }
        self.pager.load(id, self.seq)
    }
    fn page_count(&self) -> u32 {
        self.header.db_pages
    }
}

impl Drop for Snapshot {
    fn drop(&mut self) {
        if !self.registered {
            return;
        }
        let mut r = self.pager.readers.lock().unwrap();
        if let Some(c) = r.get_mut(&self.seq) {
            *c -= 1;
            if *c == 0 {
                r.remove(&self.seq);
            }
        }
    }
}

struct TxInner {
    pages: HashMap<PageId, Arc<Page>>,
    header: DbHeader,
    /// Undo log of the active savepoint: the first image of each page changed since it was
    /// taken (`None` when the page was not yet part of the transaction).
    undo: Vec<(PageId, Option<Arc<Page>>)>,
    undo_seen: std::collections::HashSet<PageId>,
    sp_gen: u64,
    sp_active: bool,
}

/// The single write transaction. Pages are buffered privately until `commit`.
pub struct WriteTx {
    snap: Snapshot,
    pager: Arc<Pager>,
    inner: Mutex<TxInner>,
    released: AtomicBool,
}

/// Opaque statement-level savepoint.
pub struct Savepoint {
    id: u64,
    header: DbHeader,
}

impl WriteTx {
    pub fn header(&self) -> DbHeader {
        self.inner.lock().unwrap().header
    }
    pub fn set_catalog_root(&self, root: PageId) {
        self.inner.lock().unwrap().header.catalog_root = root;
    }
    pub fn pager(&self) -> &Arc<Pager> {
        &self.pager
    }
    pub fn snapshot_seq(&self) -> u64 {
        self.snap.seq
    }
    /// See [`Snapshot::version`].
    pub fn snapshot_version(&self) -> (u64, u64) {
        self.snap.version()
    }
    pub fn dirty_pages(&self) -> usize {
        self.inner.lock().unwrap().pages.len()
    }

    pub fn write_page(&self, id: PageId, page: Page) -> Result<()> {
        let mut g = self.inner.lock().unwrap();
        if g.pages.len() >= self.pager.opts.max_dirty_pages && !g.pages.contains_key(&id) {
            return Err(Error::Resource(format!("transaction modifies more than {} pages; commit in smaller batches", self.pager.opts.max_dirty_pages)));
        }
        if g.sp_active && g.undo_seen.insert(id) {
            let old = g.pages.get(&id).cloned();
            g.undo.push((id, old));
        }
        g.pages.insert(id, Arc::new(page));
        Ok(())
    }

    pub fn alloc_page(&self, kind: u8) -> Result<PageId> {
        let (id, from_free) = {
            let mut g = self.inner.lock().unwrap();
            if g.header.freelist_head != 0 {
                let id = g.header.freelist_head;
                drop(g);
                let p = self.read_page(id)?;
                if p.kind() != T_FREE {
                    return Err(Error::corrupt(format!("free list page {id} has type {}", p.kind())));
                }
                let mut g = self.inner.lock().unwrap();
                g.header.freelist_head = p.u32_at(8);
                g.header.freelist_len -= 1;
                (id, true)
            } else {
                let id = g.header.db_pages;
                g.header.db_pages += 1;
                (id, false)
            }
        };
        let _ = from_free;
        let mut p = Page::zeroed();
        p.set_kind(kind);
        self.write_page(id, p)?;
        Ok(id)
    }

    pub fn free_page(&self, id: PageId) -> Result<()> {
        let head = self.inner.lock().unwrap().header.freelist_head;
        let mut p = Page::zeroed();
        p.set_kind(T_FREE);
        p.set_u32(8, head);
        self.write_page(id, p)?;
        let mut g = self.inner.lock().unwrap();
        g.header.freelist_head = id;
        g.header.freelist_len += 1;
        Ok(())
    }

    /// Start tracking changes so they can be undone with [`WriteTx::rollback_to`]. Costs
    /// O(1) now and one saved page reference per page changed afterwards (not a copy of the
    /// transaction). Only one savepoint is active at a time: taking a new one, or calling
    /// [`WriteTx::release_savepoint`], invalidates the previous one.
    pub fn savepoint(&self) -> Savepoint {
        let mut g = self.inner.lock().unwrap();
        g.undo.clear();
        g.undo_seen.clear();
        g.sp_gen += 1;
        g.sp_active = true;
        Savepoint { id: g.sp_gen, header: g.header }
    }

    /// Number of page images the active savepoint has saved so far (diagnostics and tests).
    pub fn savepoint_saved_pages(&self) -> usize {
        self.inner.lock().unwrap().undo.len()
    }

    /// Undo everything since `sp`. Returns false (and changes nothing) when `sp` is no longer the active savepoint.
    pub fn rollback_to(&self, sp: Savepoint) -> bool {
        let mut g = self.inner.lock().unwrap();
        if !g.sp_active || g.sp_gen != sp.id {
            return false;
        }
        while let Some((id, old)) = g.undo.pop() {
            match old {
                Some(p) => {
                    g.pages.insert(id, p);
                }
                None => {
                    g.pages.remove(&id);
                }
            }
        }
        g.undo_seen.clear();
        g.header = sp.header;
        g.sp_active = false;
        true
    }

    /// Stop tracking: the changes since `sp` are kept.
    pub fn release_savepoint(&self, sp: Savepoint) {
        let mut g = self.inner.lock().unwrap();
        if g.sp_active && g.sp_gen == sp.id {
            g.undo.clear();
            g.undo_seen.clear();
            g.sp_active = false;
        }
    }

    /// Make all changes durable and visible to new snapshots.
    pub fn commit(self) -> Result<()> {
        let (mut pages, header) = {
            let g = self.inner.lock().unwrap();
            (g.pages.iter().map(|(k, v)| (*k, (**v).clone())).collect::<Vec<_>>(), g.header)
        };
        if pages.is_empty() {
            return Ok(());
        }
        let mut hp = header.to_page();
        hp.seal();
        pages.retain(|(id, _)| *id != 0);
        pages.sort_unstable_by_key(|(id, _)| *id);
        pages.push((0, hp));
        for (_, p) in pages.iter_mut() {
            p.seal();
        }
        // Page 0 goes last so the commit marker frame is the header.
        self.pager.append_commit(pages, header)?;
        self.released.store(true, Ordering::SeqCst);
        let pager = self.pager.clone();
        let need_ckpt = pager.wal_frames() >= pager.opts.checkpoint_frames;
        // Release our own snapshot and the gate, then checkpoint if worthwhile.
        drop(self);
        if need_ckpt {
            // The commit is already durable in the log. A failing automatic checkpoint is
            // maintenance that the next commit retries; reporting it as a failed COMMIT would
            // invite the caller to repeat a transaction that did commit.
            let failed = match pager.begin_write() {
                Ok(tx) => {
                    let r = pager.checkpoint_locked();
                    drop(tx);
                    r.is_err()
                }
                Err(_) => true,
            };
            if failed {
                pager.stats.checkpoint_failures.fetch_add(1, Ordering::Relaxed);
            }
        }
        Ok(())
    }
}

impl PageRead for WriteTx {
    fn read_page(&self, id: PageId) -> Result<Arc<Page>> {
        {
            let g = self.inner.lock().unwrap();
            if let Some(p) = g.pages.get(&id) {
                return Ok(p.clone());
            }
            if id >= g.header.db_pages {
                return Err(Error::corrupt(format!("page id {id} out of range ({} pages)", g.header.db_pages)));
            }
        }
        self.pager.load(id, self.snap.seq)
    }
    fn page_count(&self) -> u32 {
        self.inner.lock().unwrap().header.db_pages
    }
}

impl Drop for WriteTx {
    fn drop(&mut self) {
        self.pager.release_gate();
    }
}
