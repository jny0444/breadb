use breadb_catalog::{Catalog, TableInfo};
use breadb_core::{Column, DataType, DbError, Result, Schema, Value};
use breadb_parser::{BinaryOp, Expr, SelectItem, Statement, UnaryOp};

#[derive(Debug, Clone, PartialEq)]
pub enum BoundExpr {
    Literal(Value),
    Column {
        index: usize,
        name: String,
        data_type: DataType,
    },
    Unary {
        op: UnaryOp,
        expr: Box<BoundExpr>,
    },
    Binary {
        left: Box<BoundExpr>,
        op: BinaryOp,
        right: Box<BoundExpr>,
    },
    IsNull {
        expr: Box<BoundExpr>,
        negated: bool,
    },
}

#[derive(Debug, Clone)]
pub struct BoundProjection {
    pub expr: BoundExpr,
    pub output_name: String,
}

#[derive(Debug, Clone)]
pub enum Plan {
    CreateTable {
        name: String,
        schema: Schema,
        if_not_exists: bool,
    },
    DropTable {
        name: String,
        if_exists: bool,
    },
    ShowTables,
    Insert {
        table: TableInfo,
        rows: Vec<Vec<Value>>,
    },
    Select {
        table: TableInfo,
        projections: Vec<BoundProjection>,
        output_columns: Vec<String>,
        filter: Option<BoundExpr>,
        order_by: Vec<(usize, bool)>,
        limit: Option<usize>,
    },
    Update {
        table: TableInfo,
        assignments: Vec<(usize, BoundExpr)>,
        filter: Option<BoundExpr>,
    },
    Delete {
        table: TableInfo,
        filter: Option<BoundExpr>,
    },
    Begin,
    Commit,
    Rollback,
}

// What to do: Validate and bind an AST `Statement` against `Catalog` metadata to produce an executable `Plan`.
// What it's doing: Resolves table/column references, builds/validates schemas and constant INSERT rows, and binds SELECT/UPDATE/DELETE expressions.
pub fn plan_statement(stmt: Statement, catalog: &Catalog) -> Result<Plan> {
    match stmt {
        Statement::CreateTable {
            name,
            if_not_exists,
            columns,
        } => {
            if columns.is_empty() {
                return Err(DbError::SyntaxError {
                    pos: 0,
                    message: "CREATE TABLE requires at least one column".into(),
                });
            }
            let pk_count = columns.iter().filter(|c| c.is_primary_key).count();
            if pk_count > 1 {
                return Err(DbError::Internal(
                    "Only single-column PRIMARY KEY is supported".into(),
                ));
            }
            let cols = columns
                .into_iter()
                .map(|c| {
                    let mut col = Column::new(c.name, c.data_type);
                    if c.is_primary_key {
                        col = col.set_primary_key();
                    } else if !c.nullable {
                        col = col.not_null();
                    }
                    col
                })
                .collect();
            let schema = Schema::new(cols)?;
            Ok(Plan::CreateTable {
                name,
                schema,
                if_not_exists,
            })
        }
        Statement::DropTable { name, if_exists } => Ok(Plan::DropTable { name, if_exists }),
        Statement::ShowTables => Ok(Plan::ShowTables),
        Statement::Begin => Ok(Plan::Begin),
        Statement::Commit => Ok(Plan::Commit),
        Statement::Rollback => Ok(Plan::Rollback),
        Statement::Insert {
            table,
            columns,
            values,
        } => {
            let info = catalog.get_table(&table)?;
            let schema = &info.schema;
            let col_indices: Option<Vec<usize>> = match columns {
                Some(col_names) => {
                    let mut indices = Vec::with_capacity(col_names.len());
                    for cname in &col_names {
                        let idx = schema.insensitive_index_of(cname).ok_or_else(|| {
                            DbError::ColumnNotFound {
                                table: info.name.clone(),
                                column: cname.clone(),
                            }
                        })?;
                        indices.push(idx);
                    }
                    Some(indices)
                }
                None => None,
            };

            let mut rows = Vec::with_capacity(values.len());
            for expr_row in values {
                let row = if let Some(ref indices) = col_indices {
                    if expr_row.len() != indices.len() {
                        return Err(DbError::SchemaLengthMismatch {
                            expected: indices.len(),
                            got: expr_row.len(),
                        });
                    }
                    let mut full = vec![Value::Null; schema.len()];
                    for (&idx, expr) in indices.iter().zip(expr_row.iter()) {
                        full[idx] = eval_const_expr(expr)?;
                    }
                    full
                } else {
                    if expr_row.len() != schema.len() {
                        return Err(DbError::SchemaLengthMismatch {
                            expected: schema.len(),
                            got: expr_row.len(),
                        });
                    }
                    expr_row
                        .iter()
                        .map(eval_const_expr)
                        .collect::<Result<Vec<_>>>()?
                };

                schema.validate_values(&row)?;
                rows.push(row);
            }

            Ok(Plan::Insert { table: info, rows })
        }
        Statement::Select {
            columns,
            from,
            filter,
            order_by,
            limit,
        } => {
            let info = catalog.get_table(&from)?;
            let mut projections = Vec::new();
            let mut output_columns = Vec::new();

            for item in columns {
                match item {
                    SelectItem::Wildcard => {
                        for (idx, col) in info.schema.columns().iter().enumerate() {
                            projections.push(BoundProjection {
                                expr: BoundExpr::Column {
                                    index: idx,
                                    name: col.name.clone(),
                                    data_type: col.data_type,
                                },
                                output_name: col.name.clone(),
                            });
                            output_columns.push(col.name.clone());
                        }
                    }
                    SelectItem::Expr { expr, alias } => {
                        let bound = bind_expr(&expr, &info.schema, &info.name)?;
                        let output_name = alias.unwrap_or_else(|| default_expr_name(&bound));
                        output_columns.push(output_name.clone());
                        projections.push(BoundProjection {
                            expr: bound,
                            output_name,
                        });
                    }
                }
            }

            let bound_filter = filter
                .as_ref()
                .map(|e| bind_expr(e, &info.schema, &info.name))
                .transpose()?;

            let mut bound_order = Vec::with_capacity(order_by.len());
            for ord in order_by {
                let idx = info
                    .schema
                    .insensitive_index_of(&ord.column)
                    .ok_or_else(|| DbError::ColumnNotFound {
                        table: info.name.clone(),
                        column: ord.column.clone(),
                    })?;
                bound_order.push((idx, ord.asc));
            }

            Ok(Plan::Select {
                table: info,
                projections,
                output_columns,
                filter: bound_filter,
                order_by: bound_order,
                limit,
            })
        }
        Statement::Update {
            table,
            assignments,
            filter,
        } => {
            let info = catalog.get_table(&table)?;
            let mut bound_assignments = Vec::with_capacity(assignments.len());
            for assign in assignments {
                let idx = info
                    .schema
                    .insensitive_index_of(&assign.column)
                    .ok_or_else(|| DbError::ColumnNotFound {
                        table: info.name.clone(),
                        column: assign.column.clone(),
                    })?;
                let val_expr = bind_expr(&assign.value, &info.schema, &info.name)?;
                bound_assignments.push((idx, val_expr));
            }
            let bound_filter = filter
                .as_ref()
                .map(|e| bind_expr(e, &info.schema, &info.name))
                .transpose()?;

            Ok(Plan::Update {
                table: info,
                assignments: bound_assignments,
                filter: bound_filter,
            })
        }
        Statement::Delete { table, filter } => {
            let info = catalog.get_table(&table)?;
            let bound_filter = filter
                .as_ref()
                .map(|e| bind_expr(e, &info.schema, &info.name))
                .transpose()?;
            Ok(Plan::Delete {
                table: info,
                filter: bound_filter,
            })
        }
    }
}

// What to do: Resolve column references inside an AST `Expr` against `schema` and `table_name` into a `BoundExpr`.
// What it's doing: Recursively binds sub-expressions; checks optional table qualifier (case-insensitive) and looks up column index in `schema`.
fn bind_expr(expr: &Expr, schema: &Schema, table_name: &str) -> Result<BoundExpr> {
    match expr {
        Expr::Literal(v) => Ok(BoundExpr::Literal(v.clone())),
        Expr::Column { table, name } => {
            if let Some(t) = table {
                if !t.eq_ignore_ascii_case(table_name) {
                    return Err(DbError::TableNotFound(t.clone()));
                }
            }
            let index =
                schema
                    .insensitive_index_of(name)
                    .ok_or_else(|| DbError::ColumnNotFound {
                        table: table_name.to_string(),
                        column: name.clone(),
                    })?;
            let col = schema.column(index).unwrap();
            Ok(BoundExpr::Column {
                index,
                name: col.name.clone(),
                data_type: col.data_type,
            })
        }
        Expr::Unary { op, expr } => Ok(BoundExpr::Unary {
            op: *op,
            expr: Box::new(bind_expr(expr, schema, table_name)?),
        }),
        Expr::Binary { left, op, right } => Ok(BoundExpr::Binary {
            left: Box::new(bind_expr(left, schema, table_name)?),
            op: *op,
            right: Box::new(bind_expr(right, schema, table_name)?),
        }),
        Expr::IsNull { expr, negated } => Ok(BoundExpr::IsNull {
            expr: Box::new(bind_expr(expr, schema, table_name)?),
            negated: *negated,
        }),
    }
}

// What to do: Evaluate a constant SQL expression (such as an INSERT VALUES item) without a table row.
// What it's doing: Binds against an empty Schema (rejecting any column references) and calls `eval_bound_expr` with `&[]`.
fn eval_const_expr(expr: &Expr) -> Result<Value> {
    let empty_schema = Schema::default();
    let bound = bind_expr(expr, &empty_schema, "")?;
    eval_bound_expr(&bound, &[])
}

/// Evaluates a bound expression against a row slice (`values`).
///
/// Implements SQL three-valued logic (`NULL` propagation) and numeric promotion.
// What to do: Compute the runtime `Value` of a `BoundExpr` for a given row.
// What it's doing: Reads column slots (defaulting out-of-bounds to Null), evaluates `IS [NOT] NULL`, applies unary `NOT`/`-` (propagating Null), and delegates binary ops.
pub fn eval_bound_expr(expr: &BoundExpr, row: &[Value]) -> Result<Value> {
    match expr {
        BoundExpr::Literal(v) => Ok(v.clone()),
        BoundExpr::Column { index, .. } => Ok(row.get(*index).cloned().unwrap_or(Value::Null)),
        BoundExpr::IsNull { expr, negated } => {
            let v = eval_bound_expr(expr, row)?;
            let is_null = v.is_null();
            Ok(Value::Boolean(if *negated { !is_null } else { is_null }))
        }
        BoundExpr::Unary { op, expr } => {
            let v = eval_bound_expr(expr, row)?;
            match (op, v) {
                (_, Value::Null) => Ok(Value::Null),
                (UnaryOp::Not, Value::Boolean(b)) => Ok(Value::Boolean(!b)),
                (UnaryOp::Not, other) => Err(DbError::TypeMismatch {
                    expected: DataType::Boolean,
                    found: other.data_type().unwrap(),
                }),
                (UnaryOp::Neg, Value::Integer(i)) => Ok(Value::Integer(-i)),
                (UnaryOp::Neg, Value::Float(f)) => Ok(Value::Float(-f)),
                (UnaryOp::Neg, other) => Err(DbError::TypeMismatch {
                    expected: DataType::Integer,
                    found: other.data_type().unwrap(),
                }),
            }
        }
        BoundExpr::Binary { left, op, right } => eval_binary(left, *op, right, row),
    }
}

// What to do: Evaluate a binary logical, comparison, or arithmetic operation with SQL NULL semantics.
// What it's doing: Short-circuits `AND`/`OR` using 3-valued truth tables; propagates Null for comparisons/arithmetic, using `sql_cmp` and `eval_arith`.
fn eval_binary(left: &BoundExpr, op: BinaryOp, right: &BoundExpr, row: &[Value]) -> Result<Value> {
    match op {
        BinaryOp::And => {
            let l = eval_bound_expr(left, row)?;
            match l {
                Value::Boolean(false) => Ok(Value::Boolean(false)),
                Value::Boolean(true) => {
                    let r = eval_bound_expr(right, row)?;
                    match r {
                        Value::Boolean(b) => Ok(Value::Boolean(b)),
                        Value::Null => Ok(Value::Null),
                        other => Err(DbError::TypeMismatch {
                            expected: DataType::Boolean,
                            found: other.data_type().unwrap(),
                        }),
                    }
                }
                Value::Null => {
                    let r = eval_bound_expr(right, row)?;
                    match r {
                        Value::Boolean(false) => Ok(Value::Boolean(false)),
                        Value::Boolean(true) | Value::Null => Ok(Value::Null),
                        other => Err(DbError::TypeMismatch {
                            expected: DataType::Boolean,
                            found: other.data_type().unwrap(),
                        }),
                    }
                }
                other => Err(DbError::TypeMismatch {
                    expected: DataType::Boolean,
                    found: other.data_type().unwrap(),
                }),
            }
        }
        BinaryOp::Or => {
            let l = eval_bound_expr(left, row)?;
            match l {
                Value::Boolean(true) => Ok(Value::Boolean(true)),
                Value::Boolean(false) => {
                    let r = eval_bound_expr(right, row)?;
                    match r {
                        Value::Boolean(b) => Ok(Value::Boolean(b)),
                        Value::Null => Ok(Value::Null),
                        other => Err(DbError::TypeMismatch {
                            expected: DataType::Boolean,
                            found: other.data_type().unwrap(),
                        }),
                    }
                }
                Value::Null => {
                    let r = eval_bound_expr(right, row)?;
                    match r {
                        Value::Boolean(true) => Ok(Value::Boolean(true)),
                        Value::Boolean(false) | Value::Null => Ok(Value::Null),
                        other => Err(DbError::TypeMismatch {
                            expected: DataType::Boolean,
                            found: other.data_type().unwrap(),
                        }),
                    }
                }
                other => Err(DbError::TypeMismatch {
                    expected: DataType::Boolean,
                    found: other.data_type().unwrap(),
                }),
            }
        }
        _ => {
            let l = eval_bound_expr(left, row)?;
            let r = eval_bound_expr(right, row)?;
            if l.is_null() || r.is_null() {
                return Ok(Value::Null);
            }
            match op {
                BinaryOp::Eq | BinaryOp::Neq | BinaryOp::Lt | BinaryOp::Lte | BinaryOp::Gt | BinaryOp::Gte => {
                    let ord = l.sql_cmp(&r).ok_or_else(|| DbError::TypeMismatch {
                        expected: l.data_type().unwrap(),
                        found: r.data_type().unwrap(),
                    })?;
                    let res = match op {
                        BinaryOp::Eq => ord.is_eq(),
                        BinaryOp::Neq => ord.is_ne(),
                        BinaryOp::Lt => ord.is_lt(),
                        BinaryOp::Lte => ord.is_le(),
                        BinaryOp::Gt => ord.is_gt(),
                        BinaryOp::Gte => ord.is_ge(),
                        _ => unreachable!(),
                    };
                    Ok(Value::Boolean(res))
                }
                BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul | BinaryOp::Div => {
                    eval_arith(op, l, r)
                }
                BinaryOp::And | BinaryOp::Or => unreachable!(),
            }
        }
    }
}

// What to do: Perform `+`, `-`, `*`, `/` on numeric Values, promoting mixed Int/Float operands to Float.
// What it's doing: Uses wrapping Int ops for `(Int, Int)` (checking `b == 0` on `/`), delegates Float/mixed pairs to `eval_float_arith`, and errors TypeMismatch otherwise.
fn eval_arith(op: BinaryOp, l: Value, r: Value) -> Result<Value> {
    match (l, r) {
        (Value::Integer(a), Value::Integer(b)) => match op {
            BinaryOp::Add => Ok(Value::Integer(a.wrapping_add(b))),
            BinaryOp::Sub => Ok(Value::Integer(a.wrapping_sub(b))),
            BinaryOp::Mul => Ok(Value::Integer(a.wrapping_mul(b))),
            BinaryOp::Div => {
                if b == 0 {
                    Err(DbError::DivisionByZero)
                } else {
                    Ok(Value::Integer(a / b))
                }
            }
            _ => unreachable!(),
        },
        (Value::Float(a), Value::Float(b)) => eval_float_arith(op, a, b),
        (Value::Integer(a), Value::Float(b)) => eval_float_arith(op, a as f64, b),
        (Value::Float(a), Value::Integer(b)) => eval_float_arith(op, a, b as f64),
        (lv, rv) => Err(DbError::TypeMismatch {
            expected: lv.data_type().unwrap_or(DataType::Integer),
            found: rv.data_type().unwrap_or(DataType::Integer),
        }),
    }
}

// What to do: Perform floating-point `+`, `-`, `*`, `/` while guarding against division by zero.
// What it's doing: Executes IEEE f64 arithmetic and returns `DbError::DivisionByZero` when `b == 0.0` for `Div`.
fn eval_float_arith(op: BinaryOp, a: f64, b: f64) -> Result<Value> {
    match op {
        BinaryOp::Add => Ok(Value::Float(a + b)),
        BinaryOp::Sub => Ok(Value::Float(a - b)),
        BinaryOp::Mul => Ok(Value::Float(a * b)),
        BinaryOp::Div => {
            if b == 0.0 {
                Err(DbError::DivisionByZero)
            } else {
                Ok(Value::Float(a / b))
            }
        }
        _ => unreachable!(),
    }
}

fn default_expr_name(expr: &BoundExpr) -> String {
    match expr {
        BoundExpr::Column { name, .. } => name.clone(),
        _ => "?column?".to_string(),
    }
}
