use breadb_catalog::{Catalog, TableInfo};
use breadb_core::{DbError, PageId, Result, RowId, SlotId, Tuple, TxnId};
use breadb_storage::{BufferPoolManager, SlottedPage};
use breadb_txn::TransactionManager;

/// Inserts a serialized tuple into a table's heap page chain, allocating a new
/// page if existing pages lack free space.
pub fn insert_tuple(
    table: &TableInfo,
    tuple: &Tuple,
    txn_id: TxnId,
    bpm: &BufferPoolManager,
    txn_mgr: &TransactionManager,
    catalog: &Catalog,
) -> Result<RowId> {
    let bytes = tuple.to_bytes()?;
    let mut cur_page_id = table.first_page_id;

    loop {
        let next_page_id = {
            let mut guard = bpm.fetch_page_write(cur_page_id)?;
            let mut page = SlottedPage::wrap(&mut *guard);
            match page.insert(&bytes) {
                Ok(slot_id) => {
                    let row_id = RowId::new(cur_page_id, slot_id);
                    let lsn = txn_mgr.log_insert(txn_id, row_id, bytes)?;
                    page.set_lsn(lsn);
                    return Ok(row_id);
                }
                Err(DbError::PageFull { .. }) => page.next_page_id(),
                Err(e) => return Err(e),
            }
        };

        if next_page_id.is_valid() {
            cur_page_id = next_page_id;
            continue;
        }

        // No existing page has room: allocate and link a new tail heap page.
        let (new_page_id, mut new_guard) = bpm.new_page()?;
        let init_lsn = txn_mgr.log_page_init(txn_id, new_page_id)?;
        let row_id = {
            let mut new_page = SlottedPage::wrap(&mut *new_guard);
            new_page.init(new_page_id);
            new_page.set_lsn(init_lsn);
            let slot_id = new_page.insert(&bytes)?;
            let rid = RowId::new(new_page_id, slot_id);
            let ins_lsn = txn_mgr.log_insert(txn_id, rid, bytes)?;
            new_page.set_lsn(ins_lsn);
            rid
        };
        drop(new_guard);

        {
            let mut prev_guard = bpm.fetch_page_write(cur_page_id)?;
            let link_lsn = txn_mgr.log_link_page(txn_id, cur_page_id, new_page_id)?;
            let mut prev_page = SlottedPage::wrap(&mut *prev_guard);
            prev_page.set_next_page_id(new_page_id);
            prev_page.set_lsn(link_lsn);
        }

        catalog.update_last_page(&table.name, new_page_id);
        return Ok(row_id);
    }
}

/// Deletes the tuple at `row_id` and records the old bytes in WAL for UNDO.
pub fn delete_tuple(
    row_id: RowId,
    txn_id: TxnId,
    bpm: &BufferPoolManager,
    txn_mgr: &TransactionManager,
) -> Result<()> {
    let mut guard = bpm.fetch_page_write(row_id.page_id)?;
    let old_bytes = {
        let page = SlottedPage::wrap(&*guard);
        page.get(row_id.slot_id)?
            .ok_or(DbError::InvalidRowId(row_id))?
            .to_vec()
    };
    let lsn = txn_mgr.log_delete(txn_id, row_id, old_bytes)?;
    {
        let mut page = SlottedPage::wrap(&mut *guard);
        page.delete(row_id.slot_id)?;
        page.set_lsn(lsn);
    }
    Ok(())
}

/// Scans all live tuples in a table's heap page chain.
pub fn scan_table(first_page_id: PageId, bpm: &BufferPoolManager) -> Result<Vec<Tuple>> {
    let mut tuples = Vec::new();
    let mut cur_page_id = first_page_id;
    while cur_page_id.is_valid() {
        let (next_page_id, page_tuples) = read_page_tuples(cur_page_id, bpm)?;
        tuples.extend(page_tuples);
        cur_page_id = next_page_id;
    }
    Ok(tuples)
}

pub(crate) fn read_page_tuples(
    page_id: PageId,
    bpm: &BufferPoolManager,
) -> Result<(PageId, Vec<Tuple>)> {
    let guard = bpm.fetch_page_read(page_id)?;
    let page = SlottedPage::wrap(&*guard);
    let next_page_id = page.next_page_id();
    let slot_count = page.slot_count();
    let mut out = Vec::new();
    for idx in 0..slot_count {
        let slot_id = SlotId(idx);
        if let Some(raw) = page.get(slot_id)? {
            let mut tuple = Tuple::from_bytes(raw)?;
            tuple.row_id = Some(RowId::new(page_id, slot_id));
            out.push(tuple);
        }
    }
    Ok((next_page_id, out))
}
