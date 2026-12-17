# breadb Technical Architecture

`breadb` is a minimal, disk-backed, ACID-capable relational database engine written in Rust. It uses a 4 KiB slotted-page heap storage format, a CLOCK buffer pool manager, a CRC32-checksummed Write-Ahead Log (WAL) with ARIES-style 3-phase crash recovery, table-level Two-Phase Locking, a persistent system catalog stored inside Page 0, and a Volcano-style pull-based SQL execution engine.

---

## 1. Crate Architecture

The workspace is structured as an acyclic layered DAG:

```mermaid
flowchart TD
    CLI["breadb-cli (REPL)"] --> EXEC["breadb-exec (Database, Session, Heap, Volcano Executors)"]
    ROOT["breadb (Facade & Integration Tests)"] --> EXEC
    EXEC --> PLANNER["breadb-planner (Binder & Logical/Physical Plan)"]
    EXEC --> CATALOG["breadb-catalog (Page 0 System Catalog)"]
    EXEC --> TXN["breadb-txn (2PL LockManager, TxnManager, Recovery)"]
    PLANNER --> PARSER["breadb-parser (Lexer, AST, Recursive-Descent Parser)"]
    PLANNER --> CATALOG
    CATALOG --> TXN
    TXN --> STORAGE["breadb-storage (DiskManager, BufferPool, SlottedPage)"]
    TXN --> WAL["breadb-wal (WalManager, WalRecord, CRC32)"]
    PARSER --> CORE["breadb-core (Types, Schema, Tuple, IDs, Errors)"]
    STORAGE --> CORE
    WAL --> CORE
```

| Crate | Responsibility |
| :--- | :--- |
| `breadb-core` | Core primitives: `PAGE_SIZE = 4096`, `DataType`, `Value`, `Column`, `Schema`, `Tuple`, strongly-typed IDs (`PageId`, `SlotId`, `RowId`, `Lsn`, `TxnId`, `TableId`), and `DbError`. |
| `breadb-storage` | Page-oriented file I/O (`DiskManager`), fixed-size frame cache with CLOCK eviction (`BufferPoolManager`), and 4 KiB `SlottedPage` layout. |
| `breadb-wal` | Binary Write-Ahead Log framing with CRC32 integrity checks (`WalRecord`, `LogPayload`) and append/flush/scan/truncate management (`WalManager`). |
| `breadb-txn` | Transaction lifecycle (`begin`, `commit`, `abort`, `checkpoint`), No-Wait table-level 2PL (`LockManager`), and ARIES-style crash recovery (`recover_from_wal`). |
| `breadb-catalog` | Persistent system catalog stored on Page `0` (plus overflow pages) tracking table schemas, IDs, and heap page chains (`Catalog`, `TableInfo`). |
| `breadb-parser` | Hand-written SQL lexer (`tokenize`) and recursive-descent parser (`parse_sql`, `parse_statements`). |
| `breadb-planner` | Name resolution, type/constraint validation, constant folding, and expression binding (`plan_statement`, `BoundExpr`, `eval_bound_expr`). |
| `breadb-exec` | Heap table mutations (`insert_tuple`, `delete_tuple`, `scan_table`), Volcano pull-based query operators, and the public `Database` / `Session` API. |
| `breadb-cli` | Interactive `rustyline` SQL shell (`breadb [db_path]`) with formatted ASCII tables and `.help` / `.tables` / `.schema` / `.checkpoint` meta-commands. |

---

## 2. On-Disk Storage & Binary Formats

A database consists of two files:
1. `<path>` — the heap & catalog page file, divided into `4096`-byte (`PAGE_SIZE`) blocks. Page `n` resides at byte offset `n * 4096`.
2. `<path>.wal` — the sequential Write-Ahead Log file.

### 2.1 Slotted Page Layout (`SlottedPage`)

Every page in the database file (including Catalog Page `0` and all table heap pages) uses the same 4 KiB slotted-page layout:

```text
 0                   4                   8                   16        18        20
 +-------------------+-------------------+-------------------+---------+---------+
 |   page_id (4B)    | next_page_id (4B) |     lsn (8B)      |slot_cnt |free_end |
 +-------------------+-------------------+-------------------+---------+---------+
 | Slot 0: (off 2B, len 2B) | Slot 1: (off 2B, len 2B) | ...                     |
 |--------------------------+--------------------------+------------------------>|
 |                                                                               |
 |                             FREE SPACE                                        |
 |                                                                               |
 |<------------------------------------------------------------------------------|
 |                                    ... | Tuple 1 bytes | Tuple 0 bytes        |
 +-------------------------------------------------------------------------------+ 4096
```

- **Header (`20` bytes, Little Endian)**:
  - `page_id` (`u32`): Page's own identifier.
  - `next_page_id` (`u32`): Next page in the table's singly-linked heap chain (`u32::MAX` = `PageId::INVALID`).
  - `lsn` (`u64`): Log Sequence Number of the most recent WAL record applied to this page (used to make REDO idempotent).
  - `slot_count` (`u16`): Number of entries in the slot directory starting at byte `20`.
  - `free_space_end` (`u16`): Byte offset where tuple payloads currently begin (initialized to `4096`).
- **Slot Directory (`4` bytes per slot)**:
  - Stores `(offset: u16, length: u16)`.
  - A deleted slot is marked `(0, 0)`. Empty tuples (`len == 0`, `offset > 0`) remain distinguishable from deleted slots.
  - `insert` scans for the first `(0, 0)` slot to reuse before appending a new slot; `delete` zeroes the slot and immediately compacts remaining tuple payloads toward byte `4096` so free space remains contiguous while preserving all surviving `SlotId`s (and therefore external `RowId`s).
  - `insert_at(slot_id, bytes)` and `delete_if_present(slot_id)` allow WAL REDO/UNDO to mutate exact slots deterministically.

### 2.2 Tuple & Value Wire Encoding

In `breadb-core`:
- **`Tuple`**: `[column_count: u16 LE][Value_0][Value_1]...`
- **`Value`**: tagged binary encoding:
  - `0` -> `Null` (1 byte total)
  - `1` -> `Boolean` + `u8` (`0` or `1`)
  - `2` -> `Integer` + `i64` LE
  - `3` -> `Float` + `f64` LE
  - `4` -> `Text` + `u32` LE byte length + UTF-8 bytes

### 2.3 WAL Record Frame (`WalRecord`)

Each WAL record has a fixed `25`-byte header followed by a variable-length payload:

```text
 0         4           8         16         24    25
 +---------+-----------+---------+----------+-----+----------------------+
 | crc32   | total_len |   lsn   |  txn_id  | tag |       payload        |
 |  (4B)   |   (4B)    |  (8B)   |   (8B)   |(1B) | (total_len - 25 B)   |
 +---------+-----------+---------+----------+-----+----------------------+
           |<------------------ CRC32 covered region ------------------->|
```

| Tag | `LogPayload` Variant | Payload Layout | Purpose |
| :--- | :--- | :--- | :--- |
| `1` | `Begin` | empty | Marks transaction start |
| `2` | `Commit` | empty | Marks durable commit point |
| `3` | `Abort` | empty | Marks completed rollback |
| `4` | `Checkpoint` | empty | Marks clean buffer flush point |
| `5` | `PageInit` | `page_id (4B)` | Initializes a fresh slotted page |
| `6` | `Insert` | `page_id (4B) + slot_id (2B) + len (4B) + tuple_bytes` | Redo & Undo (contains full inserted bytes) |
| `7` | `Delete` | `page_id (4B) + slot_id (2B) + len (4B) + old_tuple_bytes` | Redo & Undo (`old_tuple_bytes` restores row on rollback) |
| `8` | `LinkPage` | `page_id (4B) + next_page_id (4B)` | Links a new tail page onto a table/catalog chain |

---

## 3. Buffer Pool & Page Replacement (`BufferPoolManager`)

`BufferPoolManager` manages a fixed array of `N` `Frame`s (default `64` in `Database::open`):
- Each `Frame` holds `page_id: Mutex<Option<PageId>>`, `pin_count: AtomicU32`, `is_dirty: AtomicBool`, `ref_bit: AtomicBool`, and `data: RwLock<[u8; 4096]>`.
- Callers access pages via RAII `PageReadGuard` / `PageWriteGuard`, which hold the frame's `RwLock` and automatically decrement `pin_count` on `Drop`.
- **CLOCK Eviction (`acquire_frame`)**:
  1. Pops from `free_frames` if available.
  2. Otherwise sweeps `clock_hand` up to `2 * N` steps:
     - Skips pinned frames (`pin_count > 0`).
     - If `ref_bit` is `true`, clears it to `false` (second chance) and advances.
     - Otherwise selects the frame as victim; if `is_dirty`, writes the page back to `DiskManager` before removing it from `page_table`.
  3. Returns `DbError::BufferPoolFull` if all frames remain pinned after two passes.

---

## 4. Persistent System Catalog (`Catalog`)

Page `0` (`CATALOG_ROOT_PAGE`) is reserved as the system catalog root:
- On a brand-new database (`bpm.num_pages() == 0`), `Catalog::open_or_init` allocates Page `0`, initializes it as a `SlottedPage`, logs `PageInit(0)`, and flushes both WAL and Page `0`.
- Each table is stored as a serialized `TableInfo` entry inside Page `0`'s slotted-page chain (overflowing via `next_page_id` if needed):
  - `table_id (u32)`, `first_page_id (u32)`, `name`, and column definitions (`name`, `DataType` tag, `nullable` & `is_primary_key` bitflags).
- Because catalog mutations use `SlottedPage` + `TransactionManager`, `CREATE TABLE` and `DROP TABLE` are transactional and WAL-recoverable.
- On startup (`Catalog::reload`), `Catalog` scans Page `0`'s chain and walks each table's `first_page_id -> next_page_id` chain to determine its `last_page_id`.

---

## 5. Transactions, Locking & Crash Recovery

### 5.1 Two-Phase Locking (`LockManager`)

`LockManager` enforces table-level strict Two-Phase Locking (`Shared` for `SELECT`, `Exclusive` for `INSERT`/`UPDATE`/`DELETE`/`DROP TABLE`) using a **No-Wait** policy:
- Multiple transactions may hold `Shared` locks concurrently on the same table.
- Any conflicting lock request (e.g., `Exclusive` while another transaction holds `Shared` or `Exclusive`) immediately returns `Err(DbError::Deadlock(txn_id))` rather than blocking, preventing deadlocks across both concurrent and single-threaded interleaved sessions.
- All locks held by a transaction are released together in `commit` or `abort`.

### 5.2 Runtime Commit & Abort (`TransactionManager`)

- **Commit (`commit`)**: Appends `LogPayload::Commit` and calls `wal.flush_up_to(commit_lsn)` (`fsync`), guaranteeing durability without needing to flush dirty data pages immediately (No-Force / Steal).
- **Abort (`abort`)**: Walks the transaction's in-memory `undo_log` in reverse, applying `delete_if_present` for `Insert` and `insert_at` for `Delete`. It then appends `LogPayload::Abort`, updates `page.set_lsn(abort_lsn)` and flushes touched pages, and flushes the WAL before releasing locks.
- **Checkpoint (`checkpoint`)**: Logs `LogPayload::Checkpoint`, flushes the WAL and all dirty buffer pool pages (`bpm.flush_all()`), and truncates the WAL if no transactions are active.

### 5.3 ARIES-Style 3-Phase Crash Recovery (`recover_from_wal`)

When `Database::open` starts:
1. **Torn-Tail Cleanup (`WalManager::open`)**: Scans records from byte `0`, verifying each record's CRC32 checksum. If a crash left a partial/corrupted tail after a valid prefix, the WAL file is truncated cleanly to the last valid record boundary.
2. **Phase 1 — Analysis**: Scans all intact WAL records to identify **loser transactions** (transactions with `Begin` or data records that lack a matching `Commit` or `Abort`).
3. **Phase 2 — Redo**: Scans forward in LSN order. For each `PageInit`, `LinkPage`, `Insert`, or `Delete`, fetches the target page and applies the operation **only if `page.lsn() < rec.lsn`**, then sets `page.set_lsn(rec.lsn)`. This makes Redo idempotent and brings the database to the exact pre-crash state (including uncommitted changes that were evicted/stolen to disk).
4. **Phase 3 — Undo**: Scans backward in LSN order for records belonging to loser transactions, applying inverse operations (`Insert` -> `delete_if_present`, `Delete` -> `insert_at`), appends `LogPayload::Abort` for each loser, and flushes pages + WAL.
5. **Monotonic LSN Guard (`ensure_monotonic_lsn`)**: Scans page headers on disk (`0..num_pages`) and advances `WalManager::next_lsn` to `max(wal_lsn, max_page_lsn) + 1`. This prevents newly assigned LSNs from ever falling behind a persisted `page.lsn` after a prior `checkpoint()` truncated the WAL.

---

## 6. SQL Pipeline & Query Execution

Every SQL string flows through four stages inside `Session::execute`:

```text
SQL text ─▶ Lexer ─▶ Recursive-Descent Parser ─▶ Binder/Planner ─▶ Volcano Executors
           (Tokens)       (Statement AST)          (Bound Plan)       (QueryResult)
```

1. **Lexer & Parser (`breadb-parser`)**:
   - Tokenizes keywords, identifiers (including `"quoted"`), integer/float/string literals (`''` escaping), operators, and `--` comments.
   - Recursive-descent statement parser + precedence-climbing expression parser (`OR` < `AND` < `NOT` < comparisons/`IS [NOT] NULL` < `+`/`-` < `*`/`/` < unary `-` < primary).
2. **Binder & Planner (`breadb-planner`)**:
   - Resolves table and column names (case-insensitively) against `Catalog`, validates `INSERT` column mappings, folds constant expressions, and validates types/`NOT NULL` constraints via `Schema::validate_values`.
   - Produces a `Plan` containing `BoundExpr`s indexed directly into table column positions.
3. **Volcano Execution Pipeline (`breadb-exec`)**:
   - `SELECT` builds a pull-based iterator tree implementing `Executor::next(&mut self) -> Result<Option<Tuple>>`:
     ```text
     LimitExecutor ─▶ ProjectionExecutor ─▶ [SortExecutor] ─▶ [FilterExecutor] ─▶ SeqScanExecutor
     ```
   - `FilterExecutor` evaluates predicates under **SQL three-valued logic** (`NULL` propagates through comparisons/arithmetic, `FALSE AND NULL -> FALSE`, `TRUE OR NULL -> TRUE`, and only `Value::Boolean(true)` passes the filter).
   - `INSERT` and `UPDATE` enforce single-column `PRIMARY KEY` uniqueness (`DbError::UniqueConstraintViolation`). `UPDATE` is executed as a `Delete` + `Insert` pair so every modification uses the WAL-logged `Delete` / `Insert` records cleanly.
   - Implicit statements run inside an auto-started transaction that commits on success and aborts automatically on error. Explicit `BEGIN` / `COMMIT` / `ROLLBACK` transactions are tracked per `Session` (auto-aborting on `Drop` if left uncommitted).

---

## 7. Quickstart & Testing

Run the interactive REPL:
```bash
cargo run -p breadb-cli -- mydata.db
```

Run the full workspace test suite (including slotted page, WAL recovery, and end-to-end SQL integration tests):
```bash
cargo test --workspace
```
