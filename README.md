# breadb

A minimal, disk-backed relational database engine in Rust featuring 4 KiB slotted pages, a CLOCK buffer pool, CRC32 Write-Ahead Logging with ARIES-style crash recovery, table-level 2PL transactions, a persistent Page 0 catalog, and a SQL query engine + REPL.

## Technical Documentation

See [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) for a detailed breakdown of the on-disk binary layouts, buffer pool eviction, WAL crash recovery, locking, and query execution pipeline.

## Quickstart

Launch the interactive SQL shell:

```bash
cargo run -p breadb-cli -- breadb.db
```

Example session:

```sql
CREATE TABLE users (id INT PRIMARY KEY, name TEXT NOT NULL, score FLOAT);
INSERT INTO users VALUES (1, 'alice', 95.5), (2, 'bob', 88.0);
SELECT id, name, score * 2 AS doubled FROM users WHERE score > 90 ORDER BY id ASC;
```

## Tests

Add integration tests as `tests/<topic>.rs`. Each `#[test]` function runs as an independent case, and the root package re-exports the database API (`breadb::Database`).

Run the full test suite with `cargo test --workspace`, or one test file with `cargo test --test breadb-engine_sql`.
