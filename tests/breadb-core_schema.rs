use breadb_core::{
    error::DbError,
    schema::{Column, Schema, Tuple},
    types::{DataType, Value},
};

#[test]
// What to do: Verify Schema validation and Tuple binary serialization/deserialization preserve all column types.
// What it's doing: Validates a 4-column Tuple, serializes to bytes and back, and asserts decoded values equal input.
fn test_tuple_roundtrip_serialization() {
    let schema = Schema::new(vec![
        Column::new("id", DataType::Integer).set_primary_key(),
        Column::new("username", DataType::Text).not_null(),
        Column::new("score", DataType::Float),
        Column::new("active", DataType::Boolean),
    ])
    .unwrap();

    let tuple = Tuple::new(vec![
        Value::Integer(42),
        Value::Text("alice".into()),
        Value::Null,
        Value::Boolean(true),
    ]);

    assert!(schema.validate_values(&tuple.values).is_ok());

    let bytes = tuple.to_bytes().unwrap();
    let decoded = Tuple::from_bytes(&bytes).unwrap();
    assert_eq!(tuple.values, decoded.values);
}

#[test]
// What to do: Verify `Schema::validate_values` rejects NULL in a NOT NULL column.
// What it's doing: Passes `[Value::Null]` to a 1-column NOT NULL schema and asserts `DbError::NullConstraintViolation`.
fn test_null_constraint_violation() {
    let schema = Schema::new(vec![Column::new("id", DataType::Integer).not_null()]).unwrap();
    let err = schema.validate_values(&[Value::Null]).unwrap_err();
    assert!(matches!(err, DbError::NullConstraintViolation(_)));
}
