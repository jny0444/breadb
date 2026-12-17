use std::io::{Cursor, Read, Write};

use breadb_core::{Column, DataType, DbError, PageId, Result, RowId, Schema, TableId};
use byteorder::{LittleEndian, ReadBytesExt, WriteBytesExt};

#[derive(Debug, Clone)]
pub struct TableInfo {
    pub id: TableId,
    pub name: String,
    pub schema: Schema,
    pub first_page_id: PageId,
    pub last_page_id: PageId,
    pub catalog_row_id: RowId,
}

// What to do: Serialize a table's catalog metadata (id, name, schema, first_page_id) into bytes for Page 0 storage.
// What it's doing: Writes LE TableId, PageId, u16-prefixed table name, column count, and per-column name, DataType tag, and nullable/PK bitflags.
pub(crate) fn encode_table_entry(
    id: TableId,
    name: &str,
    schema: &Schema,
    first_page_id: PageId,
) -> Result<Vec<u8>> {
    let mut buf = Vec::new();
    buf.write_u32::<LittleEndian>(id.0)?;
    buf.write_u32::<LittleEndian>(first_page_id.0)?;

    let name_bytes = name.as_bytes();
    let name_len = u16::try_from(name_bytes.len())
        .map_err(|_| DbError::Corruption("Table name exceeds u16::MAX".into()))?;
    buf.write_u16::<LittleEndian>(name_len)?;
    buf.write_all(name_bytes)?;

    let col_count = u16::try_from(schema.len())
        .map_err(|_| DbError::Corruption("Column count exceeds u16::MAX".into()))?;
    buf.write_u16::<LittleEndian>(col_count)?;

    for col in schema.columns() {
        let cname = col.name.as_bytes();
        let clen = u16::try_from(cname.len())
            .map_err(|_| DbError::Corruption("Column name exceeds u16::MAX".into()))?;
        buf.write_u16::<LittleEndian>(clen)?;
        buf.write_all(cname)?;
        buf.write_u8(col.data_type as u8)?;
        let mut flags = 0u8;
        if col.nullable {
            flags |= 0x01;
        }
        if col.is_primary_key {
            flags |= 0x02;
        }
        buf.write_u8(flags)?;
    }

    Ok(buf)
}

// What to do: Decode a persisted catalog row back into a `TableInfo` struct.
// What it's doing: Reads TableId, first_page_id, UTF-8 table name, and columns/flags into `Schema::new`, setting `last_page_id = first_page_id` initially.
pub(crate) fn decode_table_entry(bytes: &[u8], catalog_row_id: RowId) -> Result<TableInfo> {
    let mut cursor = Cursor::new(bytes);
    let id = TableId(cursor.read_u32::<LittleEndian>()?);
    let first_page_id = PageId(cursor.read_u32::<LittleEndian>()?);

    let name_len = cursor.read_u16::<LittleEndian>()? as usize;
    let mut name_buf = vec![0u8; name_len];
    cursor.read_exact(&mut name_buf)?;
    let name = String::from_utf8(name_buf)
        .map_err(|e| DbError::Corruption(format!("Invalid UTF-8 in table name: {e}")))?;

    let col_count = cursor.read_u16::<LittleEndian>()? as usize;
    let mut columns = Vec::with_capacity(col_count);
    for _ in 0..col_count {
        let clen = cursor.read_u16::<LittleEndian>()? as usize;
        let mut cbuf = vec![0u8; clen];
        cursor.read_exact(&mut cbuf)?;
        let cname = String::from_utf8(cbuf)
            .map_err(|e| DbError::Corruption(format!("Invalid UTF-8 in column name: {e}")))?;

        let data_type = DataType::from_tag(cursor.read_u8()?)?;
        let flags = cursor.read_u8()?;
        let mut col = Column::new(cname, data_type);
        if flags & 0x02 != 0 {
            col = col.set_primary_key();
        } else if flags & 0x01 == 0 {
            col = col.not_null();
        }
        columns.push(col);
    }

    let schema = Schema::new(columns)?;
    Ok(TableInfo {
        id,
        name,
        schema,
        first_page_id,
        last_page_id: first_page_id,
        catalog_row_id,
    })
}
