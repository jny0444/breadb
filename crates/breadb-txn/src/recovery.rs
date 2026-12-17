use std::collections::HashSet;

use breadb_core::{Lsn, PageId, Result, TxnId};
use breadb_storage::{BufferPoolManager, SlottedPage};
use breadb_wal::{LogPayload, WalManager, WalRecord};

/// Summary of work performed during WAL crash recovery.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct RecoveryStats {
    pub records_scanned: usize,
    pub redone_ops: usize,
    pub undone_ops: usize,
    pub max_txn_id: u64,
}

/// Executes ARIES-style 3-phase crash recovery (Analysis -> Redo -> Undo).
// What to do: Restore the database to committed state on startup by redoing logged updates and undoing incomplete transactions.
// What it's doing: Scans WAL to find loser txns (no Commit/Abort), replays all redoable ops where `page.lsn < rec.lsn`, undoes loser ops in reverse, logs Abort, flushes pages/WAL, and syncs next_lsn.
pub fn recover_from_wal(bpm: &BufferPoolManager, wal: &WalManager) -> Result<RecoveryStats> {
    let records = wal.read_all_records()?;
    let mut stats = RecoveryStats {
        records_scanned: records.len(),
        ..Default::default()
    };

    if records.is_empty() {
        ensure_monotonic_lsn(bpm, wal)?;
        return Ok(stats);
    }

    // 1. Analysis: identify loser transactions (started/active without Commit or Abort).
    let mut active_txns: HashSet<TxnId> = HashSet::new();
    for rec in &records {
        stats.max_txn_id = stats.max_txn_id.max(rec.txn_id.0);
        if rec.txn_id == TxnId::INVALID {
            continue;
        }
        match rec.payload {
            LogPayload::Begin => {
                active_txns.insert(rec.txn_id);
            }
            LogPayload::Commit | LogPayload::Abort => {
                active_txns.remove(&rec.txn_id);
            }
            LogPayload::Checkpoint
            | LogPayload::PageInit { .. }
            | LogPayload::LinkPage { .. }
            | LogPayload::Insert { .. }
            | LogPayload::Delete { .. } => {
                active_txns.insert(rec.txn_id);
            }
        }
    }

    // 2. Redo: replay physiological operations whose LSN is newer than page.lsn().
    for rec in &records {
        if apply_redo_record(bpm, rec)? {
            stats.redone_ops += 1;
        }
    }

    // 3. Undo: walk backwards and invert uncommitted loser transactions' mutations.
    if !active_txns.is_empty() {
        for rec in records.iter().rev() {
            if !active_txns.contains(&rec.txn_id) {
                continue;
            }
            if apply_undo_record(bpm, rec)? {
                stats.undone_ops += 1;
            }
        }

        let mut losers: Vec<TxnId> = active_txns.into_iter().collect();
        losers.sort_by_key(|t| t.0);
        for txn_id in losers {
            wal.append(txn_id, LogPayload::Abort)?;
        }
    }

    bpm.flush_all()?;
    ensure_monotonic_lsn(bpm, wal)?;
    wal.flush()?;
    Ok(stats)
}

// What to do: Prevent newly assigned WAL LSNs from ever falling behind LSNs already persisted on data pages.
// What it's doing: Scans all pages' headers for the highest `page.lsn()` and bumps `wal.next_lsn` to at least `max_page_lsn.next()`.
fn ensure_monotonic_lsn(bpm: &BufferPoolManager, wal: &WalManager) -> Result<()> {
    let mut max_page_lsn = Lsn::INVALID;
    for idx in 0..bpm.num_pages() {
        let guard = bpm.fetch_page_read(PageId(idx))?;
        let page = SlottedPage::wrap(&*guard);
        if page.lsn() > max_page_lsn {
            max_page_lsn = page.lsn();
        }
    }
    wal.ensure_next_lsn_at_least(max_page_lsn.next());
    Ok(())
}

// What to do: Idempotently redo a single physical/physiological WAL record if the target page hasn't already applied it.
// What it's doing: Fetches page (calling `ensure_page` for PageInit/LinkPage), skips if `page.lsn >= rec.lsn`, else applies the op and sets `page.lsn = rec.lsn`.
fn apply_redo_record(bpm: &BufferPoolManager, rec: &WalRecord) -> Result<bool> {
    match &rec.payload {
        LogPayload::PageInit { page_id } => {
            bpm.ensure_page(*page_id)?;
            let mut guard = bpm.fetch_page_write(*page_id)?;
            let mut page = SlottedPage::wrap(&mut *guard);
            if page.lsn() < rec.lsn {
                page.init(*page_id);
                page.set_lsn(rec.lsn);
                return Ok(true);
            }
            Ok(false)
        }
        LogPayload::LinkPage {
            page_id,
            next_page_id,
        } => {
            bpm.ensure_page(*page_id)?;
            let mut guard = bpm.fetch_page_write(*page_id)?;
            let mut page = SlottedPage::wrap(&mut *guard);
            if page.lsn() < rec.lsn {
                page.set_next_page_id(*next_page_id);
                page.set_lsn(rec.lsn);
                return Ok(true);
            }
            Ok(false)
        }
        LogPayload::Insert {
            row_id,
            tuple_bytes,
        } => {
            let mut guard = bpm.fetch_page_write(row_id.page_id)?;
            let mut page = SlottedPage::wrap(&mut *guard);
            if page.lsn() < rec.lsn {
                page.insert_at(row_id.slot_id, tuple_bytes)?;
                page.set_lsn(rec.lsn);
                return Ok(true);
            }
            Ok(false)
        }
        LogPayload::Delete { row_id, .. } => {
            let mut guard = bpm.fetch_page_write(row_id.page_id)?;
            let mut page = SlottedPage::wrap(&mut *guard);
            if page.lsn() < rec.lsn {
                page.delete_if_present(row_id.slot_id)?;
                page.set_lsn(rec.lsn);
                return Ok(true);
            }
            Ok(false)
        }
        LogPayload::Begin | LogPayload::Commit | LogPayload::Abort | LogPayload::Checkpoint => {
            Ok(false)
        }
    }
}

// What to do: Invert a single data-modification WAL record (Insert -> delete slot; Delete -> restore tuple at slot) during rollback/undo.
// What it's doing: Calls `delete_if_present` for Insert or `insert_at` (if slot is None) for Delete without modifying `page.lsn`; ignores non-tuple records.
pub(crate) fn apply_undo_record(bpm: &BufferPoolManager, rec: &WalRecord) -> Result<bool> {
    match &rec.payload {
        LogPayload::Insert { row_id, .. } => {
            let mut guard = bpm.fetch_page_write(row_id.page_id)?;
            let mut page = SlottedPage::wrap(&mut *guard);
            page.delete_if_present(row_id.slot_id)
        }
        LogPayload::Delete {
            row_id,
            old_tuple_bytes,
        } => {
            let mut guard = bpm.fetch_page_write(row_id.page_id)?;
            let mut page = SlottedPage::wrap(&mut *guard);
            if page.get(row_id.slot_id)?.is_none() {
                page.insert_at(row_id.slot_id, old_tuple_bytes)?;
                Ok(true)
            } else {
                Ok(false)
            }
        }
        LogPayload::Begin
        | LogPayload::Commit
        | LogPayload::Abort
        | LogPayload::Checkpoint
        | LogPayload::PageInit { .. }
        | LogPayload::LinkPage { .. } => Ok(false),
    }
}
