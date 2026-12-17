use std::collections::HashMap;

use breadb_core::{DbError, Result, TableId, TxnId};
use parking_lot::Mutex;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockMode {
    Shared,
    Exclusive,
}

#[derive(Default)]
struct TableLockState {
    holders: HashMap<TxnId, LockMode>,
}

/// Table-level Two-Phase Locking (No-Wait) lock manager.
///
/// Uses a fail-fast conflict policy (`DbError::Deadlock`) so neither
/// single-threaded interleaved transactions nor concurrent sessions can hang.
#[derive(Default)]
pub struct LockManager {
    tables: Mutex<HashMap<TableId, TableLockState>>,
}

impl LockManager {
    pub fn new() -> Self {
        Self::default()
    }

    // What to do: Acquire a Shared or Exclusive table lock for `txn_id` using a No-Wait deadlock policy.
    // What it's doing: Reuses existing lock if sufficient, upgrades Shared->Exclusive only if sole holder, and errors `Deadlock` immediately on any conflict.
    pub fn acquire(&self, txn_id: TxnId, table_id: TableId, mode: LockMode) -> Result<()> {
        let mut tables = self.tables.lock();
        let entry = tables.entry(table_id).or_default();

        match entry.holders.get(&txn_id).copied() {
            Some(LockMode::Exclusive) => Ok(()),
            Some(LockMode::Shared) if mode == LockMode::Shared => Ok(()),
            Some(LockMode::Shared) => {
                // Lock upgrade is safe only if no other transaction holds a lock.
                let has_other = entry.holders.keys().any(|&id| id != txn_id);
                if has_other {
                    Err(DbError::Deadlock(txn_id))
                } else {
                    entry.holders.insert(txn_id, LockMode::Exclusive);
                    Ok(())
                }
            }
            None => {
                let conflict = match mode {
                    LockMode::Shared => entry.holders.values().any(|&m| m == LockMode::Exclusive),
                    LockMode::Exclusive => !entry.holders.is_empty(),
                };
                if conflict {
                    Err(DbError::Deadlock(txn_id))
                } else {
                    entry.holders.insert(txn_id, mode);
                    Ok(())
                }
            }
        }
    }

    // What to do: Release all table locks held by `txn_id` upon commit or abort.
    // What it's doing: Removes `txn_id` from each table's `holders` map and prunes table entries that become empty.
    pub fn release_all(&self, txn_id: TxnId) {
        let mut tables = self.tables.lock();
        tables.retain(|_, state| {
            state.holders.remove(&txn_id);
            !state.holders.is_empty()
        });
    }
}
