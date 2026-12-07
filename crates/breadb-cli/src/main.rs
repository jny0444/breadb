use std::env;

use breadb_exec::{Database, QueryResult};
use rustyline::{DefaultEditor, error::ReadlineError};

// What to do: Run the interactive REPL for opening a database, reading SQL/meta-commands, and flushing on exit.
// What it's doing: Opens DB (`args[1]` or `breadb.db`), prints recovery stats, loops `rustyline` buffering multi-line SQL until `;` or closed delimiters, and flushes on exit.
fn main() {
    let db_path = env::args().nth(1).unwrap_or_else(|| "breadb.db".to_string());
    let db = match Database::open(&db_path) {
        Ok(db) => db,
        Err(e) => {
            eprintln!("Failed to open database '{db_path}': {e}");
            std::process::exit(1);
        }
    };

    let stats = db.recovery_stats();
    println!("breadb v0.1.0 — opened '{db_path}' ({} pages)", db.num_pages());
    if stats.records_scanned > 0 {
        println!(
            "WAL recovery: scanned {} records (redone {}, undone {})",
            stats.records_scanned, stats.redone_ops, stats.undone_ops
        );
    }
    println!("Type SQL statements or .help for commands.\n");

    let mut rl = match DefaultEditor::new() {
        Ok(ed) => ed,
        Err(e) => {
            eprintln!("Failed to initialize REPL: {e}");
            std::process::exit(1);
        }
    };

    let mut session = db.session();
    let mut buffer = String::new();

    loop {
        let prompt = if buffer.is_empty() {
            if session.active_txn_id().is_some() {
                "breadb*> "
            } else {
                "breadb> "
            }
        } else {
            "   ...> "
        };

        match rl.readline(prompt) {
            Ok(line) => {
                let trimmed = line.trim();
                if buffer.is_empty() && trimmed.is_empty() {
                    continue;
                }

                if buffer.is_empty() && trimmed.starts_with('.') {
                    let _ = rl.add_history_entry(trimmed);
                    if !handle_meta_command(trimmed, &db) {
                        break;
                    }
                    continue;
                }

                if !buffer.is_empty() {
                    buffer.push('\n');
                }
                buffer.push_str(&line);

                // Execute immediately on `;` or single-line complete statement.
                let ready = trimmed.ends_with(';');
                if !ready && !trimmed.is_empty() {
                    // Allow running single-line SQL without a trailing semicolon too,
                    // unless an open quote or paren is obviously incomplete.
                    if has_unclosed_delimiters(&buffer) {
                        continue;
                    }
                }

                let sql = std::mem::take(&mut buffer);
                let _ = rl.add_history_entry(sql.trim());
                match session.execute(&sql) {
                    Ok(res) => print_result(&res),
                    Err(e) => eprintln!("Error: {e}"),
                }
            }
            Err(ReadlineError::Interrupted) => {
                buffer.clear();
                println!("^C");
            }
            Err(ReadlineError::Eof) => break,
            Err(e) => {
                eprintln!("Readline error: {e}");
                break;
            }
        }
    }

    if let Err(e) = db.flush() {
        eprintln!("Warning: failed to flush database on exit: {e}");
    }
}

// What to do: Execute a dot meta-command (`.help`, `.tables`, `.schema`, `.checkpoint`, `.quit`/`.exit`) and report whether the REPL should continue.
// What it's doing: Splits whitespace, executes the command against `db`, prints output/errors, and returns `false` only on `.quit`/`.exit`.
fn handle_meta_command(cmd: &str, db: &Database) -> bool {
    let mut parts = cmd.split_whitespace();
    match parts.next().unwrap_or("") {
        ".quit" | ".exit" => return false,
        ".help" => {
            println!("Meta-commands:");
            println!("  .help            Show this help");
            println!("  .tables          List all tables");
            println!("  .schema <table>  Show table columns and types");
            println!("  .checkpoint      Flush dirty pages and truncate WAL");
            println!("  .quit / .exit    Exit the shell");
        }
        ".tables" => {
            let tables = db.list_tables();
            if tables.is_empty() {
                println!("(no tables)");
            } else {
                for t in tables {
                    println!(
                        "{} (id={}, first_page={})",
                        t.name, t.id.0, t.first_page_id.0
                    );
                }
            }
        }
        ".schema" => {
            let Some(name) = parts.next() else {
                eprintln!("Usage: .schema <table>");
                return true;
            };
            match db.get_table(name) {
                Ok(info) => {
                    println!("TABLE {} (id={}):", info.name, info.id.0);
                    for col in info.schema.columns() {
                        let mut attrs = Vec::new();
                        if col.is_primary_key {
                            attrs.push("PRIMARY KEY");
                        } else if !col.nullable {
                            attrs.push("NOT NULL");
                        }
                        if attrs.is_empty() {
                            println!("  {} {}", col.name, col.data_type);
                        } else {
                            println!("  {} {} {}", col.name, col.data_type, attrs.join(" "));
                        }
                    }
                }
                Err(e) => eprintln!("Error: {e}"),
            }
        }
        ".checkpoint" => match db.checkpoint() {
            Ok(()) => println!("Checkpoint complete."),
            Err(e) => eprintln!("Error: {e}"),
        },
        other => eprintln!("Unknown command '{other}'. Type .help for help."),
    }
    true
}

// What to do: Format and print a `QueryResult` (message, affected count, or ASCII table) to stdout.
// What it's doing: Computes per-column max widths from headers and stringified cells, then prints bordered rows and row count.
fn print_result(res: &QueryResult) {
    match res {
        QueryResult::Message(msg) => println!("{msg}"),
        QueryResult::Affected(n) => println!("{n} row(s) affected"),
        QueryResult::Rows { columns, rows } => {
            if columns.is_empty() {
                return;
            }
            let mut widths: Vec<usize> = columns.iter().map(|c| c.len()).collect();
            let str_rows: Vec<Vec<String>> = rows
                .iter()
                .map(|r| {
                    r.iter()
                        .enumerate()
                        .map(|(i, v)| {
                            let s = v.to_string();
                            if i < widths.len() {
                                widths[i] = widths[i].max(s.len());
                            }
                            s
                        })
                        .collect()
                })
                .collect();

            print_separator(&widths);
            print!("|");
            for (i, col) in columns.iter().enumerate() {
                print!(" {:<width$} |", col, width = widths[i]);
            }
            println!();
            print_separator(&widths);

            for row in &str_rows {
                print!("|");
                for (i, cell) in row.iter().enumerate() {
                    print!(" {:<width$} |", cell, width = widths[i]);
                }
                println!();
            }
            print_separator(&widths);
            println!("({} row(s))", str_rows.len());
        }
    }
}

fn print_separator(widths: &[usize]) {
    print!("+");
    for w in widths {
        print!("{:-<width$}+", "", width = w + 2);
    }
    println!();
}

// What to do: Detect whether a buffered SQL input still has an unclosed `'...'` string or `(` parenthesis.
// What it's doing: Scans chars tracking single-quote state (skipping `''` escapes) and paren depth; ignores `"` identifiers and `--` comments.
fn has_unclosed_delimiters(s: &str) -> bool {
    let mut in_single = false;
    let mut paren_depth: i32 = 0;
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\'' {
            if in_single && chars.peek() == Some(&'\'') {
                chars.next();
            } else {
                in_single = !in_single;
            }
        } else if !in_single {
            if c == '(' {
                paren_depth += 1;
            } else if c == ')' {
                paren_depth -= 1;
            }
        }
    }
    in_single || paren_depth > 0
}
