use breadb_core::{Tuple, Value};
use breadb_storage::{BufferPoolManager, DiskManager, SlottedPage};
use std::sync::Arc;
use tempfile::NamedTempFile;

#[test]
// What to do: Verify BufferPoolManager evicts dirty pages and reads them back intact across a small pool.
// What it's doing: Creates 4 pages in a 2-frame pool, writes a Tuple to each, flushes, and reads all 4 back.
fn test_buffer_pool_persistence_and_eviction() {
    let tmp = NamedTempFile::new().unwrap();
    let disk = Arc::new(DiskManager::open(tmp.path()).unwrap());

    let bpm = BufferPoolManager::new(2, Arc::clone(&disk));

    let mut page_ids = Vec::new();
    for i in 0..4 {
        let (pid, mut guard) = bpm.new_page().unwrap();
        let mut page = SlottedPage::wrap(&mut *guard);
        page.init(pid);

        let tuple = Tuple::new(vec![Value::Integer(i), Value::Text(format!("row-{i}"))]);
        let slot = page.insert(&tuple.to_bytes().unwrap()).unwrap();
        assert_eq!(slot.0, 0);
        page_ids.push(pid);
    }

    bpm.flush_all().unwrap();

    for (i, &pid) in page_ids.iter().enumerate() {
        let guard = bpm.fetch_page_read(pid).unwrap();
        let page = SlottedPage::wrap(&*guard);
        let raw = page.get(breadb_core::SlotId(0)).unwrap().unwrap();
        let decoded = Tuple::from_bytes(raw).unwrap();
        assert_eq!(decoded.values[0], Value::Integer(i as i64));
    }
}

#[test]
// What to do: Verify deleting a large tuple compacts free space and allows reusing its SlotId.
// What it's doing: Inserts two 2000B payloads, deletes slot 0, inserts another 2000B payload, and asserts it gets slot 0.
fn test_delete_reclaims_space_and_reuses_slot() {
    let mut data = [0; breadb_core::PAGE_SIZE];
    let mut page = SlottedPage::wrap(&mut data);
    page.init(breadb_core::PageId(1));

    let first = page.insert(&vec![1; 2_000]).unwrap();
    page.insert(&vec![2; 2_000]).unwrap();
    page.delete(first).unwrap();
    assert_eq!(page.insert(&vec![3; 2_000]).unwrap(), first);
}

#[test]
// What to do: Verify a zero-length inserted tuple is distinct from a deleted `(0, 0)` slot.
// What it's doing: Inserts `&[]` into a SlottedPage and asserts `page.get(slot)` returns `Some(&[])` rather than `None`.
fn test_empty_tuple_is_not_treated_as_deleted() {
    let mut data = [0; breadb_core::PAGE_SIZE];
    let mut page = SlottedPage::wrap(&mut data);
    page.init(breadb_core::PageId(1));

    let slot = page.insert(&[]).unwrap();
    assert_eq!(page.get(slot).unwrap(), Some([].as_slice()));
}
