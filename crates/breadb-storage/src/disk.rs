use std::{
    fs::{File, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    path::Path,
};

use breadb_core::{DbError, PAGE_SIZE, PageId, Result};
use parking_lot::Mutex;

struct DiskInner {
    file: File,
    num_pages: u32,
}

pub struct DiskManager {
    inner: Mutex<DiskInner>,
}

impl DiskManager {
    // What to do: Open or create a page-aligned database file and track its initial page count.
    // What it's doing: Opens with read/write/create, rejects file sizes not divisible by PAGE_SIZE as Corruption, and computes `num_pages`.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;

        let file_len = file.metadata()?.len();
        if file_len % (PAGE_SIZE as u64) != 0 {
            return Err(DbError::Corruption(format!(
                "Database file size ({file_len} bytes) is not a multiple of PAGE_SIZE ({PAGE_SIZE})"
            )));
        }

        let num_pages = (file_len / (PAGE_SIZE as u64)) as u32;
        Ok(Self {
            inner: Mutex::new(DiskInner { file, num_pages }),
        })
    }

    // What to do: Append a new zero-initialized page to the database file and return its PageId.
    // What it's doing: Locks `inner`, seeks to `num_pages * PAGE_SIZE`, writes a zeroed page, flushes, and increments `num_pages`.
    pub fn allocate_page(&self) -> Result<PageId> {
        let mut guard = self.inner.lock();
        let page_id = PageId(guard.num_pages);
        let offset = u64::from(page_id.0) * (PAGE_SIZE as u64); // from the start of the file in bytes

        guard.file.seek(SeekFrom::Start(offset))?;
        guard.file.write_all(&[0u8; PAGE_SIZE])?;
        guard.file.flush()?;

        guard.num_pages += 1;
        Ok(page_id)
    }

    // What to do: Read an existing page's bytes from disk into `buf`.
    // What it's doing: Checks `page_id.0 < num_pages` (else PageNotFound), seeks to its byte offset, and calls `read_exact`.
    pub fn read_page(&self, page_id: PageId, buf: &mut [u8; PAGE_SIZE]) -> Result<()> {
        let mut guard = self.inner.lock();
        if page_id.0 >= guard.num_pages {
            return Err(DbError::PageNotFound(page_id));
        }

        let offset = u64::from(page_id.0) * (PAGE_SIZE as u64);
        guard.file.seek(SeekFrom::Start(offset))?;
        guard.file.read_exact(buf)?;

        Ok(())
    }

    // What to do: Overwrite an existing page on disk with `buf`.
    // What it's doing: Checks `page_id.0 < num_pages`, seeks to the page offset, and calls `write_all` (without fsync).
    pub fn write_page(&self, page_id: PageId, buf: &[u8; PAGE_SIZE]) -> Result<()> {
        let mut guard = self.inner.lock();
        if page_id.0 >= guard.num_pages {
            return Err(DbError::PageNotFound(page_id));
        }

        let offset = u64::from(page_id.0) * (PAGE_SIZE as u64);
        guard.file.seek(SeekFrom::Start(offset))?;
        guard.file.write_all(buf)?;

        Ok(())
    }

    pub fn sync(&self) -> Result<()> {
        let guard = self.inner.lock();
        guard.file.sync_all()?;

        Ok(())
    }

    // What to do: Extend the file with zeroed pages if needed so `page_id` exists on disk (used by WAL recovery).
    // What it's doing: Loops while `num_pages <= page_id.0`, appending zeroed PAGE_SIZE blocks and flushing.
    pub fn ensure_page(&self, page_id: PageId) -> Result<()> {
        let mut guard = self.inner.lock();
        while guard.num_pages <= page_id.0 {
            let pid = PageId(guard.num_pages);
            let offset = u64::from(pid.0) * (PAGE_SIZE as u64);
            guard.file.seek(SeekFrom::Start(offset))?;
            guard.file.write_all(&[0u8; PAGE_SIZE])?;
            guard.num_pages += 1;
        }
        guard.file.flush()?;
        Ok(())
    }

    pub fn num_pages(&self) -> u32 {
        self.inner.lock().num_pages
    }
}
