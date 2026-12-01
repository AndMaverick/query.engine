//! B+tree over byte-string keys (memcmp order) with variable length values.
//!
//! * Leaves hold (key, value) cells and are chained left to right for range scans.
//! * Internal nodes hold (separator, child) cells plus a rightmost child; child `i`
//!   contains keys strictly below separator `i`, keys equal to a separator go right.
//! * The root page id never changes: a root split moves the old contents into new pages.
//! * Values above `MAX_INLINE` bytes live in chains of overflow pages.
//! * Deletion removes cells without rebalancing (empty leaves stay linked and are
//!   skipped by scans). This is a documented limitation.

use super::page::*;
use super::pager::{PageRead, WriteTx};
use crate::error::{Error, Result};
use std::collections::HashSet;
use std::sync::Arc;

const HDR: usize = 16;
pub const MAX_KEY: usize = 400;
pub const MAX_INLINE: usize = 800;
const LEAF_CELL_HDR: usize = 5;
const INT_CELL_HDR: usize = 6;
const OVF_CAP: usize = PAGE_SIZE - 16;

pub fn new_leaf() -> Page {
    let mut p = Page::zeroed();
    p.set_kind(T_LEAF);
    p.set_u16(8, PAGE_SIZE as u16);
    p
}

fn n_cells(p: &Page) -> usize {
    p.u16_at(6) as usize
}
fn link(p: &Page) -> u32 {
    p.u32_at(10)
}
fn cell_off(p: &Page, i: usize) -> usize {
    p.u16_at(HDR + 2 * i) as usize
}

fn leaf_parts(p: &Page, i: usize) -> (&[u8], u8, &[u8]) {
    let o = cell_off(p, i);
    let kl = p.u16_at(o) as usize;
    let fl = p.0[o + 2];
    let vl = p.u16_at(o + 3) as usize;
    (&p.0[o + 5..o + 5 + kl], fl, &p.0[o + 5 + kl..o + 5 + kl + vl])
}
fn int_parts(p: &Page, i: usize) -> (&[u8], u32) {
    let o = cell_off(p, i);
    let kl = p.u16_at(o) as usize;
    (&p.0[o + 6..o + 6 + kl], p.u32_at(o + 2))
}
fn cell_len(p: &Page, i: usize) -> usize {
    let o = cell_off(p, i);
    let kl = p.u16_at(o) as usize;
    if p.kind() == T_LEAF { LEAF_CELL_HDR + kl + p.u16_at(o + 3) as usize } else { INT_CELL_HDR + kl }
}
fn raw_cell(p: &Page, i: usize) -> &[u8] {
    let o = cell_off(p, i);
    &p.0[o..o + cell_len(p, i)]
}
fn cell_key(p: &Page, i: usize) -> &[u8] {
    if p.kind() == T_LEAF { leaf_parts(p, i).0 } else { int_parts(p, i).0 }
}

fn leaf_cell(key: &[u8], flags: u8, val: &[u8]) -> Vec<u8> {
    let mut c = Vec::with_capacity(LEAF_CELL_HDR + key.len() + val.len());
    c.extend_from_slice(&(key.len() as u16).to_le_bytes());
    c.push(flags);
    c.extend_from_slice(&(val.len() as u16).to_le_bytes());
    c.extend_from_slice(key);
    c.extend_from_slice(val);
    c
}
fn int_cell(key: &[u8], child: u32) -> Vec<u8> {
    let mut c = Vec::with_capacity(INT_CELL_HDR + key.len());
    c.extend_from_slice(&(key.len() as u16).to_le_bytes());
    c.extend_from_slice(&child.to_le_bytes());
    c.extend_from_slice(key);
    c
}

/// In-memory copy of a node used for splits.
struct Node {
    kind: u8,
    cells: Vec<Vec<u8>>,
    link: u32,
}

fn read_node(p: &Page) -> Node {
    Node { kind: p.kind(), cells: (0..n_cells(p)).map(|i| raw_cell(p, i).to_vec()).collect(), link: link(p) }
}

fn build_page(kind: u8, cells: &[Vec<u8>], lnk: u32) -> Page {
    let mut p = Page::zeroed();
    p.set_kind(kind);
    p.set_u16(6, cells.len() as u16);
    p.set_u32(10, lnk);
    let mut top = PAGE_SIZE;
    for (i, c) in cells.iter().enumerate() {
        top -= c.len();
        p.0[top..top + c.len()].copy_from_slice(c);
        p.set_u16(HDR + 2 * i, top as u16);
    }
    p.set_u16(8, top as u16);
    p
}

/// Insert a cell at slot `idx` in place; false when the page cannot hold it.
fn try_insert(p: &mut Page, idx: usize, cell: &[u8]) -> bool {
    let n = n_cells(p);
    let mut top = p.u16_at(8) as usize;
    let slots_end = HDR + 2 * n;
    if top < slots_end + 2 + cell.len() {
        let live: usize = (0..n).map(|i| cell_len(p, i)).sum();
        if HDR + 2 * (n + 1) + live + cell.len() > PAGE_SIZE {
            return false;
        }
        let cells: Vec<Vec<u8>> = (0..n).map(|i| raw_cell(p, i).to_vec()).collect();
        *p = build_page(p.kind(), &cells, link(p));
        top = p.u16_at(8) as usize;
    }
    top -= cell.len();
    p.0[top..top + cell.len()].copy_from_slice(cell);
    let from = HDR + 2 * idx;
    p.0.copy_within(from..HDR + 2 * n, from + 2);
    p.set_u16(from, top as u16);
    p.set_u16(6, (n + 1) as u16);
    p.set_u16(8, top as u16);
    true
}

fn remove_cell(p: &mut Page, idx: usize) {
    let n = n_cells(p);
    let from = HDR + 2 * idx;
    p.0.copy_within(from + 2..HDR + 2 * n, from);
    p.set_u16(6, (n - 1) as u16);
}

/// Leaf: Ok(index) if the key exists, Err(insertion index) otherwise.
fn leaf_find(p: &Page, key: &[u8]) -> std::result::Result<usize, usize> {
    let (mut lo, mut hi) = (0, n_cells(p));
    while lo < hi {
        let mid = (lo + hi) / 2;
        match leaf_parts(p, mid).0.cmp(key) {
            std::cmp::Ordering::Less => lo = mid + 1,
            std::cmp::Ordering::Greater => hi = mid,
            std::cmp::Ordering::Equal => return Ok(mid),
        }
    }
    Err(lo)
}

/// Child slot for `key` in an internal page: number of separators <= key.
fn child_slot(p: &Page, key: &[u8]) -> usize {
    let (mut lo, mut hi) = (0, n_cells(p));
    while lo < hi {
        let mid = (lo + hi) / 2;
        if int_parts(p, mid).0 <= key { lo = mid + 1 } else { hi = mid }
    }
    lo
}
fn child_at(p: &Page, slot: usize) -> u32 {
    if slot < n_cells(p) { int_parts(p, slot).1 } else { link(p) }
}

fn check_page_kind(p: &Page, id: PageId) -> Result<()> {
    match p.kind() {
        T_LEAF | T_INTERNAL => Ok(()),
        k => Err(Error::corrupt(format!("page {id} has unexpected type {k} inside a B+tree"))),
    }
}

// ------------------------------------------------------------------ overflow

fn store_overflow(tx: &WriteTx, val: &[u8]) -> Result<PageId> {
    let chunks: Vec<&[u8]> = val.chunks(OVF_CAP).collect();
    let ids: Vec<PageId> = chunks.iter().map(|_| tx.alloc_page(T_OVERFLOW)).collect::<Result<_>>()?;
    for (i, c) in chunks.iter().enumerate() {
        let mut p = Page::zeroed();
        p.set_kind(T_OVERFLOW);
        p.set_u32(8, if i + 1 < ids.len() { ids[i + 1] } else { 0 });
        p.set_u16(12, c.len() as u16);
        p.0[16..16 + c.len()].copy_from_slice(c);
        tx.write_page(ids[i], p)?;
    }
    Ok(ids[0])
}

fn read_overflow(view: &dyn PageRead, first: PageId, total: usize) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(total);
    let mut id = first;
    let mut hops = 0;
    while id != 0 {
        let p = view.read_page(id)?;
        if p.kind() != T_OVERFLOW {
            return Err(Error::corrupt(format!("page {id} is not an overflow page")));
        }
        let len = p.u16_at(12) as usize;
        if len > OVF_CAP {
            return Err(Error::corrupt(format!("overflow page {id} has invalid length")));
        }
        out.extend_from_slice(&p.0[16..16 + len]);
        id = p.u32_at(8);
        hops += 1;
        if hops > total / OVF_CAP + 2 {
            return Err(Error::corrupt("overflow chain is longer than its declared size"));
        }
    }
    if out.len() != total {
        return Err(Error::corrupt("overflow chain length mismatch"));
    }
    Ok(out)
}

fn free_overflow(tx: &WriteTx, first: PageId) -> Result<()> {
    let mut id = first;
    while id != 0 {
        let p = tx.read_page(id)?;
        let next = p.u32_at(8);
        tx.free_page(id)?;
        id = next;
    }
    Ok(())
}

fn resolve_value(view: &dyn PageRead, flags: u8, val: &[u8]) -> Result<Vec<u8>> {
    if flags & 1 == 0 {
        Ok(val.to_vec())
    } else {
        if val.len() != 8 {
            return Err(Error::corrupt("bad overflow reference"));
        }
        read_overflow(view, u32::from_le_bytes(val[4..8].try_into().unwrap()), u32::from_le_bytes(val[0..4].try_into().unwrap()) as usize)
    }
}

// ------------------------------------------------------------------ public API

pub fn create_tree(tx: &WriteTx) -> Result<PageId> {
    let id = tx.alloc_page(T_LEAF)?;
    tx.write_page(id, new_leaf())?;
    Ok(id)
}

pub fn get(view: &dyn PageRead, root: PageId, key: &[u8]) -> Result<Option<Vec<u8>>> {
    let mut id = root;
    loop {
        let p = view.read_page(id)?;
        check_page_kind(&p, id)?;
        if p.kind() == T_LEAF {
            return match leaf_find(&p, key) {
                Ok(i) => {
                    let (_, fl, v) = leaf_parts(&p, i);
                    Ok(Some(resolve_value(view, fl, v)?))
                }
                Err(_) => Ok(None),
            };
        }
        id = child_at(&p, child_slot(&p, key));
    }
}

/// True when any key starts with `prefix`.
pub fn has_prefix<'a>(view: impl Into<View<'a>>, root: PageId, prefix: &[u8]) -> Result<bool> {
    let mut c = seek(view, root, Some((prefix.to_vec(), true)), None)?;
    Ok(match c.next_key()? {
        Some(k) => k.starts_with(prefix),
        None => false,
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum InsertMode {
    Upsert,
    IfAbsent,
}

/// Returns true when a new key was inserted (false: key existed).
pub fn insert(tx: &WriteTx, root: PageId, key: &[u8], val: &[u8], mode: InsertMode) -> Result<bool> {
    if key.len() > MAX_KEY {
        return Err(Error::Resource(format!("index key of {} bytes exceeds the {MAX_KEY} byte limit", key.len())));
    }
    let mut path: Vec<(PageId, usize)> = Vec::new();
    let mut id = root;
    let leaf = loop {
        let p = tx.read_page(id)?;
        check_page_kind(&p, id)?;
        if p.kind() == T_LEAF {
            break p;
        }
        let slot = child_slot(&p, key);
        path.push((id, slot));
        id = child_at(&p, slot);
    };
    let leaf_id = id;
    let found = leaf_find(&leaf, key);
    if found.is_ok() && mode == InsertMode::IfAbsent {
        return Ok(false);
    }
    let (flags, stored) = if val.len() > MAX_INLINE {
        let first = store_overflow(tx, val)?;
        let mut r = Vec::with_capacity(8);
        r.extend_from_slice(&(val.len() as u32).to_le_bytes());
        r.extend_from_slice(&first.to_le_bytes());
        (1u8, r)
    } else {
        (0u8, val.to_vec())
    };
    let cell = leaf_cell(key, flags, &stored);
    let mut page = (*leaf).clone();
    let idx = match found {
        Ok(i) => {
            let (_, fl, v) = leaf_parts(&page, i);
            if fl & 1 == 1 {
                free_overflow(tx, u32::from_le_bytes(v[4..8].try_into().unwrap()))?;
            }
            remove_cell(&mut page, i);
            i
        }
        Err(i) => i,
    };
    if try_insert(&mut page, idx, &cell) {
        tx.write_page(leaf_id, page)?;
        return Ok(found.is_err());
    }
    // Split the leaf.
    let mut node = read_node(&page);
    node.cells.insert(idx, cell);
    split_and_propagate(tx, root, path, leaf_id, node)?;
    Ok(found.is_err())
}

/// Split an overfull node and push separators up the recorded path.
fn split_and_propagate(tx: &WriteTx, root: PageId, mut path: Vec<(PageId, usize)>, mut node_id: PageId, mut node: Node) -> Result<()> {
    loop {
        let total: usize = node.cells.iter().map(|c| c.len() + 2).sum();
        let mut acc = 0;
        let mut k = 0;
        for (i, c) in node.cells.iter().enumerate() {
            acc += c.len() + 2;
            if acc * 2 >= total {
                k = i;
                break;
            }
        }
        let is_leaf = node.kind == T_LEAF;
        let max_k = if is_leaf { node.cells.len() - 1 } else { node.cells.len() - 2 };
        let k = k.clamp(1, max_k);
        let (left_cells, right_cells, sep, left_link, right_link);
        if is_leaf {
            left_cells = node.cells[..k].to_vec();
            right_cells = node.cells[k..].to_vec();
            sep = cell_key_of_leaf_cell(&right_cells[0]).to_vec();
            left_link = 0; // patched below once the right page exists
            right_link = node.link;
        } else {
            left_cells = node.cells[..k].to_vec();
            right_cells = node.cells[k + 1..].to_vec();
            let promoted = &node.cells[k];
            sep = promoted[INT_CELL_HDR..].to_vec();
            left_link = u32::from_le_bytes(promoted[2..6].try_into().unwrap());
            right_link = node.link;
        }
        let right_id = tx.alloc_page(node.kind)?;
        if node_id == root {
            // The root keeps its id: left half moves to a fresh page too.
            let left_id = tx.alloc_page(node.kind)?;
            let ll = if is_leaf { right_id } else { left_link };
            tx.write_page(left_id, build_page(node.kind, &left_cells, ll))?;
            tx.write_page(right_id, build_page(node.kind, &right_cells, right_link))?;
            tx.write_page(root, build_page(T_INTERNAL, &[int_cell(&sep, left_id)], right_id))?;
            return Ok(());
        }
        let ll = if is_leaf { right_id } else { left_link };
        tx.write_page(node_id, build_page(node.kind, &left_cells, ll))?;
        tx.write_page(right_id, build_page(node.kind, &right_cells, right_link))?;
        // Insert (sep -> node_id) into the parent and repoint the old slot at the right page.
        let (parent_id, slot) = path.pop().ok_or_else(|| Error::corrupt("split without parent"))?;
        let parent = tx.read_page(parent_id)?;
        let mut pn = read_node(&parent);
        if slot < pn.cells.len() {
            pn.cells[slot][2..6].copy_from_slice(&right_id.to_le_bytes());
        } else {
            pn.link = right_id;
        }
        pn.cells.insert(slot, int_cell(&sep, node_id));
        match build_page_checked(&pn) {
            Some(page) => {
                tx.write_page(parent_id, page)?;
                return Ok(());
            }
            None => {
                node = pn;
                node_id = parent_id;
            }
        }
    }
}

fn cell_key_of_leaf_cell(c: &[u8]) -> &[u8] {
    let kl = u16::from_le_bytes([c[0], c[1]]) as usize;
    &c[LEAF_CELL_HDR..LEAF_CELL_HDR + kl]
}

/// Build the page if it fits.
fn build_page_checked(n: &Node) -> Option<Page> {
    let need: usize = HDR + n.cells.iter().map(|c| c.len() + 2).sum::<usize>();
    if need <= PAGE_SIZE { Some(build_page(n.kind, &n.cells, n.link)) } else { None }
}

pub fn delete(tx: &WriteTx, root: PageId, key: &[u8]) -> Result<bool> {
    let mut id = root;
    loop {
        let p = tx.read_page(id)?;
        check_page_kind(&p, id)?;
        if p.kind() == T_LEAF {
            return match leaf_find(&p, key) {
                Ok(i) => {
                    let (_, fl, v) = leaf_parts(&p, i);
                    if fl & 1 == 1 {
                        free_overflow(tx, u32::from_le_bytes(v[4..8].try_into().unwrap()))?;
                    }
                    let mut np = (*p).clone();
                    remove_cell(&mut np, i);
                    tx.write_page(id, np)?;
                    Ok(true)
                }
                Err(_) => Ok(false),
            };
        }
        id = child_at(&p, child_slot(&p, key));
    }
}

/// Free every page of the tree (including overflow chains).
pub fn free_tree(tx: &WriteTx, root: PageId) -> Result<()> {
    let p = tx.read_page(root)?;
    check_page_kind(&p, root)?;
    if p.kind() == T_LEAF {
        for i in 0..n_cells(&p) {
            let (_, fl, v) = leaf_parts(&p, i);
            if fl & 1 == 1 {
                free_overflow(tx, u32::from_le_bytes(v[4..8].try_into().unwrap()))?;
            }
        }
    } else {
        for s in 0..=n_cells(&p) {
            free_tree(tx, child_at(&p, s))?;
        }
    }
    tx.free_page(root)
}

// -------------------------------------------------------------------- cursor

/// A borrowed or shared page source.
pub enum View<'a> {
    Borrowed(&'a dyn PageRead),
    Shared(Arc<dyn PageRead>),
}

impl View<'_> {
    fn get(&self) -> &dyn PageRead {
        match self {
            View::Borrowed(v) => *v,
            View::Shared(a) => &**a,
        }
    }
}
impl<'a, T: PageRead> From<&'a T> for View<'a> {
    fn from(v: &'a T) -> Self {
        View::Borrowed(v)
    }
}
impl<'a> From<&'a dyn PageRead> for View<'a> {
    fn from(v: &'a dyn PageRead) -> Self {
        View::Borrowed(v)
    }
}
impl From<Arc<dyn PageRead>> for View<'static> {
    fn from(v: Arc<dyn PageRead>) -> Self {
        View::Shared(v)
    }
}

pub struct Cursor<'a> {
    view: View<'a>,
    page: Arc<Page>,
    idx: usize,
    hi: Option<(Vec<u8>, bool)>,
    done: bool,
}

/// Position a cursor at the first key >= (or >) `lo`. `hi` is (key, inclusive).
pub fn seek<'a>(view: impl Into<View<'a>>, root: PageId, lo: Option<(Vec<u8>, bool)>, hi: Option<(Vec<u8>, bool)>) -> Result<Cursor<'a>> {
    let view: View<'a> = view.into();
    let mut id = root;
    loop {
        let p = view.get().read_page(id)?;
        check_page_kind(&p, id)?;
        if p.kind() == T_LEAF {
            let idx = match &lo {
                None => 0,
                Some((k, incl)) => match leaf_find(&p, k) {
                    Ok(i) => {
                        if *incl {
                            i
                        } else {
                            i + 1
                        }
                    }
                    Err(i) => i,
                },
            };
            return Ok(Cursor { view, page: p, idx, hi, done: false });
        }
        id = match &lo {
            None => child_at(&p, 0),
            Some((k, _)) => child_at(&p, child_slot(&p, k)),
        };
    }
}

impl Cursor<'_> {
    fn advance_to_cell(&mut self) -> Result<bool> {
        loop {
            if self.done {
                return Ok(false);
            }
            if self.idx >= n_cells(&self.page) {
                let next = link(&self.page);
                if next == 0 {
                    self.done = true;
                    return Ok(false);
                }
                let p = self.view.get().read_page(next)?;
                if p.kind() != T_LEAF {
                    return Err(Error::corrupt(format!("leaf chain points to non-leaf page {next}")));
                }
                self.page = p;
                self.idx = 0;
                continue;
            }
            if let Some((hk, incl)) = &self.hi {
                let k = leaf_parts(&self.page, self.idx).0;
                let beyond = if *incl { k > hk.as_slice() } else { k >= hk.as_slice() };
                if beyond {
                    self.done = true;
                    return Ok(false);
                }
            }
            return Ok(true);
        }
    }

    pub fn next_key(&mut self) -> Result<Option<Vec<u8>>> {
        if !self.advance_to_cell()? {
            return Ok(None);
        }
        let k = leaf_parts(&self.page, self.idx).0.to_vec();
        self.idx += 1;
        Ok(Some(k))
    }

    pub fn next_entry(&mut self) -> Result<Option<(Vec<u8>, Vec<u8>)>> {
        if !self.advance_to_cell()? {
            return Ok(None);
        }
        let (k, fl, v) = leaf_parts(&self.page, self.idx);
        let out = (k.to_vec(), resolve_value(self.view.get(), fl, v)?);
        self.idx += 1;
        Ok(Some(out))
    }
}

// ------------------------------------------------------------------ integrity

#[derive(Default, Debug)]
pub struct TreeInfo {
    pub entries: u64,
    pub depth: usize,
    pub leaves: u64,
}

/// Verify structural invariants, recording every page the tree owns in `owned`.
pub fn check_tree(view: &dyn PageRead, root: PageId, owned: &mut HashSet<PageId>) -> Result<TreeInfo> {
    let mut info = TreeInfo::default();
    let mut leaf_order: Vec<PageId> = Vec::new();
    let mut leaf_depth: Option<usize> = None;
    check_node(view, root, None, None, 1, owned, &mut info, &mut leaf_order, &mut leaf_depth)?;
    // The leaf chain must visit leaves in the same order as the tree traversal.
    for w in leaf_order.windows(2) {
        let p = view.read_page(w[0])?;
        if link(&p) != w[1] {
            return Err(Error::corrupt(format!("leaf {} links to {} but tree order expects {}", w[0], link(&p), w[1])));
        }
    }
    if let Some(&last) = leaf_order.last()
        && link(&*view.read_page(last)?) != 0
    {
        return Err(Error::corrupt(format!("last leaf {last} has a next pointer")));
    }
    info.depth = leaf_depth.unwrap_or(1);
    Ok(info)
}

#[allow(clippy::too_many_arguments)]
fn check_node(
    view: &dyn PageRead,
    id: PageId,
    lo: Option<&[u8]>,
    hi: Option<&[u8]>,
    depth: usize,
    owned: &mut HashSet<PageId>,
    info: &mut TreeInfo,
    leaf_order: &mut Vec<PageId>,
    leaf_depth: &mut Option<usize>,
) -> Result<()> {
    if !owned.insert(id) {
        return Err(Error::corrupt(format!("page {id} is referenced more than once")));
    }
    let p = view.read_page(id)?;
    check_page_kind(&p, id)?;
    let n = n_cells(&p);
    let slots_end = HDR + 2 * n;
    let mut prev: Option<Vec<u8>> = None;
    for i in 0..n {
        let o = cell_off(&p, i);
        if o < slots_end || o + cell_len(&p, i) > PAGE_SIZE {
            return Err(Error::corrupt(format!("page {id} cell {i} has an invalid offset")));
        }
        let k = cell_key(&p, i);
        if let Some(pk) = &prev
            && pk.as_slice() >= k
        {
            return Err(Error::corrupt(format!("page {id} keys are not strictly ascending at cell {i}")));
        }
        if lo.is_some_and(|l| k < l) || hi.is_some_and(|h| k >= h) {
            return Err(Error::corrupt(format!("page {id} cell {i} violates its parent's key range")));
        }
        prev = Some(k.to_vec());
    }
    if p.kind() == T_LEAF {
        match leaf_depth {
            None => *leaf_depth = Some(depth),
            Some(d) if *d != depth => return Err(Error::corrupt(format!("leaf {id} is at depth {depth}, expected {d}"))),
            _ => {}
        }
        for i in 0..n {
            let (_, fl, v) = leaf_parts(&p, i);
            if fl & 1 == 1 {
                if v.len() != 8 {
                    return Err(Error::corrupt("bad overflow reference"));
                }
                let (mut oid, total) = (u32::from_le_bytes(v[4..8].try_into().unwrap()), u32::from_le_bytes(v[0..4].try_into().unwrap()) as usize);
                let mut got = 0;
                while oid != 0 {
                    if !owned.insert(oid) {
                        return Err(Error::corrupt(format!("overflow page {oid} is referenced more than once")));
                    }
                    let op = view.read_page(oid)?;
                    if op.kind() != T_OVERFLOW {
                        return Err(Error::corrupt(format!("page {oid} should be an overflow page")));
                    }
                    got += op.u16_at(12) as usize;
                    oid = op.u32_at(8);
                }
                if got != total {
                    return Err(Error::corrupt(format!("overflow chain of {total} bytes holds {got}")));
                }
            }
        }
        info.entries += n as u64;
        info.leaves += 1;
        leaf_order.push(id);
        return Ok(());
    }
    if n == 0 {
        return Err(Error::corrupt(format!("internal page {id} has no separators")));
    }
    for s in 0..=n {
        let child_lo = if s == 0 { lo } else { Some(int_parts(&p, s - 1).0) };
        let child_hi = if s == n { hi } else { Some(int_parts(&p, s).0) };
        check_node(view, child_at(&p, s), child_lo, child_hi, depth + 1, owned, info, leaf_order, leaf_depth)?;
    }
    Ok(())
}

/// Number of levels from root to leaf (1 for a single leaf).
pub fn height(view: &dyn PageRead, root: PageId) -> Result<usize> {
    let mut id = root;
    let mut h = 1;
    loop {
        let p = view.read_page(id)?;
        check_page_kind(&p, id)?;
        if p.kind() == T_LEAF {
            return Ok(h);
        }
        id = child_at(&p, 0);
        h += 1;
    }
}
