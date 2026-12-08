use std::{collections::HashSet, io::Cursor};

use byteorder::{LittleEndian, ReadBytesExt, WriteBytesExt};

use crate::{
    error::{DbError, Result},
    ids::RowId,
    types::{DataType, Value},
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Column {
    pub name: String,
    pub data_type: DataType,
    pub nullable: bool,
    pub is_primary_key: bool,
}

impl Column {
    pub fn new(name: impl Into<String>, data_type: DataType) -> Self {
        Self {
            name: name.into(),
            data_type,
            nullable: true,
            is_primary_key: false,
        }
    }

    pub fn not_null(mut self) -> Self {
        self.nullable = false;
        self
    }

    pub fn set_primary_key(mut self) -> Self {
        self.is_primary_key = true;
        self.nullable = false;
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Schema {
    columns: Vec<Column>,
}

impl Schema {
    // What to do: Build a Schema from a list of columns while rejecting duplicate column names (case-insensitively).
    // What it's doing: Inserts lowercased column names into a HashSet, returns DuplicateColumn on collision, and wraps the Vec in Schema.
    pub fn new(columns: Vec<Column>) -> Result<Self> {
        let mut seen = HashSet::with_capacity(columns.len());
        for col in &columns {
            if !seen.insert(col.name.to_lowercase()) {
                return Err(DbError::DuplicateColumn(col.name.clone()));
            }
        }

        Ok(Self { columns })
    }

    #[inline]
    pub fn columns(&self) -> &[Column] {
        &self.columns
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.columns.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.columns.is_empty()
    }

    // What to do: Find a column's 0-based index by name without case sensitivity.
    // What it's doing: Linearly scans `self.columns` using `eq_ignore_ascii_case`.
    pub fn insensitive_index_of(&self, name: &str) -> Option<usize> {
        self.columns
            .iter()
            .position(|c| c.name.eq_ignore_ascii_case(name))
    }

    // What to do: Find a column's 0-based index by exact case-sensitive name match.
    // What it's doing: Linearly scans `self.columns` using `str::eq`.
    pub fn sensitive_index_of(&self, name: &str) -> Option<usize> {
        self.columns.iter().position(|c| c.name.eq(name))
    }

    pub fn column(&self, index: usize) -> Option<&Column> {
        self.columns.get(index)
    }

    pub fn primary_key_index(&self) -> Option<usize> {
        self.columns.iter().position(|c| c.is_primary_key)
    }

    // What to do: Verify a row's values match the schema's column count, nullability, and data types.
    // What it's doing: Checks slice length first, then checks each value for NullConstraintViolation or TypeMismatch against its column.
    pub fn validate_values(&self, values: &[Value]) -> Result<()> {
        if values.len() != self.columns.len() {
            return Err(DbError::SchemaLengthMismatch {
                expected: self.columns.len(),
                got: values.len(),
            });
        }

        for (col, val) in self.columns.iter().zip(values.iter()) {
            if val.is_null() {
                if !col.nullable {
                    return Err(DbError::NullConstraintViolation(col.name.clone()));
                }
            } else {
                let found = val.data_type().unwrap();
                if found != col.data_type {
                    return Err(DbError::TypeMismatch {
                        expected: col.data_type,
                        found,
                    });
                }
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Tuple {
    pub row_id: Option<RowId>,
    pub values: Vec<Value>,
}

impl Tuple {
    pub fn new(values: Vec<Value>) -> Self {
        Self {
            row_id: None,
            values,
        }
    }

    pub fn with_row_id(row_id: RowId, values: Vec<Value>) -> Self {
        Self {
            row_id: Some(row_id),
            values,
        }
    }

    #[inline]
    pub fn get(&self, idx: usize) -> Option<&Value> {
        self.values.get(idx)
    }

    // What to do: Encode this Tuple into a length-prefixed binary byte vector for page storage.
    // What it's doing: Writes a u16 LE column count followed by each serialized Value in order.
    pub fn to_bytes(&self) -> Result<Vec<u8>> {
        let mut buf = Vec::new();
        let count = u16::try_from(self.values.len())
            .map_err(|_| DbError::Corruption("Tuple column count exceeds u16::MAX".into()))?;

        buf.write_u16::<LittleEndian>(count)?;
        for val in &self.values {
            val.serialize(&mut buf)?;
        }

        Ok(buf)
    }

    // What to do: Decode a Tuple from its serialized byte slice (without setting row_id).
    // What it's doing: Reads the u16 LE count from a Cursor and deserializes that many Values sequentially.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        let mut cursor = Cursor::new(bytes);
        let count = cursor.read_u16::<LittleEndian>()? as usize;

        let mut values = Vec::with_capacity(count);
        for _ in 0..count {
            values.push(Value::deserialize(&mut cursor)?);
        }

        Ok(Self::new(values))
    }
}
