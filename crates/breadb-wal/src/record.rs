use breadb_core::{DbError, Lsn, PageId, Result, RowId, SlotId, TxnId};
use byteorder::{LittleEndian, ReadBytesExt, WriteBytesExt};
use crc32fast::Hasher;
use std::io::{Cursor, Read, Write};

/// Fixed header size: CRC32 (4B) + TotalLen (4B) + LSN (8B) + TxnId (8B) + TypeTag (1B).
pub const RECORD_HEADER_SIZE: usize = 25;

/// Operations recorded in the Write-Ahead Log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LogPayload {
    Begin,
    Commit,
    Abort,
    Checkpoint,
    PageInit {
        page_id: PageId,
    },
    Insert {
        row_id: RowId,
        tuple_bytes: Vec<u8>,
    },
    Delete {
        row_id: RowId,
        /// Old tuple bytes stored for UNDO rollback support.
        old_tuple_bytes: Vec<u8>,
    },
    LinkPage {
        page_id: PageId,
        next_page_id: PageId,
    },
}

impl LogPayload {
    fn tag(&self) -> u8 {
        match self {
            LogPayload::Begin => 1,
            LogPayload::Commit => 2,
            LogPayload::Abort => 3,
            LogPayload::Checkpoint => 4,
            LogPayload::PageInit { .. } => 5,
            LogPayload::Insert { .. } => 6,
            LogPayload::Delete { .. } => 7,
            LogPayload::LinkPage { .. } => 8,
        }
    }

    // What to do: Write the variant-specific fields of a LogPayload in little-endian binary form.
    // What it's doing: Writes nothing for marker records, or LE PageId / SlotId / u32-length-prefixed tuple bytes for page and row records.
    fn encode<W: Write>(&self, w: &mut W) -> Result<()> {
        match self {
            LogPayload::Begin | LogPayload::Commit | LogPayload::Abort | LogPayload::Checkpoint => {
            }
            LogPayload::PageInit { page_id } => {
                w.write_u32::<LittleEndian>(page_id.0)?;
            }
            LogPayload::Insert {
                row_id,
                tuple_bytes,
            } => {
                w.write_u32::<LittleEndian>(row_id.page_id.0)?;
                w.write_u16::<LittleEndian>(row_id.slot_id.0)?;
                let len = u32::try_from(tuple_bytes.len())
                    .map_err(|_| DbError::Corruption("WAL tuple exceeds u32::MAX".into()))?;
                w.write_u32::<LittleEndian>(len)?;
                w.write_all(tuple_bytes)?;
            }
            LogPayload::Delete {
                row_id,
                old_tuple_bytes,
            } => {
                w.write_u32::<LittleEndian>(row_id.page_id.0)?;
                w.write_u16::<LittleEndian>(row_id.slot_id.0)?;
                let len = u32::try_from(old_tuple_bytes.len())
                    .map_err(|_| DbError::Corruption("WAL tuple exceeds u32::MAX".into()))?;
                w.write_u32::<LittleEndian>(len)?;
                w.write_all(old_tuple_bytes)?;
            }
            LogPayload::LinkPage {
                page_id,
                next_page_id,
            } => {
                w.write_u32::<LittleEndian>(page_id.0)?;
                w.write_u32::<LittleEndian>(next_page_id.0)?;
            }
        }
        Ok(())
    }

    // What to do: Reconstruct a LogPayload from its 1-byte type tag and payload byte stream.
    // What it's doing: Matches tags 1..=8, reads LE fields and length-prefixed byte buffers from `cursor`, and errors on unknown tags.
    fn decode(tag: u8, cursor: &mut Cursor<&[u8]>) -> Result<Self> {
        match tag {
            1 => Ok(LogPayload::Begin),
            2 => Ok(LogPayload::Commit),
            3 => Ok(LogPayload::Abort),
            4 => Ok(LogPayload::Checkpoint),
            5 => {
                let page_id = PageId(cursor.read_u32::<LittleEndian>()?);
                Ok(LogPayload::PageInit { page_id })
            }
            6 => {
                let page_id = PageId(cursor.read_u32::<LittleEndian>()?);
                let slot_id = SlotId(cursor.read_u16::<LittleEndian>()?);
                let len = cursor.read_u32::<LittleEndian>()? as usize;
                let mut tuple_bytes = vec![0u8; len];
                cursor.read_exact(&mut tuple_bytes)?;
                Ok(LogPayload::Insert {
                    row_id: RowId::new(page_id, slot_id),
                    tuple_bytes,
                })
            }
            7 => {
                let page_id = PageId(cursor.read_u32::<LittleEndian>()?);
                let slot_id = SlotId(cursor.read_u16::<LittleEndian>()?);
                let len = cursor.read_u32::<LittleEndian>()? as usize;
                let mut old_tuple_bytes = vec![0u8; len];
                cursor.read_exact(&mut old_tuple_bytes)?;
                Ok(LogPayload::Delete {
                    row_id: RowId::new(page_id, slot_id),
                    old_tuple_bytes,
                })
            }
            8 => {
                let page_id = PageId(cursor.read_u32::<LittleEndian>()?);
                let next_page_id = PageId(cursor.read_u32::<LittleEndian>()?);
                Ok(LogPayload::LinkPage {
                    page_id,
                    next_page_id,
                })
            }
            _ => Err(DbError::Corruption(format!(
                "Unknown WAL record tag: {tag}"
            ))),
        }
    }
}

/// A single framed record in the Write-Ahead Log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WalRecord {
    pub lsn: Lsn,
    pub txn_id: TxnId,
    pub payload: LogPayload,
}

impl WalRecord {
    pub fn new(lsn: Lsn, txn_id: TxnId, payload: LogPayload) -> Self {
        Self {
            lsn,
            txn_id,
            payload,
        }
    }

    /// Serializes the record into bytes including its CRC32 checksum.
    // What to do: Frame a WalRecord with header (CRC32, total_len, lsn, txn_id, tag) and payload bytes.
    // What it's doing: Encodes payload, writes header with zeroed CRC placeholder, computes CRC32 over bytes `4..`, and patches bytes `0..4`.
    pub fn encode(&self) -> Result<Vec<u8>> {
        let mut payload_buf = Vec::new();
        self.payload.encode(&mut payload_buf)?;

        let total_len = RECORD_HEADER_SIZE + payload_buf.len();
        let total_len_u32 = u32::try_from(total_len)
            .map_err(|_| DbError::Corruption("WAL record exceeds u32::MAX".into()))?;

        let mut frame = Vec::with_capacity(total_len);
        // Placeholder for CRC32 (bytes 0..4)
        frame.write_u32::<LittleEndian>(0)?;
        frame.write_u32::<LittleEndian>(total_len_u32)?;
        frame.write_u64::<LittleEndian>(self.lsn.0)?;
        frame.write_u64::<LittleEndian>(self.txn_id.0)?;
        frame.write_u8(self.payload.tag())?;
        frame.extend_from_slice(&payload_buf);

        // Compute CRC32 over everything after the 4-byte checksum field
        let mut hasher = Hasher::new();
        hasher.update(&frame[4..]);
        let crc = hasher.finalize();
        frame[0..4].copy_from_slice(&crc.to_le_bytes());

        Ok(frame)
    }

    /// Attempts to decode one complete record from `buf`, returning `(record, bytes_consumed)`.
    /// Returns `Ok(None)` if `buf` holds a partial/torn tail record.
    // What to do: Parse and checksum-verify the next WAL record in `buf`, treating incomplete tails as `None`.
    // What it's doing: Checks header/total_len bounds (None if short, Corruption if < 25B), verifies CRC32 over `4..total_len`, and decodes header + payload.
    pub fn decode_next(buf: &[u8]) -> Result<Option<(Self, usize)>> {
        if buf.len() < RECORD_HEADER_SIZE {
            return Ok(None);
        }

        let mut cursor = Cursor::new(buf);
        let expected_crc = cursor.read_u32::<LittleEndian>()?;
        let total_len = cursor.read_u32::<LittleEndian>()? as usize;

        if total_len < RECORD_HEADER_SIZE {
            return Err(DbError::Corruption(format!(
                "Invalid WAL record length: {total_len}"
            )));
        }

        // Incomplete record at the tail of the log (torn write during crash)
        if buf.len() < total_len {
            return Ok(None);
        }

        // Verify checksum
        let mut hasher = Hasher::new();
        hasher.update(&buf[4..total_len]);
        let actual_crc = hasher.finalize();
        if expected_crc != actual_crc {
            return Err(DbError::Corruption(format!(
                "WAL CRC32 mismatch: expected {expected_crc:#010x}, got {actual_crc:#010x}"
            )));
        }

        let lsn = Lsn(cursor.read_u64::<LittleEndian>()?);
        let txn_id = TxnId(cursor.read_u64::<LittleEndian>()?);
        let tag = cursor.read_u8()?;

        let payload_slice = &buf[RECORD_HEADER_SIZE..total_len];
        let mut payload_cursor = Cursor::new(payload_slice);
        let payload = LogPayload::decode(tag, &mut payload_cursor)?;

        Ok(Some((
            Self {
                lsn,
                txn_id,
                payload,
            },
            total_len,
        )))
    }
}
