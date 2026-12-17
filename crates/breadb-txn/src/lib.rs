pub mod lock;
pub mod recovery;

use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use breadb_core::{DbError, Lsn, PageId, Result, RowId, TableId, TxnId};
use breadb_storage::{BufferPoolManager, SlottedPage};
use breadb_wal::{LogPayload, WalManager, WalRecord};
use parking_lot::Mutex;

pub use lock::{LockManager, LockMode};
pub use recovery::{RecoveryStats, recover_from_wal};

struct ActiveTxn {
    undo_log: Vec<WalRecord>,
    touched_pages: HashSet<PageId>,
}

struct TxnState {
    next_txn_id: u64,
    active: HashMap<TxnId, ActiveTxn>,
}

/// Coordinates transaction lifecycles, WAL logging, locking, and crash recovery.
pub struct TransactionManager {
    bpm: Arc<BufferPoolManager>,
    wal: Arc<WalManager>,
    locks: LockManager,
    state: Mutex<TxnState>,
}

impl TransactionManager {
    pub fn new(bpm: Arc<BufferPoolManager>, wal: Arc<WalManager>) -> Self {
        Self {
            bpm,
            wal,
            locks: LockManager::new(),
            state: Mutex::new(TxnState {
                next_txn_id: 1,
                active: HashMap::new(),
            }),
        }
    }

    /// Runs crash recovery on startup and advances `next_txn_id` past recovered transactions.
    // What to do: Recover database consistency from WAL on startup and keep future TxnIds monotonic.
    // What it's doing: Calls `recover_from_wal` and advances `state.next_txn_id` to `stats.max_txn_id + 1` if needed.
    pub fn recover(&self) -> Result<RecoveryStats> {
        let stats = recover_from_wal(&self.bpm, &self.wal)?;
        let mut state = self.state.lock();
        if stats.max_txn_id >= state.next_txn_id {
            state.next_txn_id = stats.max_txn_id + 1;
        }
        Ok(stats)
    }

    // What to do: Start a new active transaction, allocate its TxnId, and log a Begin record.
    // What it's doing: Registers empty undo_log/touched_pages under `state.active` and appends `LogPayload::Begin` to the WAL buffer.
    pub fn begin(&self) -> Result<TxnId> {
        let txn_id = {
            let mut state = self.state.lock();
            let id = TxnId(state.next_txn_id);
            state.next_txn_id += 1;
            state.active.insert(
                id,
                ActiveTxn {
                    undo_log: Vec::new(),
                    touched_pages: HashSet::new(),
                },
            );
            id
        };
        self.wal.append(txn_id, LogPayload::Begin)?;
        Ok(txn_id)
    }

    pub fn acquire_lock(&self, txn_id: TxnId, table_id: TableId, mode: LockMode) -> Result<()> {
        self.locks.acquire(txn_id, table_id, mode)
    }

    pub fn log_page_init(&self, txn_id: TxnId, page_id: PageId) -> Result<Lsn> {
        self.record_payload(txn_id, LogPayload::PageInit { page_id }, Some(page_id))
    }

    pub fn log_link_page(&self, txn_id: TxnId, page_id: PageId, next_page_id: PageId) -> Result<Lsn> {
        self.record_payload(
            txn_id,
            LogPayload::LinkPage {
                page_id,
                next_page_id,
            },
            Some(page_id),
        )
    }

    pub fn log_insert(&self, txn_id: TxnId, row_id: RowId, tuple_bytes: Vec<u8>) -> Result<Lsn> {
        let page_id = row_id.page_id;
        self.record_payload(
            txn_id,
            LogPayload::Insert {
                row_id,
                tuple_bytes,
            },
            Some(page_id),
        )
    }

    pub fn log_delete(&self, txn_id: TxnId, row_id: RowId, old_tuple_bytes: Vec<u8>) -> Result<Lsn> {
        let page_id = row_id.page_id;
        self.record_payload(
            txn_id,
            LogPayload::Delete {
                row_id,
                old_tuple_bytes,
            },
            Some(page_id),
        )
    }

    // What to do: Append a WAL record for an operation and track undo/page metadata for active transactions.
    // What it's doing: Appends to WAL first to get `lsn`; for active txns, pushes Insert/Delete into `undo_log` and records `page_id` in `touched_pages`.
    fn record_payload(
        &self,
        txn_id: TxnId,
        payload: LogPayload,
        page_id: Option<PageId>,
    ) -> Result<Lsn> {
        let lsn = self.wal.append(txn_id, payload.clone())?;
        if txn_id != TxnId::INVALID {
            let mut state = self.state.lock();
            if let Some(active) = state.active.get_mut(&txn_id) {
                if matches!(
                    payload,
                    LogPayload::Insert { .. } | LogPayload::Delete { .. }
                ) {
                    active.undo_log.push(WalRecord::new(lsn, txn_id, payload));
                }
                if let Some(pid) = page_id {
                    active.touched_pages.insert(pid);
                }
            }
        }
        Ok(lsn)
    }

    pub fn commit(&self, txn_id: TxnId) -> Result<()> {
        if !self.state.lock().active.contains_key(&txn_id) {
            return Err(DbError::TransactionAborted(
                txn_id,
                "Transaction is not active".into(),
            ));
        }

        let commit_lsn = self.wal.append(txn_id, LogPayload::Commit)?;
        self.wal.flush_up_to(commit_lsn)?;
        self.state.lock().active.remove(&txn_id);
        self.locks.release_all(txn_id);
        Ok(())
    }

    // What to do: Roll back an active transaction's changes, persist an Abort record, and release locks.
    // What it's doing: Removes from `active`, replays `undo_log` in reverse, appends `Abort`, stamps `abort_lsn` + flushes touched pages, flushes WAL, and releases locks.
    pub fn abort(&self, txn_id: TxnId) -> Result<()> {
        let active = {
            let mut state = self.state.lock();
            state.active.remove(&txn_id)
        }
        .ok_or_else(|| {
            DbError::TransactionAborted(txn_id, "Transaction is not active".into())
        })?;

        for rec in active.undo_log.iter().rev() {
            recovery::apply_undo_record(&self.bpm, rec)?;
        }

        let abort_lsn = self.wal.append(txn_id, LogPayload::Abort)?;
        for page_id in active.touched_pages {
            {
                let mut guard = self.bpm.fetch_page_write(page_id)?;
                let mut page = SlottedPage::wrap(&mut *guard);
                page.set_lsn(abort_lsn);
            }
            self.bpm.flush_page(page_id)?;
        }

        self.wal.flush_up_to(abort_lsn)?;
        self.locks.release_all(txn_id);
        Ok(())
    }

    /// Writes a checkpoint, flushes all dirty buffer pool pages, and truncates
    /// the WAL if no transactions are currently active.
    // What to do: Persist a clean recovery boundary by flushing dirty pages and reclaiming WAL space when idle.
    // What it's doing: Holds `state` lock, logs & fsyncs `Checkpoint`, flushes all dirty buffer pages, and truncates the WAL iff `active` is empty.
    pub fn checkpoint(&self) -> Result<()> {
        let _state = self.state.lock();
        let lsn = self.wal.append(TxnId::INVALID, LogPayload::Checkpoint)?;
        self.wal.flush_up_to(lsn)?;
        self.bpm.flush_all()?;
        if _state.active.is_empty() {
            self.wal.truncate()?;
        }
        Ok(())
    }

    pub fn is_active(&self, txn_id: TxnId) -> bool {
        self.state.lock().active.contains_key(&txn_id)
    }

    pub fn flush_wal(&self) -> Result<()> {
        self.wal.flush()
    }
}
