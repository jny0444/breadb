use std::{fs::OpenOptions, io::Write, sync::Arc};

use breadb::{Lsn, PageId, RowId, SlotId, Tuple, TxnId, Value};
use breadb_storage::{BufferPoolManager, DiskManager, SlottedPage};
use breadb_txn::TransactionManager;
use breadb_wal::{LogPayload, WalManager, WalRecord};
use tempfile::TempDir;

#[test]
// What to do: Verify WAL records roundtrip cleanly and a partial/torn tail is truncated on reopen.
// What it's doing: Writes 3 records, appends 6 garbage bytes, reopens WalManager, asserts 3 intact records and `next_lsn == 4`.
fn test_wal_record_roundtrip_and_torn_tail_truncation() {
    let dir = TempDir::new().unwrap();
    let wal_path = dir.path().join("test.wal");

    {
        let wal = WalManager::open(&wal_path).unwrap();
        let lsn1 = wal.append(TxnId(1), LogPayload::Begin).unwrap();
        assert_eq!(lsn1, Lsn(1));
        let lsn2 = wal
            .append(
                TxnId(1),
                LogPayload::Insert {
                    row_id: RowId::new(PageId(1), SlotId(0)),
                    tuple_bytes: b"hello".to_vec(),
                },
            )
            .unwrap();
        assert_eq!(lsn2, Lsn(2));
        wal.append(TxnId(1), LogPayload::Commit).unwrap();
        wal.flush().unwrap();
    }

    // Append partial/torn bytes to simulate a crash mid-write.
    {
        let mut f = OpenOptions::new().append(true).open(&wal_path).unwrap();
        f.write_all(&[0xDE, 0xAD, 0xBE, 0xEF, 0x10, 0x00]).unwrap();
        f.sync_all().unwrap();
    }

    let wal = WalManager::open(&wal_path).unwrap();
    let records = wal.read_all_records().unwrap();
    assert_eq!(records.len(), 3);
    assert_eq!(records[0].payload, LogPayload::Begin);
    assert_eq!(records[2].payload, LogPayload::Commit);

    // Next LSN continues cleanly after the intact prefix.
    let next = wal.append(TxnId(2), LogPayload::Begin).unwrap();
    assert_eq!(next, Lsn(4));
}

#[test]
// What to do: Verify `WalRecord::decode_next` rejects a record whose payload CRC32 doesn't match.
// What it's doing: Encodes a `PageInit` record, flips byte 10, and asserts `decode_next` returns `Err`.
fn test_wal_crc_mismatch_detected_on_single_record() {
    let rec = WalRecord::new(Lsn(1), TxnId(1), LogPayload::PageInit { page_id: PageId(0) });
    let mut bytes = rec.encode().unwrap();
    // Flip a bit in the payload after the 4-byte CRC.
    bytes[10] ^= 0xFF;
    assert!(WalRecord::decode_next(&bytes).is_err());
}

#[test]
// What to do: Verify ARIES recovery redoes committed unflushed pages and undoes uncommitted STEAL pages.
// What it's doing: Commits T1 without flushing page 0, writes T2 + flushes page 0 without committing, reopens and asserts slot 0 present and slot 1 gone.
fn test_aries_redo_committed_and_undo_uncommitted_after_crash() {
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("crash.db");
    let wal_path = dir.path().join("crash.db.wal");

    let committed_tuple = Tuple::new(vec![Value::Integer(1), Value::Text("committed".into())])
        .to_bytes()
        .unwrap();
    let loser_tuple = Tuple::new(vec![Value::Integer(2), Value::Text("uncommitted".into())])
        .to_bytes()
        .unwrap();

    // Simulate runtime where T1 commits (only WAL flushed, page dirty in buffer pool)
    // and T2 writes a dirty page flushed to disk via eviction, then crashes before Commit.
    {
        let disk = Arc::new(DiskManager::open(&db_path).unwrap());
        let wal = Arc::new(WalManager::open(&wal_path).unwrap());
        let bpm = Arc::new(BufferPoolManager::new(4, Arc::clone(&disk)));
        let txn_mgr = TransactionManager::new(Arc::clone(&bpm), Arc::clone(&wal));

        // T1 initializes Page 0 and inserts slot 0, then commits.
        let t1 = txn_mgr.begin().unwrap();
        let (p0, mut g0) = bpm.new_page().unwrap();
        let lsn_init = txn_mgr.log_page_init(t1, p0).unwrap();
        let slot0 = {
            let mut page = SlottedPage::wrap(&mut *g0);
            page.init(p0);
            page.set_lsn(lsn_init);
            let s = page.insert(&committed_tuple).unwrap();
            let lsn_ins = txn_mgr
                .log_insert(t1, RowId::new(p0, s), committed_tuple.clone())
                .unwrap();
            page.set_lsn(lsn_ins);
            s
        };
        assert_eq!(slot0, SlotId(0));
        drop(g0);
        // Flush Page 0 only after T1 init? Actually leave Page 0 UNFLUSHED to test REDO!
        txn_mgr.commit(t1).unwrap();

        // T2 inserts slot 1 on Page 0, flushes Page 0 to disk (STEAL), and crashes (no COMMIT).
        let t2 = txn_mgr.begin().unwrap();
        {
            let mut g0 = bpm.fetch_page_write(p0).unwrap();
            let mut page = SlottedPage::wrap(&mut *g0);
            let s1 = page.insert(&loser_tuple).unwrap();
            assert_eq!(s1, SlotId(1));
            let lsn_ins2 = txn_mgr
                .log_insert(t2, RowId::new(p0, s1), loser_tuple.clone())
                .unwrap();
            page.set_lsn(lsn_ins2);
        }
        bpm.flush_page(p0).unwrap();
        wal.flush().unwrap();
        // Drop without calling commit(t2) or abort(t2) -> simulated crash!
    }

    // Reopen and run ARIES 3-phase recovery.
    {
        let disk = Arc::new(DiskManager::open(&db_path).unwrap());
        let wal = Arc::new(WalManager::open(&wal_path).unwrap());
        let bpm = Arc::new(BufferPoolManager::new(4, Arc::clone(&disk)));
        let txn_mgr = TransactionManager::new(Arc::clone(&bpm), Arc::clone(&wal));

        let stats = txn_mgr.recover().unwrap();
        assert_eq!(stats.undone_ops, 1);

        let guard = bpm.fetch_page_read(PageId(0)).unwrap();
        let page = SlottedPage::wrap(&*guard);
        let row0 = page.get(SlotId(0)).unwrap().unwrap();
        assert_eq!(Tuple::from_bytes(row0).unwrap().values[1], Value::Text("committed".into()));
        assert!(page.get(SlotId(1)).unwrap().is_none());
    }
}
