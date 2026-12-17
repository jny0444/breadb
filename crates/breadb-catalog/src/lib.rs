pub mod codec;

use std::collections::HashMap;

use breadb_core::{DbError, PageId, Result, RowId, Schema, SlotId, TableId, TxnId};
use breadb_storage::{BufferPoolManager, SlottedPage};
use breadb_txn::TransactionManager;
use parking_lot::RwLock;

pub use codec::TableInfo;

const CATALOG_ROOT_PAGE: PageId = PageId(0);

struct CatalogInner {
    tables: HashMap<String, TableInfo>,
    next_table_id: u32,
}

/// Persistent system catalog stored on Page 0 (and linked overflow pages).
pub struct Catalog {
    inner: RwLock<CatalogInner>,
}

impl Catalog {
    /// Opens an existing catalog from Page 0, or initializes Page 0 on a fresh database.
    // What to do: Ensure catalog root Page 0 exists and load all table definitions into memory.
    // What it's doing: If `num_pages == 0`, allocates Page 0, logs PageInit, initializes + flushes WAL and Page 0, then calls `reload(bpm)`.
    pub fn open_or_init(bpm: &BufferPoolManager, txn_mgr: &TransactionManager) -> Result<Self> {
        if bpm.num_pages() == 0 {
            let (pid, mut guard) = bpm.new_page()?;
            debug_assert_eq!(pid, CATALOG_ROOT_PAGE);
            let lsn = txn_mgr.log_page_init(TxnId::INVALID, pid)?;
            {
                let mut page = SlottedPage::wrap(&mut *guard);
                page.init(pid);
                page.set_lsn(lsn);
            }
            drop(guard);
            txn_mgr.flush_wal()?;
            bpm.flush_page(pid)?;
        }

        let catalog = Self {
            inner: RwLock::new(CatalogInner {
                tables: HashMap::new(),
                next_table_id: 1,
            }),
        };
        catalog.reload(bpm)?;
        Ok(catalog)
    }

    /// Rebuilds the in-memory catalog cache by scanning the catalog page chain.
    // What to do: Synchronize the in-memory `tables` map and `next_table_id` with the on-disk catalog pages.
    // What it's doing: Walks linked catalog pages starting at Page 0, decodes each live slot, resolves each table's `last_page_id`, and replaces `inner.tables`.
    pub fn reload(&self, bpm: &BufferPoolManager) -> Result<()> {
        let mut tables = HashMap::new();
        let mut max_id = 0u32;

        let mut cur_page_id = CATALOG_ROOT_PAGE;
        while cur_page_id.is_valid() {
            let (slot_count, next_page_id, entries) = {
                let guard = bpm.fetch_page_read(cur_page_id)?;
                let page = SlottedPage::wrap(&*guard);
                let count = page.slot_count();
                let next = page.next_page_id();
                let mut rows = Vec::new();
                for idx in 0..count {
                    let slot_id = SlotId(idx);
                    if let Some(bytes) = page.get(slot_id)? {
                        rows.push((slot_id, bytes.to_vec()));
                    }
                }
                (count, next, rows)
            };
            let _ = slot_count;

            for (slot_id, bytes) in entries {
                let row_id = RowId::new(cur_page_id, slot_id);
                let mut info = codec::decode_table_entry(&bytes, row_id)?;
                info.last_page_id = Self::find_last_heap_page(bpm, info.first_page_id)?;
                max_id = max_id.max(info.id.0);
                tables.insert(info.name.to_lowercase(), info);
            }

            cur_page_id = next_page_id;
        }

        let mut inner = self.inner.write();
        inner.tables = tables;
        inner.next_table_id = max_id + 1;
        Ok(())
    }

    // What to do: Locate the tail page of a table's singly-linked heap page chain.
    // What it's doing: Follows `next_page_id()` from `first` until reaching `PageId::INVALID`, returning that final PageId.
    fn find_last_heap_page(bpm: &BufferPoolManager, first: PageId) -> Result<PageId> {
        if !first.is_valid() {
            return Ok(PageId::INVALID);
        }
        let mut cur = first;
        loop {
            let guard = bpm.fetch_page_read(cur)?;
            let page = SlottedPage::wrap(&*guard);
            let next = page.next_page_id();
            if !next.is_valid() {
                return Ok(cur);
            }
            cur = next;
        }
    }

    pub fn get_table(&self, name: &str) -> Result<TableInfo> {
        let inner = self.inner.read();
        inner
            .tables
            .get(&name.to_lowercase())
            .cloned()
            .ok_or_else(|| DbError::TableNotFound(name.to_string()))
    }

    pub fn list_tables(&self) -> Vec<TableInfo> {
        let inner = self.inner.read();
        let mut list: Vec<_> = inner.tables.values().cloned().collect();
        list.sort_by_key(|t| t.id.0);
        list
    }

    pub fn update_last_page(&self, name: &str, last_page_id: PageId) {
        let mut inner = self.inner.write();
        if let Some(info) = inner.tables.get_mut(&name.to_lowercase()) {
            info.last_page_id = last_page_id;
        }
    }

    // What to do: Create a new table on disk and register it in the catalog.
    // What it's doing: Checks uniqueness (case-insensitive), allocates+inits+WAL-logs its first heap page, writes the catalog row, and inserts into the in-memory cache.
    pub fn create_table(
        &self,
        txn_id: TxnId,
        name: &str,
        schema: Schema,
        bpm: &BufferPoolManager,
        txn_mgr: &TransactionManager,
    ) -> Result<TableInfo> {
        let key = name.to_lowercase();
        let table_id = {
            let inner = self.inner.read();
            if inner.tables.contains_key(&key) {
                return Err(DbError::TableAlreadyExists(name.to_string()));
            }
            TableId(inner.next_table_id)
        };

        // Allocate the initial heap page for this table.
        let (first_page_id, mut heap_guard) = bpm.new_page()?;
        let init_lsn = txn_mgr.log_page_init(txn_id, first_page_id)?;
        {
            let mut heap_page = SlottedPage::wrap(&mut *heap_guard);
            heap_page.init(first_page_id);
            heap_page.set_lsn(init_lsn);
        }
        drop(heap_guard);

        let entry_bytes = codec::encode_table_entry(table_id, name, &schema, first_page_id)?;
        let catalog_row_id = self.insert_catalog_entry(txn_id, &entry_bytes, bpm, txn_mgr)?;

        let info = TableInfo {
            id: table_id,
            name: name.to_string(),
            schema,
            first_page_id,
            last_page_id: first_page_id,
            catalog_row_id,
        };

        let mut inner = self.inner.write();
        inner.next_table_id = inner.next_table_id.max(table_id.0 + 1);
        inner.tables.insert(key, info.clone());
        Ok(info)
    }

    // What to do: Remove a table from the catalog on disk and in memory.
    // What it's doing: Fetches the catalog row by `catalog_row_id`, logs a WAL Delete, deletes the slot on the catalog page, and removes the entry from `inner.tables`.
    pub fn drop_table(
        &self,
        txn_id: TxnId,
        name: &str,
        bpm: &BufferPoolManager,
        txn_mgr: &TransactionManager,
    ) -> Result<TableInfo> {
        let key = name.to_lowercase();
        let info = {
            let inner = self.inner.read();
            inner
                .tables
                .get(&key)
                .cloned()
                .ok_or_else(|| DbError::TableNotFound(name.to_string()))?
        };

        let row_id = info.catalog_row_id;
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
        drop(guard);

        self.inner.write().tables.remove(&key);
        Ok(info)
    }

    // What to do: Persist an encoded table entry into the catalog's slotted page chain, allocating an overflow page if full.
    // What it's doing: Walks from Page 0 trying `page.insert`; if no page fits, allocates+inits a new page, inserts there, and WAL-logs+links it from the last catalog page.
    fn insert_catalog_entry(
        &self,
        txn_id: TxnId,
        entry_bytes: &[u8],
        bpm: &BufferPoolManager,
        txn_mgr: &TransactionManager,
    ) -> Result<RowId> {
        let mut cur_page_id = CATALOG_ROOT_PAGE;
        loop {
            let next_page_id = {
                let mut guard = bpm.fetch_page_write(cur_page_id)?;
                let mut page = SlottedPage::wrap(&mut *guard);
                match page.insert(entry_bytes) {
                    Ok(slot_id) => {
                        let row_id = RowId::new(cur_page_id, slot_id);
                        let lsn = txn_mgr.log_insert(txn_id, row_id, entry_bytes.to_vec())?;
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

            // Overflow catalog page needed.
            let (new_page_id, mut new_guard) = bpm.new_page()?;
            let init_lsn = txn_mgr.log_page_init(txn_id, new_page_id)?;
            let mut new_page = SlottedPage::wrap(&mut *new_guard);
            new_page.init(new_page_id);
            new_page.set_lsn(init_lsn);
            let slot_id = new_page.insert(entry_bytes)?;
            let row_id = RowId::new(new_page_id, slot_id);
            let ins_lsn = txn_mgr.log_insert(txn_id, row_id, entry_bytes.to_vec())?;
            new_page.set_lsn(ins_lsn);
            drop(new_guard);

            let mut prev_guard = bpm.fetch_page_write(cur_page_id)?;
            let link_lsn = txn_mgr.log_link_page(txn_id, cur_page_id, new_page_id)?;
            let mut prev_page = SlottedPage::wrap(&mut *prev_guard);
            prev_page.set_next_page_id(new_page_id);
            prev_page.set_lsn(link_lsn);

            return Ok(row_id);
        }
    }
}
