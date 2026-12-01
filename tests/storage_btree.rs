mod common;
use common::*;
use query_engine::storage::btree::{self, InsertMode};
use query_engine::storage::page::*;
use query_engine::storage::pager::{Options, PageRead, Pager};
use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

fn opts() -> Options {
    Options { sync: false, ..Options::default() }
}

fn scan_all(view: Arc<dyn PageRead>, root: PageId) -> Vec<(Vec<u8>, Vec<u8>)> {
    let mut c = btree::seek(view, root, None, None).unwrap();
    let mut v = vec![];
    while let Some(e) = c.next_entry().unwrap() {
        v.push(e);
    }
    v
}

#[test]
fn random_operations_match_btreemap_model() {
    let dir = TempDir::new("bt");
    let pager = Pager::open(&dir.file("a.qdb"), opts()).unwrap();
    let tx = pager.begin_write().unwrap();
    let root = btree::create_tree(&tx).unwrap();
    let mut model: BTreeMap<Vec<u8>, Vec<u8>> = BTreeMap::new();
    let mut rng = Rng(0x1234_5678_9abc_def1);
    for step in 0..6000 {
        let k = format!("key{:05}", rng.below(1500)).into_bytes();
        match rng.below(10) {
            0..=5 => {
                let len = if rng.below(20) == 0 { 900 + rng.below(9000) as usize } else { rng.below(60) as usize };
                let v: Vec<u8> = (0..len).map(|i| (i as u64 + step) as u8).collect();
                let newly = btree::insert(&tx, root, &k, &v, InsertMode::Upsert).unwrap();
                assert_eq!(newly, model.insert(k, v).is_none());
            }
            6 => {
                let newly = btree::insert(&tx, root, &k, b"x", InsertMode::IfAbsent).unwrap();
                assert_eq!(newly, !model.contains_key(&k));
                model.entry(k).or_insert(b"x".to_vec());
            }
            _ => {
                assert_eq!(btree::delete(&tx, root, &k).unwrap(), model.remove(&k).is_some());
            }
        }
        if step % 1000 == 0 {
            assert_eq!(btree::get(&tx, root, b"key00007").unwrap(), model.get(&b"key00007"[..]).cloned());
        }
    }
    let mut owned = HashSet::new();
    let info = btree::check_tree(&tx, root, &mut owned).unwrap();
    assert_eq!(info.entries as usize, model.len());
    let tx: Arc<dyn PageRead> = Arc::new(tx);
    let got = scan_all(tx.clone(), root);
    let want: Vec<_> = model.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
    assert_eq!(got, want);
}

#[test]
fn range_scans_respect_bounds() {
    let dir = TempDir::new("range");
    let pager = Pager::open(&dir.file("a.qdb"), opts()).unwrap();
    let tx = pager.begin_write().unwrap();
    let root = btree::create_tree(&tx).unwrap();
    for i in 0..2000u32 {
        btree::insert(&tx, root, &(i * 2).to_be_bytes(), b"v", InsertMode::Upsert).unwrap();
    }
    let v: Arc<dyn PageRead> = Arc::new(tx);
    let keys = |lo: Option<(u32, bool)>, hi: Option<(u32, bool)>| {
        let mut c = btree::seek(v.clone(), root, lo.map(|(k, i)| (k.to_be_bytes().to_vec(), i)), hi.map(|(k, i)| (k.to_be_bytes().to_vec(), i))).unwrap();
        let mut out = vec![];
        while let Some(k) = c.next_key().unwrap() {
            out.push(u32::from_be_bytes(k.try_into().unwrap()));
        }
        out
    };
    assert_eq!(keys(Some((10, true)), Some((16, true))), vec![10, 12, 14, 16]);
    assert_eq!(keys(Some((10, false)), Some((16, false))), vec![12, 14]);
    assert_eq!(keys(Some((11, true)), Some((15, true))), vec![12, 14]);
    assert_eq!(keys(Some((3998, true)), None), vec![3998]);
    assert_eq!(keys(Some((4000, true)), None), Vec::<u32>::new());
    assert_eq!(keys(None, Some((4, true))), vec![0, 2, 4]);
}

#[test]
fn commit_is_durable_and_snapshots_are_isolated() {
    let dir = TempDir::new("snap");
    let path = dir.file("a.qdb");
    let root;
    {
        let pager = Pager::open(&path, opts()).unwrap();
        let tx = pager.begin_write().unwrap();
        root = btree::create_tree(&tx).unwrap();
        btree::insert(&tx, root, b"a", b"1", InsertMode::Upsert).unwrap();
        tx.commit().unwrap();
        let snap: Arc<dyn PageRead> = Arc::new(pager.snapshot());
        let tx = pager.begin_write().unwrap();
        btree::insert(&tx, root, b"b", b"2", InsertMode::Upsert).unwrap();
        btree::delete(&tx, root, b"a").unwrap();
        tx.commit().unwrap();
        // The old snapshot still sees the old state; a new one sees the new state.
        assert_eq!(btree::get(&*snap, root, b"a").unwrap(), Some(b"1".to_vec()));
        assert_eq!(btree::get(&*snap, root, b"b").unwrap(), None);
        let now = pager.snapshot();
        assert_eq!(btree::get(&now, root, b"a").unwrap(), None);
        assert_eq!(btree::get(&now, root, b"b").unwrap(), Some(b"2".to_vec()));
        // A checkpoint cannot run while a snapshot is open.
        assert!(pager.active_readers() >= 2);
    }
    let pager = Pager::open(&path, opts()).unwrap();
    let s = pager.snapshot();
    assert_eq!(btree::get(&s, root, b"b").unwrap(), Some(b"2".to_vec()));
    assert_eq!(btree::get(&s, root, b"a").unwrap(), None);
}

#[test]
fn rolled_back_transaction_leaves_no_trace() {
    let dir = TempDir::new("rb");
    let pager = Pager::open(&dir.file("a.qdb"), opts()).unwrap();
    let tx = pager.begin_write().unwrap();
    let root = btree::create_tree(&tx).unwrap();
    tx.commit().unwrap();
    let before = pager.header();
    {
        let tx = pager.begin_write().unwrap();
        for i in 0..500u32 {
            btree::insert(&tx, root, &i.to_be_bytes(), &[7u8; 100], InsertMode::Upsert).unwrap();
        }
        // dropped without commit
    }
    assert_eq!(pager.header(), before);
    let s = pager.snapshot();
    assert_eq!(btree::get(&s, root, &1u32.to_be_bytes()).unwrap(), None);
}

#[test]
fn freed_pages_are_reused() {
    let dir = TempDir::new("free");
    let pager = Pager::open(&dir.file("a.qdb"), opts()).unwrap();
    let tx = pager.begin_write().unwrap();
    let root = btree::create_tree(&tx).unwrap();
    for i in 0..3000u32 {
        btree::insert(&tx, root, &i.to_be_bytes(), &[1u8; 200], InsertMode::Upsert).unwrap();
    }
    tx.commit().unwrap();
    let grown = pager.header().db_pages;
    let tx = pager.begin_write().unwrap();
    btree::free_tree(&tx, root).unwrap();
    tx.commit().unwrap();
    assert!(pager.header().freelist_len > 100);
    let tx = pager.begin_write().unwrap();
    let root2 = btree::create_tree(&tx).unwrap();
    for i in 0..3000u32 {
        btree::insert(&tx, root2, &i.to_be_bytes(), &[1u8; 200], InsertMode::Upsert).unwrap();
    }
    tx.commit().unwrap();
    assert!(pager.header().db_pages <= grown + 2, "file grew from {grown} to {}", pager.header().db_pages);
}
