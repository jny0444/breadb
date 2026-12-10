use crate::record::{LogPayload, WalRecord};
use breadb_core::{DbError, Lsn, Result, TxnId};
use parking_lot::Mutex;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

struct WalInner {
    file: File,
    buffer: Vec<u8>,
    next_lsn: Lsn,
    // the last lsn which has been written
    flushed_lsn: Lsn,
}

/// Manages appending, flushing (`fsync`), and recovering records from the WAL file.
pub struct WalManager {
    path: PathBuf,
    inner: Mutex<WalInner>,
}

impl WalManager {
    /// Opens or creates a WAL file at `path`, scanning existing records to initialize `next_lsn`.
    // What to do: Open the WAL file, strip any torn tail, and initialize `next_lsn` and `flushed_lsn` from existing records.
    // What it's doing: Reads whole file, calls `scan_buffer`, truncates file to `valid_offset` if smaller, and sets `next_lsn = last_lsn + 1`.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path_buf = path.as_ref().to_path_buf();
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path_buf)?;

        let mut raw = Vec::new();
        file.read_to_end(&mut raw)?;

        let (records, valid_offset) = Self::scan_buffer(&raw)?;

        // Truncate any incomplete/corrupted torn write at the tail of the log
        if valid_offset < raw.len() {
            file.set_len(valid_offset as u64)?;
            file.seek(SeekFrom::End(0))?;
        }

        let last_lsn = records.last().map(|r| r.lsn).unwrap_or(Lsn::INVALID);
        let next_lsn = last_lsn.next();

        Ok(Self {
            path: path_buf,
            inner: Mutex::new(WalInner {
                file,
                buffer: Vec::with_capacity(64 * 1024),
                next_lsn,
                flushed_lsn: last_lsn,
            }),
        })
    }

    /// Appends a new record to the in-memory log buffer and returns its assigned LSN.
    // What to do: Assign a monotonic LSN to `payload` and queue its encoded record in the WAL write buffer.
    // What it's doing: Locks `inner`, increments `next_lsn`, encodes `WalRecord`, and appends bytes to `guard.buffer` (not yet flushed to disk).
    pub fn append(&self, txn_id: TxnId, payload: LogPayload) -> Result<Lsn> {
        let mut guard = self.inner.lock();
        let lsn = guard.next_lsn;
        guard.next_lsn = lsn.next();

        let record = WalRecord::new(lsn, txn_id, payload);
        let encoded = record.encode()?;
        guard.buffer.extend_from_slice(&encoded);

        Ok(lsn)
    }

    /// Flushes all buffered log records up to at least `target_lsn` to disk (`fsync`).
    /// Enforces the WAL rule: `flushed_lsn >= page_lsn` before a dirty page can be evicted.
    // What to do: Guarantee records with LSN <= `target_lsn` are durable on disk.
    // What it's doing: Skips I/O if `flushed_lsn >= target_lsn` and buffer is empty; otherwise writes entire buffer, fsyncs, and updates `flushed_lsn = next_lsn - 1`.
    pub fn flush_up_to(&self, target_lsn: Lsn) -> Result<()> {
        let mut guard = self.inner.lock();
        if guard.flushed_lsn >= target_lsn && guard.buffer.is_empty() {
            return Ok(());
        }

        if !guard.buffer.is_empty() {
            let bytes = std::mem::take(&mut guard.buffer);
            guard.file.write_all(&bytes)?;
            guard.file.sync_all()?;
        }

        // All records assigned prior to `next_lsn` are now durable on disk
        guard.flushed_lsn = Lsn(guard.next_lsn.0.saturating_sub(1));
        Ok(())
    }

    /// Forces an immediate flush of all buffered WAL records to disk.
    // What to do: Flush and fsync all WAL records appended so far.
    // What it's doing: Reads `next_lsn - 1` under lock, drops lock, and delegates to `flush_up_to`.
    pub fn flush(&self) -> Result<()> {
        let target = {
            let guard = self.inner.lock();
            Lsn(guard.next_lsn.0.saturating_sub(1))
        };
        self.flush_up_to(target)
    }

    pub fn flushed_lsn(&self) -> Lsn {
        self.inner.lock().flushed_lsn
    }

    /// Ensures future LSN assignments start at least at `min_next`.
    pub fn ensure_next_lsn_at_least(&self, min_next: Lsn) {
        let mut guard = self.inner.lock();
        if guard.next_lsn < min_next {
            guard.next_lsn = min_next;
        }
    }

    /// Reads and validates all intact WAL records from disk for crash recovery.
    // What to do: Load and decode every valid WAL record currently persisted in the WAL file.
    // What it's doing: Opens a fresh File handle to `self.path`, reads all bytes, and runs `scan_buffer` (excluding unflushed in-memory buffer).
    pub fn read_all_records(&self) -> Result<Vec<WalRecord>> {
        let mut file = File::open(&self.path)?;
        let mut raw = Vec::new();
        file.read_to_end(&mut raw)?;
        let (records, _) = Self::scan_buffer(&raw)?;
        Ok(records)
    }

    /// Truncates the WAL file after a clean checkpoint when all dirty pages are on disk.
    // What to do: Reset the WAL file and in-memory buffer to empty once a checkpoint makes old log records unneeded.
    // What it's doing: Clears `buffer`, truncates file length to 0, seeks to start, and fsyncs (keeping `next_lsn`/`flushed_lsn` monotonic).
    pub fn truncate(&self) -> Result<()> {
        let mut guard = self.inner.lock();
        guard.buffer.clear();
        guard.file.set_len(0)?;
        guard.file.seek(SeekFrom::Start(0))?;
        guard.file.sync_all()?;
        Ok(())
    }

    // What to do: Decode sequential valid WAL records from `buf` and return the byte offset where valid records end.
    // What it's doing: Loops `WalRecord::decode_next`, stops cleanly on `Ok(None)` or tail `Corruption` after `offset > 0`, and propagates `offset == 0` errors.
    fn scan_buffer(buf: &[u8]) -> Result<(Vec<WalRecord>, usize)> {
        let mut records = Vec::new();
        let mut offset = 0;

        while offset < buf.len() {
            match WalRecord::decode_next(&buf[offset..]) {
                Ok(Some((record, consumed))) => {
                    records.push(record);
                    offset += consumed;
                }
                Ok(None) => {
                    // Partial record at EOF (crash mid-write) -> stop cleanly at `offset`
                    break;
                }
                Err(DbError::Corruption(_)) if offset > 0 => {
                    // Corrupted tail record after valid prefix -> stop at last valid boundary
                    break;
                }
                Err(e) => return Err(e),
            }
        }

        Ok((records, offset))
    }
}
