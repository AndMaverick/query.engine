//! Embedded database API: [`Database`], [`Connection`], prepared statements, DML and DDL
//! execution and transaction control.
//!
//! Concurrency model: any number of connections may read concurrently, each statement (or
//! each explicit transaction) seeing one consistent snapshot. Writers are serialised by a
//! single writer gate in the pager. An explicit transaction starts as a read snapshot and
//! becomes the writer on its first modifying statement; it fails with a transaction error if
//! another writer committed since its snapshot was taken.

use crate::batch::Batch;
use crate::error::{Error, Result};
use crate::exec::memory::{MemTracker, SpillDir};
use crate::exec::{self, BoxOp, ExecCtx};
use crate::plan::binder::Binder;
use crate::plan::eval::eval;
use crate::plan::explain::{OpProfile, explain, node_count};
use crate::plan::logical::{LogicalPlan, schema_names};
use crate::plan::optimizer::{OptimizerConfig, RuleLog};
use crate::plan::physical::PhysicalPlan;
use crate::plan::planner::{JoinAlgo, Planner, PlannerConfig, plan_query};
use crate::sql::ast::{self, Statement};
use crate::sql::parser::{parse_script, parse_statement};
use crate::storage::btree::{self};
use crate::storage::catalog::*;
use crate::storage::page::{PageId, T_FREE};
use crate::storage::pager::{Options, PageRead, Pager, Snapshot, WriteTx};
use crate::storage::table;
use crate::value::*;
use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

// ------------------------------------------------------------------------- configuration

/// Per connection tunables, changed with `SET name = value`.
#[derive(Clone, Debug)]
pub struct Settings {
    /// Per query memory budget in bytes. Buffering operators spill to disk beyond it.
    pub memory_limit: usize,
    pub join_algo: JoinAlgo,
    pub use_indexes: bool,
    pub join_reorder: bool,
    pub optimizer: bool,
    pub batch_size: usize,
    /// Statement timeout in milliseconds, 0 for none.
    pub timeout_ms: u64,
}

impl Default for Settings {
    fn default() -> Self {
        Settings { memory_limit: 256 << 20, join_algo: JoinAlgo::Auto, use_indexes: true, join_reorder: true, optimizer: true, batch_size: crate::batch::DEFAULT_BATCH, timeout_ms: 0 }
    }
}

impl Settings {
    pub fn planner_config(&self) -> PlannerConfig {
        PlannerConfig { optimizer: OptimizerConfig { enabled: self.optimizer }, join_algo: self.join_algo, use_indexes: self.use_indexes, join_reorder: self.join_reorder, memory_limit: self.memory_limit }
    }

    pub fn set(&mut self, name: &str, value: &str) -> Result<()> {
        let flag = |v: &str| -> Result<bool> {
            match v.to_ascii_lowercase().as_str() {
                "on" | "true" | "1" | "yes" => Ok(true),
                "off" | "false" | "0" | "no" => Ok(false),
                _ => Err(Error::semantic(format!("'{v}' is not a boolean setting value (use on or off)"))),
            }
        };
        match name.to_ascii_lowercase().as_str() {
            "memory_limit" => self.memory_limit = parse_size(value)?,
            "join_algo" => {
                self.join_algo = match value.to_ascii_lowercase().as_str() {
                    "auto" => JoinAlgo::Auto,
                    "hash" => JoinAlgo::Hash,
                    "nested_loop" | "nestedloop" | "nl" => JoinAlgo::NestedLoop,
                    "merge" => JoinAlgo::Merge,
                    _ => return Err(Error::semantic("join_algo must be auto, hash, merge or nested_loop")),
                }
            }
            "use_indexes" => self.use_indexes = flag(value)?,
            "join_reorder" => self.join_reorder = flag(value)?,
            "optimizer" => self.optimizer = flag(value)?,
            "batch_size" => {
                let n = parse_size(value)?;
                if !(1..=65536).contains(&n) {
                    return Err(Error::semantic("batch_size must be between 1 and 65536"));
                }
                self.batch_size = n;
            }
            "statement_timeout" | "timeout_ms" => self.timeout_ms = parse_size(value)? as u64,
            other => return Err(Error::semantic(format!("unknown setting '{other}'"))),
        }
        Ok(())
    }

    pub fn list(&self) -> Vec<(String, String)> {
        vec![
            ("memory_limit".into(), self.memory_limit.to_string()),
            ("join_algo".into(), format!("{:?}", self.join_algo).to_ascii_lowercase()),
            ("use_indexes".into(), self.use_indexes.to_string()),
            ("join_reorder".into(), self.join_reorder.to_string()),
            ("optimizer".into(), self.optimizer.to_string()),
            ("batch_size".into(), self.batch_size.to_string()),
            ("statement_timeout".into(), self.timeout_ms.to_string()),
        ]
    }
}

/// Parse `1048576`, `64kb`, `256mb` or `1gb`.
pub fn parse_size(s: &str) -> Result<usize> {
    let t = s.trim().to_ascii_lowercase();
    let (num, mul) = if let Some(n) = t.strip_suffix("gb") {
        (n, 1usize << 30)
    } else if let Some(n) = t.strip_suffix("mb") {
        (n, 1 << 20)
    } else if let Some(n) = t.strip_suffix("kb") {
        (n, 1 << 10)
    } else {
        (t.as_str(), 1)
    };
    num.trim().parse::<usize>().ok().and_then(|n| n.checked_mul(mul)).ok_or_else(|| Error::semantic(format!("'{s}' is not a valid size")))
}

#[derive(Clone, Debug)]
pub struct Config {
    /// fsync on commit and checkpoint. Disable only for tests and benchmarks of CPU cost.
    pub sync: bool,
    pub pool_pages: usize,
    pub checkpoint_frames: u32,
    pub max_dirty_pages: usize,
    /// Directory for spill files.
    pub temp_dir: PathBuf,
    pub settings: Settings,
}

impl Default for Config {
    fn default() -> Self {
        let o = Options::default();
        Config { sync: o.sync, pool_pages: o.pool_pages, checkpoint_frames: o.checkpoint_frames, max_dirty_pages: o.max_dirty_pages, temp_dir: std::env::temp_dir(), settings: Settings::default() }
    }
}

// ------------------------------------------------------------------------------ database

/// (checkpoint epoch, commit sequence) of the state a cached catalog was loaded from.
type CatalogKey = (u64, u64);

pub struct Database {
    pager: Arc<Pager>,
    cfg: Config,
    cat_cache: Mutex<Option<(CatalogKey, Arc<Catalog>)>>,
    remove_on_drop: Vec<PathBuf>,
    pub queries: AtomicU64,
}

impl Database {
    /// Open or create a database file. The path `:memory:` creates a private temporary database.
    pub fn open(path: impl AsRef<Path>, cfg: Config) -> Result<Arc<Database>> {
        static N: AtomicU64 = AtomicU64::new(0);
        let p = path.as_ref();
        let mut remove = Vec::new();
        let real: PathBuf = if p.as_os_str() == ":memory:" {
            let f = cfg.temp_dir.join(format!("qe-mem-{}-{}.qdb", std::process::id(), N.fetch_add(1, Ordering::SeqCst)));
            remove.push(f.clone());
            remove.push(PathBuf::from(format!("{}-wal", f.display())));
            f
        } else {
            p.to_path_buf()
        };
        cleanup_stale_spill(&cfg.temp_dir);
        let opts = Options { sync: cfg.sync && remove.is_empty(), checkpoint_frames: cfg.checkpoint_frames, pool_pages: cfg.pool_pages, max_dirty_pages: cfg.max_dirty_pages };
        let pager = Pager::open(&real, opts)?;
        Ok(Arc::new(Database { pager, cfg, cat_cache: Mutex::new(None), remove_on_drop: remove, queries: AtomicU64::new(0) }))
    }

    pub fn connect(self: &Arc<Self>) -> Connection {
        Connection { db: self.clone(), txn: Txn::Auto, settings: self.cfg.settings.clone(), memory_ceiling: None }
    }

    pub fn pager(&self) -> &Arc<Pager> {
        &self.pager
    }

    pub fn config(&self) -> &Config {
        &self.cfg
    }

    pub fn checkpoint(&self) -> Result<bool> {
        self.pager.checkpoint()
    }

    fn catalog_at(&self, version: (u64, u64), view: &dyn PageRead, root: PageId) -> Result<Arc<Catalog>> {
        {
            let g = self.cat_cache.lock().unwrap();
            if let Some((s, c)) = g.as_ref()
                && *s == version {
                    return Ok(c.clone());
                }
        }
        let c = Arc::new(Catalog::load(view, root)?);
        *self.cat_cache.lock().unwrap() = Some((version, c.clone()));
        Ok(c)
    }

    /// Full structural verification of the committed state. Returns a list of problems; empty means healthy.
    pub fn integrity_check(&self) -> Result<Vec<String>> {
        let snap = self.pager.snapshot();
        let mut problems = Vec::new();
        if let Err(e) = self.pager.verify_checksums() {
            problems.push(format!("checksum verification failed: {e}"));
            return Ok(problems);
        }
        let mut owned: HashSet<PageId> = HashSet::new();
        owned.insert(0);
        // Free list.
        let mut id = snap.header.freelist_head;
        let mut n = 0u32;
        while id != 0 && n <= snap.header.db_pages {
            if !owned.insert(id) {
                problems.push(format!("free list visits page {id} twice"));
                break;
            }
            match snap.read_page(id) {
                Ok(p) => {
                    if p.kind() != T_FREE {
                        problems.push(format!("free list page {id} has the wrong type"));
                        break;
                    }
                    id = p.u32_at(8);
                }
                Err(e) => {
                    problems.push(format!("free list unreadable at page {id}: {e}"));
                    break;
                }
            }
            n += 1;
        }
        if n != snap.header.freelist_len {
            problems.push(format!("free list holds {n} pages but the header records {}", snap.header.freelist_len));
        }
        let cat = match Catalog::load(&snap, snap.header.catalog_root) {
            Ok(c) => c,
            Err(e) => {
                problems.push(format!("catalog unreadable: {e}"));
                return Ok(problems);
            }
        };
        if let Err(e) = btree::check_tree(&snap, snap.header.catalog_root, &mut owned) {
            problems.push(format!("catalog tree: {e}"));
        }
        for t in cat.tables.values() {
            let rows = match btree::check_tree(&snap, t.root, &mut owned) {
                Ok(i) => i.entries,
                Err(e) => {
                    problems.push(format!("table {}: {e}", t.name));
                    continue;
                }
            };
            if rows != t.row_count {
                problems.push(format!("table {} holds {rows} rows but the catalog records {}", t.name, t.row_count));
            }
            for ix in &t.indexes {
                match btree::check_tree(&snap, ix.root, &mut owned) {
                    Ok(i) if i.entries == rows => {}
                    Ok(i) => problems.push(format!("index {} has {} entries for {rows} rows", ix.name, i.entries)),
                    Err(e) => problems.push(format!("index {}: {e}", ix.name)),
                }
            }
            // Every row must be present in every index.
            if !t.indexes.is_empty() {
                let mut cur = table::TableCursor::open(&snap, t, None, None, None)?;
                while let Some((rid, row)) = cur.next_row()? {
                    for ix in &t.indexes {
                        if btree::get(&snap, ix.root, &table::index_key(ix, &row, rid))?.is_none() {
                            problems.push(format!("index {} is missing the entry for row {rid} of {}", ix.name, t.name));
                            break;
                        }
                    }
                    if problems.len() > 50 {
                        break;
                    }
                }
            }
        }
        if owned.len() as u32 != snap.header.db_pages {
            problems.push(format!("{} of {} pages are not reachable from the catalog or the free list", snap.header.db_pages as usize - owned.len().min(snap.header.db_pages as usize), snap.header.db_pages));
        }
        Ok(problems)
    }
}

impl Drop for Database {
    fn drop(&mut self) {
        for p in &self.remove_on_drop {
            let _ = std::fs::remove_file(p);
        }
    }
}

/// Remove spill directories left behind by processes that no longer exist (for example after kill -9).
fn cleanup_stale_spill(dir: &Path) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        if let Some(rest) = name.strip_prefix("qe-spill-")
            && let Some(pid) = rest.split('-').next().and_then(|p| p.parse::<u32>().ok())
                && pid != std::process::id() && !Path::new(&format!("/proc/{pid}")).exists() && Path::new("/proc/self").exists() {
                    let _ = std::fs::remove_dir_all(e.path());
                }
    }
}

// ----------------------------------------------------------------------------- results

#[derive(Clone, Debug)]
pub struct ColumnInfo {
    pub name: String,
    pub ty: DataType,
}

#[derive(Clone, Debug, Default)]
pub struct QueryStats {
    pub rows: u64,
    pub elapsed: Duration,
    pub peak_memory: usize,
    pub spilled_bytes: u64,
    pub spill_files: u64,
}

enum Src {
    Op(BoxOp),
    Mem(VecDeque<Batch>),
}

pub struct ResultSet {
    pub columns: Vec<ColumnInfo>,
    src: Src,
    ctx: Option<Arc<ExecCtx>>,
    cur: Option<(Batch, usize)>,
    rows: u64,
    started: Instant,
    elapsed: Option<Duration>,
}

impl ResultSet {
    fn from_batches(columns: Vec<ColumnInfo>, batches: Vec<Batch>) -> ResultSet {
        ResultSet { columns, src: Src::Mem(batches.into()), ctx: None, cur: None, rows: 0, started: Instant::now(), elapsed: None }
    }

    /// A result set holding the given rows (used for diagnostics statements).
    pub fn from_rows(columns: Vec<ColumnInfo>, rows: Vec<Row>) -> ResultSet {
        let n = columns.len();
        ResultSet::from_batches(columns, if rows.is_empty() { vec![] } else { vec![Batch::from_rows(rows, n)] })
    }

    pub fn next_batch(&mut self) -> Result<Option<Batch>> {
        let b = match &mut self.src {
            Src::Op(op) => op.next()?,
            Src::Mem(q) => q.pop_front(),
        };
        match &b {
            Some(b) => self.rows += b.len as u64,
            None => {
                if self.elapsed.is_none() {
                    self.elapsed = Some(self.started.elapsed());
                }
            }
        }
        Ok(b)
    }

    pub fn next_row(&mut self) -> Result<Option<Row>> {
        loop {
            if let Some((b, i)) = &mut self.cur
                && *i < b.len {
                    let r = b.row(*i);
                    *i += 1;
                    return Ok(Some(r));
                }
            match self.next_batch()? {
                Some(b) => self.cur = Some((b, 0)),
                None => return Ok(None),
            }
        }
    }

    pub fn collect(mut self) -> Result<Vec<Row>> {
        let mut out = Vec::new();
        while let Some(b) = self.next_batch()? {
            out.extend(b.into_rows());
        }
        Ok(out)
    }

    pub fn stats(&self) -> QueryStats {
        let (peak, spilled, files) = match &self.ctx {
            Some(c) => (c.mem.peak(), c.mem.spilled_bytes.load(Ordering::Relaxed), c.mem.spill_files.load(Ordering::Relaxed)),
            None => (0, 0, 0),
        };
        QueryStats { rows: self.rows, elapsed: self.elapsed.unwrap_or_else(|| self.started.elapsed()), peak_memory: peak, spilled_bytes: spilled, spill_files: files }
    }
}

pub enum Output {
    Rows(ResultSet),
    Affected(u64),
    Done(String),
}

impl Output {
    pub fn rows(self) -> Result<Vec<Row>> {
        match self {
            Output::Rows(r) => r.collect(),
            Output::Affected(_) | Output::Done(_) => Ok(vec![]),
        }
    }
    pub fn affected(&self) -> u64 {
        match self {
            Output::Affected(n) => *n,
            _ => 0,
        }
    }
}

/// A parsed statement that can be executed repeatedly with different parameter values.
#[derive(Clone, Debug)]
pub struct Prepared {
    pub sql: String,
    stmt: Statement,
    pub param_count: usize,
}

// ---------------------------------------------------------------------------- connection

enum Txn {
    Auto,
    Read { snap: Arc<Snapshot>, cat: Arc<Catalog> },
    Write { tx: Arc<WriteTx>, cat: Catalog },
}

pub struct Connection {
    db: Arc<Database>,
    txn: Txn,
    settings: Settings,
    /// Upper bound the `memory_limit` setting can never exceed (set by the server).
    memory_ceiling: Option<usize>,
}

/// Everything statement execution needs apart from the transaction, cloned so that closures
/// running inside a write transaction do not borrow the connection.
#[derive(Clone)]
struct Env {
    db: Arc<Database>,
    settings: Settings,
}

impl Env {
    fn make_ctx(&self, view: Arc<dyn PageRead>, profile: bool) -> Result<Arc<ExecCtx>> {
        let mem = MemTracker::new(self.settings.memory_limit);
        let spill = SpillDir::new(&self.db.cfg.temp_dir, &mem)?;
        let deadline = if self.settings.timeout_ms > 0 { Some(Instant::now() + Duration::from_millis(self.settings.timeout_ms)) } else { None };
        Ok(Arc::new(ExecCtx { view, mem, spill, batch_size: self.settings.batch_size, prof: if profile { Some(Arc::new(Mutex::new(Vec::new()))) } else { None }, deadline }))
    }

    /// Execute a planned source query inside the write transaction and collect its rows.
    fn run_source(&self, tx: &Arc<WriteTx>, lp: LogicalPlan) -> Result<Vec<Row>> {
        let (plan, _) = plan_query(lp, &self.settings.planner_config())?;
        let ctx = self.make_ctx(tx.clone(), false)?;
        let mut op = exec::build(&plan, &ctx)?;
        exec::collect_rows(&mut op)
    }
}

/// What a statement needs from the storage layer.
struct ReadCtx {
    view: Arc<dyn PageRead>,
    cat: Arc<Catalog>,
    materialize: bool,
}

impl Connection {
    pub fn database(&self) -> &Arc<Database> {
        &self.db
    }

    pub fn settings(&self) -> &Settings {
        &self.settings
    }

    pub fn settings_mut(&mut self) -> &mut Settings {
        &mut self.settings
    }

    /// Cap `memory_limit` for the life of this connection: the current value is lowered now and
    /// every later `SET memory_limit` is clamped as part of the statement itself.
    pub fn set_memory_ceiling(&mut self, bytes: usize) {
        self.memory_ceiling = Some(bytes);
        self.settings.memory_limit = self.settings.memory_limit.min(bytes);
    }

    pub fn in_transaction(&self) -> bool {
        !matches!(self.txn, Txn::Auto)
    }

    pub fn prepare(&self, sql: &str) -> Result<Prepared> {
        let (stmt, n) = parse_statement(sql)?;
        Ok(Prepared { sql: sql.to_string(), stmt, param_count: n })
    }

    /// Execute exactly one statement.
    pub fn execute(&mut self, sql: &str) -> Result<Output> {
        self.execute_params(sql, &[])
    }

    pub fn execute_params(&mut self, sql: &str, params: &[Value]) -> Result<Output> {
        let p = self.prepare(sql)?;
        self.run(&p, params)
    }

    /// Execute one prepared statement with parameter values.
    pub fn run(&mut self, p: &Prepared, params: &[Value]) -> Result<Output> {
        if params.len() < p.param_count {
            return Err(Error::semantic(format!("statement needs {} parameters but {} were supplied", p.param_count, params.len())));
        }
        self.db.queries.fetch_add(1, Ordering::Relaxed);
        self.exec_stmt(&p.stmt, if p.param_count > 0 { Some(params) } else { None })
    }

    /// Execute a `;` separated script, returning one output per statement.
    pub fn script(&mut self, sql: &str) -> Result<Vec<Output>> {
        let stmts = parse_script(sql)?;
        let mut out = Vec::new();
        for s in &stmts {
            self.db.queries.fetch_add(1, Ordering::Relaxed);
            out.push(self.exec_stmt(s, None)?);
        }
        Ok(out)
    }

    /// Execute a `;` separated script, handing each statement's output to `f` before the next
    /// statement runs. Stops at the first error from a statement or from `f`.
    pub fn script_with(&mut self, sql: &str, mut f: impl FnMut(Output) -> Result<()>) -> Result<()> {
        let stmts = parse_script(sql)?;
        for s in &stmts {
            self.db.queries.fetch_add(1, Ordering::Relaxed);
            let out = self.exec_stmt(s, None)?;
            f(out)?;
        }
        Ok(())
    }

    /// Execute a statement and collect all of its rows.
    pub fn query(&mut self, sql: &str) -> Result<Vec<Row>> {
        self.execute(sql)?.rows()
    }

    fn exec_stmt(&mut self, stmt: &Statement, params: Option<&[Value]>) -> Result<Output> {
        match stmt {
            Statement::Query(q) => self.select(q, params),
            Statement::Explain { analyze, stmt } => self.explain(*analyze, stmt, params),
            Statement::Insert(i) => self.insert(i, params).map(Output::Affected),
            Statement::Update(u) => self.update(u, params).map(Output::Affected),
            Statement::Delete(d) => self.delete(d, params).map(Output::Affected),
            Statement::CreateTable(c) => self.create_table(c),
            Statement::CreateIndex(c) => self.create_index(c),
            Statement::DropTable { name, if_exists } => self.drop_table(name, *if_exists),
            Statement::DropIndex { name, if_exists } => self.drop_index(name, *if_exists),
            Statement::Begin => {
                if self.in_transaction() {
                    return Err(Error::Txn("a transaction is already active".into()));
                }
                let snap = Arc::new(self.db.pager.snapshot());
                let cat = self.db.catalog_at(snap.version(), &*snap, snap.header.catalog_root)?;
                self.txn = Txn::Read { snap, cat };
                Ok(Output::Done("BEGIN".into()))
            }
            Statement::Commit => self.commit().map(|_| Output::Done("COMMIT".into())),
            Statement::Rollback => {
                if !self.in_transaction() {
                    return Err(Error::Txn("no transaction is active".into()));
                }
                self.txn = Txn::Auto;
                Ok(Output::Done("ROLLBACK".into()))
            }
            Statement::Analyze(t) => self.analyze(t.as_deref()),
            Statement::Set { name, value } => {
                self.settings.set(name, value)?;
                if let Some(c) = self.memory_ceiling {
                    self.settings.memory_limit = self.settings.memory_limit.min(c);
                }
                Ok(Output::Done("SET".into()))
            }
            Statement::ShowTables => self.show_tables(),
            Statement::ShowIndexes => self.show_indexes(),
            Statement::Describe(t) => self.describe(t),
            Statement::Pragma { name, arg } => self.pragma(name, arg.as_deref()),
        }
    }

    fn commit(&mut self) -> Result<()> {
        match std::mem::replace(&mut self.txn, Txn::Auto) {
            Txn::Auto => Err(Error::Txn("no transaction is active".into())),
            Txn::Read { .. } => Ok(()),
            Txn::Write { tx, cat } => match Arc::try_unwrap(tx) {
                Ok(tx) => tx.commit(),
                Err(tx) => {
                    // Keep the transaction so the application can drop the result set and retry.
                    self.txn = Txn::Write { tx, cat };
                    Err(Error::Txn("cannot commit while a result set of the transaction is still open".into()))
                }
            },
        }
    }

    // ------------------------------------------------------------------ storage access

    fn read_ctx(&mut self) -> Result<ReadCtx> {
        match &self.txn {
            Txn::Auto => {
                let snap = Arc::new(self.db.pager.snapshot());
                let cat = self.db.catalog_at(snap.version(), &*snap, snap.header.catalog_root)?;
                Ok(ReadCtx { view: snap, cat, materialize: false })
            }
            Txn::Read { snap, cat } => Ok(ReadCtx { view: snap.clone(), cat: cat.clone(), materialize: false }),
            Txn::Write { tx, cat } => Ok(ReadCtx { view: tx.clone(), cat: Arc::new(cat.clone()), materialize: true }),
        }
    }

    fn env(&self) -> Env {
        Env { db: self.db.clone(), settings: self.settings.clone() }
    }

    fn make_ctx(&self, view: Arc<dyn PageRead>, profile: bool) -> Result<Arc<ExecCtx>> {
        self.env().make_ctx(view, profile)
    }

    fn plan_select(&self, q: &ast::Query, cat: &Catalog, params: Option<&[Value]>) -> Result<(PhysicalPlan, RuleLog)> {
        let mut binder = Binder::new(cat, params);
        let lp = binder.bind_query(q, None)?;
        plan_query(lp, &self.settings.planner_config())
    }

    // ------------------------------------------------------------------------- queries

    fn select(&mut self, q: &ast::Query, params: Option<&[Value]>) -> Result<Output> {
        let rc = self.read_ctx()?;
        let (plan, _) = self.plan_select(q, &rc.cat, params)?;
        let columns: Vec<ColumnInfo> = plan.schema.iter().map(|f| ColumnInfo { name: f.name.clone(), ty: f.ty }).collect();
        let ctx = self.make_ctx(rc.view, false)?;
        let op = exec::build(&plan, &ctx)?;
        let mut rs = ResultSet { columns, src: Src::Op(op), ctx: Some(ctx), cur: None, rows: 0, started: Instant::now(), elapsed: None };
        if rc.materialize {
            let mut batches = Vec::new();
            while let Some(b) = rs.next_batch()? {
                batches.push(b);
            }
            let stats_ctx = rs.ctx.take();
            let started = rs.started;
            let mut m = ResultSet::from_batches(rs.columns, batches);
            m.ctx = stats_ctx;
            m.started = started;
            return Ok(Output::Rows(m));
        }
        Ok(Output::Rows(rs))
    }

    fn explain(&mut self, analyze: bool, stmt: &Statement, params: Option<&[Value]>) -> Result<Output> {
        let rc = self.read_ctx()?;
        let cfg = self.settings.planner_config();
        let mut text = String::new();
        let mut run_plan: Option<PhysicalPlan> = None;
        match stmt {
            Statement::Query(q) => {
                let (plan, log) = self.plan_select(q, &rc.cat, params)?;
                if !log.0.is_empty() {
                    text.push_str(&format!("rules applied: {}\n", log.0.join("; ")));
                }
                run_plan = Some(plan);
            }
            Statement::Insert(i) => {
                let mut b = Binder::new(&rc.cat, params);
                let ip = b.bind_insert(i)?;
                let (plan, _) = plan_query(ip.source, &cfg)?;
                text.push_str(&format!("Insert into {}\n", ip.table.name));
                text.push_str(&explain(&plan, None));
            }
            Statement::Update(u) => {
                let mut b = Binder::new(&rc.cat, params);
                let up = b.bind_update(u)?;
                let (plan, _) = plan_query(up.source, &cfg)?;
                text.push_str(&format!("Update {}\n", up.table.name));
                text.push_str(&explain(&plan, None));
            }
            Statement::Delete(d) => {
                let mut b = Binder::new(&rc.cat, params);
                let dp = b.bind_delete(d)?;
                let (plan, _) = plan_query(dp.source, &cfg)?;
                text.push_str(&format!("Delete from {}\n", dp.table.name));
                text.push_str(&explain(&plan, None));
            }
            _ => return Err(Error::unsupported("EXPLAIN supports SELECT, INSERT, UPDATE and DELETE")),
        }
        if let Some(plan) = run_plan {
            if analyze {
                let ctx = self.make_ctx(rc.view, true)?;
                if let Some(p) = &ctx.prof {
                    p.lock().unwrap().resize(node_count(&plan), OpProfile::default());
                }
                let t = Instant::now();
                let mut op = exec::build(&plan, &ctx)?;
                let mut rows = 0u64;
                while let Some(b) = op.next()? {
                    rows += b.len as u64;
                }
                let el = t.elapsed();
                let prof = ctx.prof.as_ref().unwrap().lock().unwrap().clone();
                text.push_str(&explain(&plan, Some(&prof)));
                text.push_str(&format!("execution: {rows} rows in {:.3} ms, peak query memory {} bytes, spilled {} bytes in {} files\n", el.as_secs_f64() * 1000.0, ctx.mem.peak(), ctx.mem.spilled_bytes.load(Ordering::Relaxed), ctx.mem.spill_files.load(Ordering::Relaxed)));
            } else {
                text.push_str(&explain(&plan, None));
            }
        } else if analyze {
            return Err(Error::unsupported("EXPLAIN ANALYZE supports SELECT only"));
        }
        let rows: Vec<Row> = text.lines().map(|l| vec![Value::text(l)]).collect();
        Ok(Output::Rows(ResultSet::from_rows(vec![ColumnInfo { name: "plan".into(), ty: DataType::Text }], rows)))
    }

    // ---------------------------------------------------------------------------- DML

    fn insert(&mut self, ins: &ast::Insert, params: Option<&[Value]>) -> Result<u64> {
        let tmp = self.env();
        self.with_write(move |tx, cat| {
            let mut binder = Binder::new(cat, params);
            let ip = binder.bind_insert(ins)?;
            let rows = tmp.run_source(tx, ip.source)?;
            let mut def = (**cat.table(&ip.table.name)?).clone();
            let n = rows.len() as u64;
            for r in rows {
                let mut full: Row = def.columns.iter().map(|c| c.default.clone()).collect();
                for (v, &c) in r.into_iter().zip(&ip.columns) {
                    full[c] = v;
                }
                table::coerce_row(&def, &mut full)?;
                table::insert_row(tx, &mut def, full)?;
            }
            save_table(tx, tx.header().catalog_root, &def)?;
            cat.tables.insert(def.name.clone(), Arc::new(def));
            Ok(n)
        })
    }

    fn update(&mut self, u: &ast::Update, params: Option<&[Value]>) -> Result<u64> {
        let tmp = self.env();
        self.with_write(move |tx, cat| {
            let mut binder = Binder::new(cat, params);
            let up = binder.bind_update(u)?;
            let cfg = tmp.settings.planner_config();
            let planner = Planner { cfg: &cfg };
            let assignments: Vec<(usize, crate::plan::expr::Expr)> = up.assignments.into_iter().map(|(c, e)| Ok((c, planner.px(e)?))).collect::<Result<_>>()?;
            let ctx = tmp.make_ctx(tx.clone(), false)?;
            let exprs: Vec<&crate::plan::expr::Expr> = assignments.iter().map(|(_, e)| e).collect();
            exec::run_expr_subqueries(&exprs, &ctx)?;
            let rows = tmp.run_source(tx, up.source)?;
            let mut def = (**cat.table(&up.table.name)?).clone();
            let ncols = def.columns.len();
            let n = rows.len() as u64;
            for mut r in rows {
                let rowid = match r.pop() {
                    Some(Value::Int(i)) => i,
                    _ => return Err(Error::Runtime("update source did not produce a row id".into())),
                };
                let mut new = r.clone();
                for (c, e) in &assignments {
                    new[*c] = eval(e, &r[..ncols])?;
                }
                table::coerce_row(&def, &mut new)?;
                table::update_row(tx, &mut def, rowid, &r, new)?;
            }
            save_table(tx, tx.header().catalog_root, &def)?;
            cat.tables.insert(def.name.clone(), Arc::new(def));
            Ok(n)
        })
    }

    fn delete(&mut self, d: &ast::Delete, params: Option<&[Value]>) -> Result<u64> {
        let tmp = self.env();
        self.with_write(move |tx, cat| {
            let mut binder = Binder::new(cat, params);
            let dp = binder.bind_delete(d)?;
            let rows = tmp.run_source(tx, dp.source)?;
            let mut def = (**cat.table(&dp.table.name)?).clone();
            let n = rows.len() as u64;
            for mut r in rows {
                let rowid = match r.pop() {
                    Some(Value::Int(i)) => i,
                    _ => return Err(Error::Runtime("delete source did not produce a row id".into())),
                };
                table::delete_row(tx, &mut def, rowid, &r)?;
            }
            save_table(tx, tx.header().catalog_root, &def)?;
            cat.tables.insert(def.name.clone(), Arc::new(def));
            Ok(n)
        })
    }

    /// Run `f` inside a write transaction: the explicit one, or a fresh one that commits on
    /// success. The closure gets the shared transaction handle so that source queries can read
    /// their own transaction's writes. Inside an explicit transaction a failing statement is
    /// rolled back to its savepoint and leaves the transaction usable.
    fn with_write<R>(&mut self, f: impl FnOnce(&Arc<WriteTx>, &mut Catalog) -> Result<R>) -> Result<R> {
        let wait = if self.settings.timeout_ms > 0 { Some(Duration::from_millis(self.settings.timeout_ms)) } else { None };
        if let Txn::Read { snap, cat } = &self.txn {
            let tx = self.db.pager.begin_write_timeout(wait)?;
            if tx.snapshot_version() != snap.version() {
                return Err(Error::Txn("another writer committed since this transaction began; roll back and retry".into()));
            }
            let cat = (**cat).clone();
            self.txn = Txn::Write { tx: Arc::new(tx), cat };
        }
        match &mut self.txn {
            Txn::Write { tx, cat } => {
                let sp = tx.savepoint();
                let saved = cat.clone();
                match f(tx, cat) {
                    Ok(v) => {
                        tx.release_savepoint(sp);
                        Ok(v)
                    }
                    Err(e) => {
                        tx.rollback_to(sp);
                        *cat = saved;
                        Err(e)
                    }
                }
            }
            Txn::Auto => {
                let tx = Arc::new(self.db.pager.begin_write_timeout(wait)?);
                let mut cat = (*self.db.catalog_at(tx.snapshot_version(), &*tx, tx.header().catalog_root)?).clone();
                let r = f(&tx, &mut cat)?;
                match Arc::try_unwrap(tx) {
                    Ok(tx) => tx.commit()?,
                    Err(_) => return Err(Error::Txn("internal error: transaction handle still shared at commit".into())),
                }
                Ok(r)
            }
            Txn::Read { .. } => unreachable!(),
        }
    }

    // ---------------------------------------------------------------------------- DDL

    fn create_table(&mut self, c: &ast::CreateTable) -> Result<Output> {
        self.with_write(|tx, cat| {
            if cat.tables.contains_key(&c.name) {
                if c.if_not_exists {
                    return Ok(Output::Done("CREATE TABLE (exists)".into()));
                }
                return Err(Error::Catalog(format!("table {} already exists", c.name)));
            }
            let mut names = HashSet::new();
            for col in &c.columns {
                if !names.insert(col.name.clone()) {
                    return Err(Error::Catalog(format!("duplicate column name {}", col.name)));
                }
            }
            let idx_of = |n: &str| c.columns.iter().position(|x| x.name == n).ok_or_else(|| Error::Catalog(format!("unknown column {n} in constraint")));
            let mut pk: Vec<usize> = c.primary_key.iter().map(|n| idx_of(n)).collect::<Result<_>>()?;
            for (i, col) in c.columns.iter().enumerate() {
                if col.primary_key {
                    pk.push(i);
                }
            }
            let mut columns = Vec::new();
            for col in &c.columns {
                let default = match &col.default {
                    None => Value::Null,
                    Some(v) => {
                        let v = if col.ty == DataType::Real { v.cast(DataType::Real)? } else { v.clone() };
                        if !v.is_null() && v.data_type() != col.ty {
                            return Err(Error::type_err(format!("default of column {} must be {}", col.name, col.ty)));
                        }
                        v
                    }
                };
                columns.push(ColumnMeta { name: col.name.clone(), ty: col.ty, not_null: col.not_null, default });
            }
            for &p in &pk {
                columns[p].not_null = true;
            }
            let rowid_alias = if pk.len() == 1 && columns[pk[0]].ty == DataType::Int { Some(pk[0]) } else { None };
            let root = btree::create_tree(tx)?;
            let mut def = TableDef { name: c.name.clone(), columns, rowid_alias, root, next_rowid: 1, row_count: 0, indexes: vec![], stats: None };
            let add_index = |def: &mut TableDef, cols: Vec<usize>, unique: bool, name: String| -> Result<()> {
                let r = btree::create_tree(tx)?;
                def.indexes.push(IndexDef { name, columns: cols, unique, root: r, implicit: true });
                Ok(())
            };
            if !pk.is_empty() && rowid_alias.is_none() {
                let n = format!("{}_pk", c.name);
                add_index(&mut def, pk.clone(), true, n)?;
            }
            for (i, col) in c.columns.iter().enumerate() {
                if col.unique && !(pk.len() == 1 && pk[0] == i) {
                    add_index(&mut def, vec![i], true, format!("{}_{}_key", c.name, col.name))?;
                }
            }
            for u in &c.unique {
                let cols: Vec<usize> = u.iter().map(|n| idx_of(n)).collect::<Result<_>>()?;
                let n = format!("{}_{}_key", c.name, u.join("_"));
                if def.indexes.iter().any(|x| x.name == n) {
                    continue;
                }
                add_index(&mut def, cols, true, n)?;
            }
            for ix in &def.indexes {
                if cat.find_index(&ix.name).is_some() {
                    return Err(Error::Catalog(format!("index {} already exists", ix.name)));
                }
            }
            save_table(tx, tx.header().catalog_root, &def)?;
            cat.tables.insert(def.name.clone(), Arc::new(def));
            Ok(Output::Done("CREATE TABLE".into()))
        })
    }

    fn create_index(&mut self, c: &ast::CreateIndex) -> Result<Output> {
        self.with_write(|tx, cat| {
            if cat.find_index(&c.name).is_some() {
                if c.if_not_exists {
                    return Ok(Output::Done("CREATE INDEX (exists)".into()));
                }
                return Err(Error::Catalog(format!("index {} already exists", c.name)));
            }
            let mut def = (**cat.table(&c.table)?).clone();
            let cols: Vec<usize> = c.columns.iter().map(|n| def.col_index(n).ok_or_else(|| Error::Catalog(format!("table {} has no column {n}", def.name)))).collect::<Result<_>>()?;
            let root = btree::create_tree(tx)?;
            let ix = IndexDef { name: c.name.clone(), columns: cols, unique: c.unique, root, implicit: false };
            table::build_index(tx, &def, &ix)?;
            def.indexes.push(ix);
            save_table(tx, tx.header().catalog_root, &def)?;
            cat.tables.insert(def.name.clone(), Arc::new(def));
            Ok(Output::Done("CREATE INDEX".into()))
        })
    }

    fn drop_table(&mut self, name: &str, if_exists: bool) -> Result<Output> {
        self.with_write(|tx, cat| {
            let Some(def) = cat.tables.get(name).cloned() else {
                if if_exists {
                    return Ok(Output::Done("DROP TABLE (absent)".into()));
                }
                return Err(Error::Catalog(format!("no such table: {name}")));
            };
            btree::free_tree(tx, def.root)?;
            for ix in &def.indexes {
                btree::free_tree(tx, ix.root)?;
            }
            remove_table(tx, tx.header().catalog_root, name)?;
            cat.tables.remove(name);
            Ok(Output::Done("DROP TABLE".into()))
        })
    }

    fn drop_index(&mut self, name: &str, if_exists: bool) -> Result<Output> {
        self.with_write(|tx, cat| {
            let Some((t, i)) = cat.find_index(name).map(|(t, i)| ((**t).clone(), i)) else {
                if if_exists {
                    return Ok(Output::Done("DROP INDEX (absent)".into()));
                }
                return Err(Error::Catalog(format!("no such index: {name}")));
            };
            if t.indexes[i].implicit {
                return Err(Error::Catalog(format!("index {name} enforces a constraint and cannot be dropped")));
            }
            let mut t = t;
            let ix = t.indexes.remove(i);
            btree::free_tree(tx, ix.root)?;
            save_table(tx, tx.header().catalog_root, &t)?;
            cat.tables.insert(t.name.clone(), Arc::new(t));
            Ok(Output::Done("DROP INDEX".into()))
        })
    }

    fn analyze(&mut self, only: Option<&str>) -> Result<Output> {
        self.with_write(|tx, cat| {
            let names: Vec<String> = match only {
                Some(n) => {
                    cat.table(n)?;
                    vec![n.to_string()]
                }
                None => cat.tables.keys().cloned().collect(),
            };
            for n in &names {
                let mut def = (**cat.table(n)?).clone();
                def.stats = Some(table::analyze(&**tx, &def)?);
                save_table(tx, tx.header().catalog_root, &def)?;
                cat.tables.insert(n.clone(), Arc::new(def));
            }
            Ok(Output::Done(format!("ANALYZE {} tables", names.len())))
        })
    }

    // ------------------------------------------------------------------- diagnostics

    fn show_tables(&mut self) -> Result<Output> {
        let rc = self.read_ctx()?;
        let rows = rc.cat.tables.values().map(|t| vec![Value::text(&t.name), Value::Int(t.columns.len() as i64), Value::Int(t.row_count as i64), Value::Bool(t.stats.is_some())]).collect();
        let cols = [("table", DataType::Text), ("columns", DataType::Int), ("rows", DataType::Int), ("analyzed", DataType::Bool)];
        Ok(Output::Rows(ResultSet::from_rows(cols.iter().map(|(n, t)| ColumnInfo { name: n.to_string(), ty: *t }).collect(), rows)))
    }

    fn show_indexes(&mut self) -> Result<Output> {
        let rc = self.read_ctx()?;
        let mut rows = Vec::new();
        for t in rc.cat.tables.values() {
            for ix in &t.indexes {
                let cols: Vec<&str> = ix.columns.iter().map(|&c| t.columns[c].name.as_str()).collect();
                rows.push(vec![Value::text(&ix.name), Value::text(&t.name), Value::text(&cols.join(",")), Value::Bool(ix.unique), Value::Bool(ix.implicit)]);
            }
        }
        let cols = [("index", DataType::Text), ("table", DataType::Text), ("columns", DataType::Text), ("unique", DataType::Bool), ("implicit", DataType::Bool)];
        Ok(Output::Rows(ResultSet::from_rows(cols.iter().map(|(n, t)| ColumnInfo { name: n.to_string(), ty: *t }).collect(), rows)))
    }

    fn describe(&mut self, name: &str) -> Result<Output> {
        let rc = self.read_ctx()?;
        let t = rc.cat.table(name)?;
        let rows = t
            .columns
            .iter()
            .enumerate()
            .map(|(i, c)| vec![Value::text(&c.name), Value::text(c.ty.name()), Value::Bool(c.not_null), if c.default.is_null() { Value::Null } else { Value::text(&c.default.to_text()) }, Value::Bool(t.rowid_alias == Some(i))])
            .collect();
        let cols = [("column", DataType::Text), ("type", DataType::Text), ("not_null", DataType::Bool), ("default", DataType::Text), ("rowid_alias", DataType::Bool)];
        Ok(Output::Rows(ResultSet::from_rows(cols.iter().map(|(n, t)| ColumnInfo { name: n.to_string(), ty: *t }).collect(), rows)))
    }

    fn pragma(&mut self, name: &str, arg: Option<&str>) -> Result<Output> {
        let kv = |rows: Vec<(String, String)>| {
            let cols = vec![ColumnInfo { name: "name".into(), ty: DataType::Text }, ColumnInfo { name: "value".into(), ty: DataType::Text }];
            Output::Rows(ResultSet::from_rows(cols, rows.into_iter().map(|(k, v)| vec![Value::text(&k), Value::text(&v)]).collect()))
        };
        match name.to_ascii_lowercase().as_str() {
            "integrity_check" => {
                if self.in_transaction() {
                    return Err(Error::Txn("integrity_check cannot run inside a transaction".into()));
                }
                let p = self.db.integrity_check()?;
                let rows = if p.is_empty() { vec![vec![Value::text("ok")]] } else { p.into_iter().map(|s| vec![Value::text(&s)]).collect() };
                Ok(Output::Rows(ResultSet::from_rows(vec![ColumnInfo { name: "integrity_check".into(), ty: DataType::Text }], rows)))
            }
            "checkpoint" | "wal_checkpoint" => {
                if self.in_transaction() {
                    return Err(Error::Txn("checkpoint cannot run inside a transaction".into()));
                }
                let done = self.db.checkpoint()?;
                Ok(Output::Done(if done { "CHECKPOINT complete".into() } else { "CHECKPOINT deferred (readers active)".into() }))
            }
            "stats" => {
                let p = &self.db.pager;
                let (hits, misses) = p.pool_stats();
                let h = p.header();
                Ok(kv(vec![
                    ("page_count".into(), h.db_pages.to_string()),
                    ("free_pages".into(), h.freelist_len.to_string()),
                    ("wal_frames".into(), p.wal_frames().to_string()),
                    ("commit_seq".into(), p.commit_seq().to_string()),
                    ("active_readers".into(), p.active_readers().to_string()),
                    ("checkpoint_failures".into(), p.stats.checkpoint_failures.load(Ordering::Relaxed).to_string()),
                    ("buffer_pool_hits".into(), hits.to_string()),
                    ("buffer_pool_misses".into(), misses.to_string()),
                    ("statements_executed".into(), self.db.queries.load(Ordering::Relaxed).to_string()),
                ]))
            }
            "settings" => Ok(kv(self.settings.list())),
            "table_info" => match arg {
                Some(t) => self.describe(t),
                None => Err(Error::semantic("PRAGMA table_info needs a table name")),
            },
            other => Err(Error::unsupported(format!("unknown pragma '{other}'"))),
        }
    }
}

/// Render the output column names of a logical plan (used by tests and the CLI).
pub fn column_names(lp: &LogicalPlan) -> Vec<String> {
    schema_names(lp.schema())
}
