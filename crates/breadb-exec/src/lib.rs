pub mod executor;
pub mod heap;

use std::{
    collections::HashSet,
    ffi::OsString,
    path::{Path, PathBuf},
    sync::Arc,
};

use breadb_catalog::{Catalog, TableInfo};
use breadb_core::{DbError, Result, RowId, Tuple, TxnId, Value};
use breadb_parser::parse_statements;
use breadb_planner::{BoundExpr, Plan, eval_bound_expr, plan_statement};
use breadb_storage::{BufferPoolManager, DiskManager};
use breadb_txn::{LockMode, RecoveryStats, TransactionManager};
use breadb_wal::WalManager;

use executor::{
    Executor, FilterExecutor, LimitExecutor, ProjectionExecutor, SeqScanExecutor, SortExecutor,
};

const DEFAULT_BUFFER_POOL_PAGES: usize = 64; // the size of the pool

#[derive(Debug, Clone, PartialEq)]
pub enum QueryResult {
    Rows {
        columns: Vec<String>,
        rows: Vec<Vec<Value>>,
    },
    Affected(usize),
    Message(String),
}

pub struct Database {
    disk: Arc<DiskManager>,
    bpm: Arc<BufferPoolManager>,
    wal: Arc<WalManager>,
    txn_mgr: Arc<TransactionManager>,
    catalog: Arc<Catalog>,
    recovery_stats: RecoveryStats,
}

impl Database {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        Self::open_with_pool_size(path, DEFAULT_BUFFER_POOL_PAGES)
    }

    pub fn open_with_pool_size(path: impl AsRef<Path>, pool_size: usize) -> Result<Self> {
        let db_path = path.as_ref().to_path_buf();
        let wal_path = wal_path_for(&db_path);

        let disk = Arc::new(DiskManager::open(&db_path)?);
        let wal = Arc::new(WalManager::open(&wal_path)?);
        let bpm = Arc::new(BufferPoolManager::new(pool_size, Arc::clone(&disk)));
        let txn_mgr = Arc::new(TransactionManager::new(Arc::clone(&bpm), Arc::clone(&wal)));

        let recovery_stats = txn_mgr.recover()?;
        let catalog = Arc::new(Catalog::open_or_init(&bpm, &txn_mgr)?);

        Ok(Self {
            disk,
            bpm,
            wal,
            txn_mgr,
            catalog,
            recovery_stats,
        })
    }

    pub fn session(&self) -> Session<'_> {
        Session {
            db: self,
            active_txn: None,
        }
    }

    /// Executes one or more SQL statements in an implicit session.
    pub fn execute(&self, sql: &str) -> Result<QueryResult> {
        let mut session = self.session();
        session.execute(sql)
    }

    pub fn checkpoint(&self) -> Result<()> {
        self.txn_mgr.checkpoint()
    }

    pub fn flush(&self) -> Result<()> {
        self.wal.flush()?;
        self.bpm.flush_all()
    }

    pub fn list_tables(&self) -> Vec<TableInfo> {
        self.catalog.list_tables()
    }

    pub fn get_table(&self, name: &str) -> Result<TableInfo> {
        self.catalog.get_table(name)
    }

    pub fn recovery_stats(&self) -> RecoveryStats {
        self.recovery_stats
    }

    pub fn num_pages(&self) -> u32 {
        self.disk.num_pages()
    }
}

pub struct Session<'a> {
    db: &'a Database,
    active_txn: Option<TxnId>,
}

impl<'a> Session<'a> {
    pub fn active_txn_id(&self) -> Option<TxnId> {
        self.active_txn
    }

    pub fn execute(&mut self, sql: &str) -> Result<QueryResult> {
        let stmts = match parse_statements(sql) {
            Ok(stmts) => stmts,
            Err(err) => {
                self.abort_active_txn();
                return Err(err);
            }
        };
        let mut last = QueryResult::Message("OK".into());

        for stmt in stmts {
            let plan = match plan_statement(stmt, &self.db.catalog) {
                Ok(plan) => plan,
                Err(err) => {
                    self.abort_active_txn();
                    return Err(err);
                }
            };
            last = self.execute_plan(plan)?;
        }

        Ok(last)
    }

    fn execute_plan(&mut self, plan: Plan) -> Result<QueryResult> {
        match plan {
            Plan::Begin => {
                if let Some(tid) = self.active_txn {
                    return Err(DbError::TransactionAborted(
                        tid,
                        "Another transaction is already in progress".into(),
                    ));
                }
                let tid = self.db.txn_mgr.begin()?;
                self.active_txn = Some(tid);
                Ok(QueryResult::Message("BEGIN".into()))
            }
            Plan::Commit => {
                let tid = self
                    .active_txn
                    .ok_or_else(|| DbError::Internal("No active transaction to commit".into()))?;
                self.db.txn_mgr.commit(tid)?;
                self.active_txn = None;
                Ok(QueryResult::Message("COMMIT".into()))
            }
            Plan::Rollback => {
                let tid = self
                    .active_txn
                    .take()
                    .ok_or_else(|| DbError::Internal("No active transaction to rollback".into()))?;
                self.db.txn_mgr.abort(tid)?;
                self.db.catalog.reload(&self.db.bpm)?;
                Ok(QueryResult::Message("ROLLBACK".into()))
            }
            other => {
                if let Some(tid) = self.active_txn {
                    match self.run_in_txn(tid, other) {
                        Ok(result) => Ok(result),
                        Err(err) => {
                            self.abort_active_txn();
                            Err(err)
                        }
                    }
                } else {
                    let tid = self.db.txn_mgr.begin()?;
                    match self.run_in_txn(tid, other) {
                        Ok(res) => {
                            self.db.txn_mgr.commit(tid)?;
                            Ok(res)
                        }
                        Err(err) => {
                            let _ = self.db.txn_mgr.abort(tid);
                            let _ = self.db.catalog.reload(&self.db.bpm);
                            Err(err)
                        }
                    }
                }
            }
        }
    }

    fn abort_active_txn(&mut self) {
        if let Some(tid) = self.active_txn.take() {
            let _ = self.db.txn_mgr.abort(tid);
            let _ = self.db.catalog.reload(&self.db.bpm);
        }
    }

    fn run_in_txn(&self, txn_id: TxnId, plan: Plan) -> Result<QueryResult> {
        match plan {
            Plan::CreateTable {
                name,
                schema,
                if_not_exists,
            } => {
                match self.db.catalog.create_table(
                    txn_id,
                    &name,
                    schema,
                    &self.db.bpm,
                    &self.db.txn_mgr,
                ) {
                    Ok(info) => Ok(QueryResult::Message(format!(
                        "Table '{}' created",
                        info.name
                    ))),
                    Err(DbError::TableAlreadyExists(_)) if if_not_exists => Ok(
                        QueryResult::Message(format!("Table '{}' already exists", name)),
                    ),
                    Err(e) => Err(e),
                }
            }
            Plan::DropTable { name, if_exists } => {
                if let Ok(info) = self.db.catalog.get_table(&name) {
                    self.db
                        .txn_mgr
                        .acquire_lock(txn_id, info.id, LockMode::Exclusive)?;
                }
                match self
                    .db
                    .catalog
                    .drop_table(txn_id, &name, &self.db.bpm, &self.db.txn_mgr)
                {
                    Ok(info) => Ok(QueryResult::Message(format!(
                        "Table '{}' dropped",
                        info.name
                    ))),
                    Err(DbError::TableNotFound(_)) if if_exists => Ok(QueryResult::Message(
                        format!("Table '{}' does not exist", name),
                    )),
                    Err(e) => Err(e),
                }
            }
            Plan::ShowTables => {
                let rows = self
                    .db
                    .catalog
                    .list_tables()
                    .into_iter()
                    .map(|t| {
                        vec![
                            Value::Integer(i64::from(t.id.0)),
                            Value::Text(t.name),
                            Value::Integer(t.schema.len() as i64),
                        ]
                    })
                    .collect();
                Ok(QueryResult::Rows {
                    columns: vec!["id".into(), "table_name".into(), "columns".into()],
                    rows,
                })
            }
            Plan::Insert { table, rows } => {
                self.db
                    .txn_mgr
                    .acquire_lock(txn_id, table.id, LockMode::Exclusive)?;

                if let Some(pk_idx) = table.schema.primary_key_index() {
                    let existing = heap::scan_table(table.first_page_id, &self.db.bpm)?;
                    let mut seen: HashSet<String> = existing
                        .iter()
                        .filter_map(|t| t.values.get(pk_idx))
                        .map(pk_key)
                        .collect();

                    for row in &rows {
                        let key = pk_key(&row[pk_idx]);
                        if !seen.insert(key) {
                            return Err(DbError::UniqueConstraintViolation(
                                table.schema.column(pk_idx).unwrap().name.clone(),
                            ));
                        }
                    }
                }

                let mut inserted = 0;
                for values in rows {
                    let tuple = Tuple::new(values);
                    heap::insert_tuple(
                        &table,
                        &tuple,
                        txn_id,
                        &self.db.bpm,
                        &self.db.txn_mgr,
                        &self.db.catalog,
                    )?;
                    inserted += 1;
                }
                Ok(QueryResult::Affected(inserted))
            }
            Plan::Select {
                table,
                projections,
                output_columns,
                filter,
                order_by,
                limit,
            } => {
                self.db
                    .txn_mgr
                    .acquire_lock(txn_id, table.id, LockMode::Shared)?;

                let mut exec: Box<dyn Executor> = Box::new(SeqScanExecutor::new(
                    Arc::clone(&self.db.bpm),
                    table.first_page_id,
                ));

                if let Some(pred) = filter {
                    exec = Box::new(FilterExecutor::new(exec, pred));
                }
                if !order_by.is_empty() {
                    exec = Box::new(SortExecutor::new(exec, order_by));
                }
                exec = Box::new(ProjectionExecutor::new(exec, projections));
                if let Some(lim) = limit {
                    exec = Box::new(LimitExecutor::new(exec, lim));
                }

                let mut rows = Vec::new();
                while let Some(tuple) = exec.next()? {
                    rows.push(tuple.values);
                }

                Ok(QueryResult::Rows {
                    columns: output_columns,
                    rows,
                })
            }
            Plan::Update {
                table,
                assignments,
                filter,
            } => {
                self.db
                    .txn_mgr
                    .acquire_lock(txn_id, table.id, LockMode::Exclusive)?;

                let all_tuples = heap::scan_table(table.first_page_id, &self.db.bpm)?;
                let mut targets: Vec<(RowId, Vec<Value>)> = Vec::new();
                let mut surviving_pks: HashSet<String> = HashSet::new();
                let pk_idx = table.schema.primary_key_index();

                for tuple in all_tuples {
                    let rid = tuple.row_id.unwrap();
                    let matches = match &filter {
                        Some(pred) => {
                            matches!(eval_bound_expr(pred, &tuple.values)?, Value::Boolean(true))
                        }
                        None => true,
                    };

                    if matches {
                        let mut new_vals = tuple.values.clone();
                        for (col_idx, expr) in &assignments {
                            new_vals[*col_idx] = eval_bound_expr(expr, &tuple.values)?;
                        }
                        table.schema.validate_values(&new_vals)?;
                        targets.push((rid, new_vals));
                    } else if let Some(idx) = pk_idx {
                        surviving_pks.insert(pk_key(&tuple.values[idx]));
                    }
                }

                if let Some(idx) = pk_idx {
                    for (_, new_vals) in &targets {
                        let key = pk_key(&new_vals[idx]);
                        if !surviving_pks.insert(key) {
                            return Err(DbError::UniqueConstraintViolation(
                                table.schema.column(idx).unwrap().name.clone(),
                            ));
                        }
                    }
                }

                let updated = targets.len();
                for (rid, new_vals) in targets {
                    heap::delete_tuple(rid, txn_id, &self.db.bpm, &self.db.txn_mgr)?;
                    let new_tuple = Tuple::new(new_vals);
                    heap::insert_tuple(
                        &table,
                        &new_tuple,
                        txn_id,
                        &self.db.bpm,
                        &self.db.txn_mgr,
                        &self.db.catalog,
                    )?;
                }

                Ok(QueryResult::Affected(updated))
            }
            Plan::Delete { table, filter } => {
                self.db
                    .txn_mgr
                    .acquire_lock(txn_id, table.id, LockMode::Exclusive)?;

                let to_delete = collect_matching_row_ids(&table, filter.as_ref(), &self.db.bpm)?;
                let deleted = to_delete.len();
                for rid in to_delete {
                    heap::delete_tuple(rid, txn_id, &self.db.bpm, &self.db.txn_mgr)?;
                }
                Ok(QueryResult::Affected(deleted))
            }
            Plan::Begin | Plan::Commit | Plan::Rollback => unreachable!(),
        }
    }
}

impl Drop for Session<'_> {
    fn drop(&mut self) {
        if let Some(tid) = self.active_txn.take() {
            let _ = self.db.txn_mgr.abort(tid);
            let _ = self.db.catalog.reload(&self.db.bpm);
        }
    }
}

fn collect_matching_row_ids(
    table: &TableInfo,
    filter: Option<&BoundExpr>,
    bpm: &BufferPoolManager,
) -> Result<Vec<RowId>> {
    let tuples = heap::scan_table(table.first_page_id, bpm)?;
    let mut ids = Vec::new();
    for tuple in tuples {
        let keep = match filter {
            Some(pred) => matches!(eval_bound_expr(pred, &tuple.values)?, Value::Boolean(true)),
            None => true,
        };
        if keep {
            if let Some(rid) = tuple.row_id {
                ids.push(rid);
            }
        }
    }
    Ok(ids)
}

fn pk_key(val: &Value) -> String {
    match val {
        Value::Null => "N".into(),
        Value::Boolean(b) => format!("B:{b}"),
        Value::Integer(i) => format!("I:{i}"),
        Value::Float(f) => format!("F:{}", if *f == 0.0 { 0 } else { f.to_bits() }),
        Value::Text(s) => format!("T:{s}"),
    }
}

fn wal_path_for(db_path: &Path) -> PathBuf {
    let mut os = OsString::from(db_path.as_os_str());
    os.push(".wal");
    PathBuf::from(os)
}
