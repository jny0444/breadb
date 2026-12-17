use breadb::{Database, DbError, QueryResult, Value};
use tempfile::TempDir;

#[test]
// What to do: Verify end-to-end SQL DDL, INSERT, filtered/sorted/limited SELECT, UPDATE, DELETE, and reopen persistence.
// What it's doing: Runs SQL lifecycle on `users`, flushes and reopens DB, asserts `SHOW TABLES` and row contents match, then drops table.
fn test_sql_crud_filtering_ordering_and_persistence() {
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("app.db");

    {
        let db = Database::open(&db_path).unwrap();
        db.execute(
            "CREATE TABLE users (
                id INT PRIMARY KEY,
                name TEXT NOT NULL,
                score FLOAT,
                active BOOLEAN
            )",
        )
        .unwrap();

        let res = db
            .execute(
                "INSERT INTO users VALUES
                    (1, 'alice', 95.5, TRUE),
                    (2, 'bob', NULL, FALSE),
                    (3, 'carol', 88.0, TRUE),
                    (4, 'dave', 72.5, TRUE)",
            )
            .unwrap();
        assert_eq!(res, QueryResult::Affected(4));

        // Projection, WHERE with IS NOT NULL + comparison, ORDER BY DESC + LIMIT
        let sel = db
            .execute(
                "SELECT id, name, score * 2 AS doubled
                 FROM users
                 WHERE active = TRUE AND score IS NOT NULL AND score > 80
                 ORDER BY score DESC
                 LIMIT 1",
            )
            .unwrap();

        assert_eq!(
            sel,
            QueryResult::Rows {
                columns: vec!["id".into(), "name".into(), "doubled".into()],
                rows: vec![vec![
                    Value::Integer(1),
                    Value::Text("alice".into()),
                    Value::Float(191.0),
                ]],
            }
        );

        // Partial column insert sets omitted nullable columns to NULL
        db.execute("INSERT INTO users (id, name) VALUES (5, 'eve')")
            .unwrap();

        let nulls = db
            .execute("SELECT id FROM users WHERE score IS NULL ORDER BY id ASC")
            .unwrap();
        assert_eq!(
            nulls,
            QueryResult::Rows {
                columns: vec!["id".into()],
                rows: vec![vec![Value::Integer(2)], vec![Value::Integer(5)]],
            }
        );

        // UPDATE + DELETE
        let upd = db
            .execute("UPDATE users SET score = 99.0, active = TRUE WHERE id = 2")
            .unwrap();
        assert_eq!(upd, QueryResult::Affected(1));

        let del = db.execute("DELETE FROM users WHERE id = 4").unwrap();
        assert_eq!(del, QueryResult::Affected(1));

        db.flush().unwrap();
    }

    // Reopen from disk and verify catalog & data survived.
    {
        let db = Database::open(&db_path).unwrap();
        let tables = db.execute("SHOW TABLES").unwrap();
        assert_eq!(
            tables,
            QueryResult::Rows {
                columns: vec!["id".into(), "table_name".into(), "columns".into()],
                rows: vec![vec![
                    Value::Integer(1),
                    Value::Text("users".into()),
                    Value::Integer(4),
                ]],
            }
        );

        let rows = db
            .execute("SELECT id, name, score FROM users ORDER BY id ASC")
            .unwrap();
        assert_eq!(
            rows,
            QueryResult::Rows {
                columns: vec!["id".into(), "name".into(), "score".into()],
                rows: vec![
                    vec![Value::Integer(1), Value::Text("alice".into()), Value::Float(95.5)],
                    vec![Value::Integer(2), Value::Text("bob".into()), Value::Float(99.0)],
                    vec![Value::Integer(3), Value::Text("carol".into()), Value::Float(88.0)],
                    vec![Value::Integer(5), Value::Text("eve".into()), Value::Null],
                ],
            }
        );

        db.execute("DROP TABLE users").unwrap();
        assert!(matches!(
            db.execute("SELECT * FROM users"),
            Err(DbError::TableNotFound(_))
        ));
    }
}

#[test]
// What to do: Verify SQL constraint and semantic errors (PK uniqueness, NOT NULL, type mismatch, unknown column).
// What it's doing: Creates `items` and asserts each invalid query yields the expected `DbError` variant.
fn test_constraints_and_error_handling() {
    let dir = TempDir::new().unwrap();
    let db = Database::open(dir.path().join("constraints.db")).unwrap();

    db.execute("CREATE TABLE items (id INT PRIMARY KEY, title TEXT NOT NULL)")
        .unwrap();
    db.execute("INSERT INTO items VALUES (1, 'bread')").unwrap();

    // Duplicate primary key
    let err = db
        .execute("INSERT INTO items VALUES (1, 'butter')")
        .unwrap_err();
    assert!(matches!(err, DbError::UniqueConstraintViolation(_)));

    // NOT NULL violation
    let err = db
        .execute("INSERT INTO items VALUES (2, NULL)")
        .unwrap_err();
    assert!(matches!(err, DbError::NullConstraintViolation(_)));

    // Type mismatch
    let err = db
        .execute("INSERT INTO items VALUES ('oops', 'jam')")
        .unwrap_err();
    assert!(matches!(err, DbError::TypeMismatch { .. }));

    // Unknown column
    let err = db
        .execute("SELECT missing FROM items")
        .unwrap_err();
    assert!(matches!(err, DbError::ColumnNotFound { .. }));
}

#[test]
// What to do: Verify explicit ROLLBACK, No-Wait table locking conflicts, checkpoint WAL truncation, and WAL crash recovery.
// What it's doing: Tests `s1` rollback, `s2` Deadlock on locked table, `checkpoint()`, and un-flushed insert surviving reopen.
fn test_transactions_rollback_locking_and_checkpoint() {
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("txn.db");

    {
        let db = Database::open(&db_path).unwrap();
        db.execute("CREATE TABLE accounts (id INT PRIMARY KEY, balance INT NOT NULL)")
            .unwrap();
        db.execute("INSERT INTO accounts VALUES (1, 100), (2, 200)")
            .unwrap();

        // Explicit rollback restores previous state
        {
            let mut s1 = db.session();
            s1.execute("BEGIN").unwrap();
            s1.execute("UPDATE accounts SET balance = 0 WHERE id = 1")
                .unwrap();
            s1.execute("INSERT INTO accounts VALUES (3, 300)").unwrap();

            // Concurrent session hits No-Wait lock conflict
            let mut s2 = db.session();
            s2.execute("BEGIN").unwrap();
            let lock_err = s2.execute("SELECT * FROM accounts").unwrap_err();
            assert!(matches!(lock_err, DbError::Deadlock(_)));
            s2.execute("ROLLBACK").unwrap();

            s1.execute("ROLLBACK").unwrap();
        }

        let res = db
            .execute("SELECT id, balance FROM accounts ORDER BY id ASC")
            .unwrap();
        assert_eq!(
            res,
            QueryResult::Rows {
                columns: vec!["id".into(), "balance".into()],
                rows: vec![
                    vec![Value::Integer(1), Value::Integer(100)],
                    vec![Value::Integer(2), Value::Integer(200)],
                ],
            }
        );

        // Checkpoint truncates WAL, then subsequent write still gets monotonic LSN > page_lsn
        db.checkpoint().unwrap();
        db.execute("INSERT INTO accounts VALUES (3, 300)").unwrap();
        // Deliberately DO NOT call flush/checkpoint here; reopen must recover row 3 via WAL!
    }

    let db = Database::open(&db_path).unwrap();
    let res = db
        .execute("SELECT id, balance FROM accounts ORDER BY id ASC")
        .unwrap();
    assert_eq!(
        res,
        QueryResult::Rows {
            columns: vec!["id".into(), "balance".into()],
            rows: vec![
                vec![Value::Integer(1), Value::Integer(100)],
                vec![Value::Integer(2), Value::Integer(200)],
                vec![Value::Integer(3), Value::Integer(300)],
            ],
        }
    );
}

#[test]
// What to do: Verify multi-page heap chaining and buffer pool eviction under a small pool (4 frames).
// What it's doing: Inserts 80 ~300B rows spanning >5 pages, flushes, reopens with pool size 4, and queries `id >= 75`.
fn test_multipage_heap_table_and_eviction() {
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("big.db");

    {
        // Small buffer pool (4 pages) forces frequent page eviction across a multi-page table.
        let db = Database::open_with_pool_size(&db_path, 4).unwrap();
        db.execute("CREATE TABLE logs (id INT PRIMARY KEY, payload TEXT NOT NULL)")
            .unwrap();

        let big_str = "x".repeat(300);
        for i in 0..80 {
            db.execute(&format!("INSERT INTO logs VALUES ({i}, '{big_str}-{i}')"))
                .unwrap();
        }
        assert!(db.num_pages() > 5);
        db.flush().unwrap();
    }

    let db = Database::open_with_pool_size(&db_path, 4).unwrap();
    let res = db
        .execute("SELECT id FROM logs WHERE id >= 75 ORDER BY id ASC")
        .unwrap();
    assert_eq!(
        res,
        QueryResult::Rows {
            columns: vec!["id".into()],
            rows: (75..80).map(|i| vec![Value::Integer(i)]).collect(),
        }
    );
}
