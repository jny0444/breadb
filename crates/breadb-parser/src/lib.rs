pub mod ast;
pub mod lexer;

use breadb_core::{DataType, DbError, Result, Value};

pub use ast::{
    Assignment, BinaryOp, ColumnDef, Expr, OrderByExpr, SelectItem, Statement, UnaryOp,
};
use lexer::{Keyword, Token, TokenKind, tokenize};

// What to do: Parse a SQL string containing exactly one statement into an AST `Statement`.
// What it's doing: Calls `parse_statements`, errors on 0 or >1 statements, and returns the single parsed Statement.
pub fn parse_sql(sql: &str) -> Result<Statement> {
    let mut stmts = parse_statements(sql)?;
    match stmts.len() {
        0 => Err(DbError::SyntaxError {
            pos: 0,
            message: "Empty SQL input".into(),
        }),
        1 => Ok(stmts.pop().unwrap()),
        _ => Err(DbError::SyntaxError {
            pos: 0,
            message: "Expected a single SQL statement".into(),
        }),
    }
}

// What to do: Parse zero or more semicolon-delimited SQL statements into a `Vec<Statement>`.
// What it's doing: Tokenizes `sql`, skips leading/extra `;`, parses each statement via `parse_statement`, and requires `;` or EOF between statements.
pub fn parse_statements(sql: &str) -> Result<Vec<Statement>> {
    let tokens = tokenize(sql)?;
    let mut parser = Parser { tokens, pos: 0 };
    let mut stmts = Vec::new();
    while !parser.at_eof() {
        while parser.eat(&TokenKind::Semicolon) {}
        if parser.at_eof() {
            break;
        }
        stmts.push(parser.parse_statement()?);
        if !parser.at_eof() && !parser.eat(&TokenKind::Semicolon) {
            return Err(parser.err("Expected ';' between statements"));
        }
    }
    Ok(stmts)
}

struct Parser {
    tokens: Vec<Token>,
    pos: usize,
}

impl Parser {
    fn peek(&self) -> &Token {
        &self.tokens[self.pos]
    }

    fn at_eof(&self) -> bool {
        matches!(self.peek().kind, TokenKind::Eof)
    }

    fn advance(&mut self) -> &Token {
        let tok = &self.tokens[self.pos];
        if self.pos + 1 < self.tokens.len() {
            self.pos += 1;
        }
        tok
    }

    fn err(&self, message: impl Into<String>) -> DbError {
        DbError::SyntaxError {
            pos: self.peek().pos,
            message: message.into(),
        }
    }

    fn eat(&mut self, kind: &TokenKind) -> bool {
        if &self.peek().kind == kind {
            self.advance();
            true
        } else {
            false
        }
    }

    fn eat_kw(&mut self, kw: Keyword) -> bool {
        self.eat(&TokenKind::Keyword(kw))
    }

    fn expect_kw(&mut self, kw: Keyword) -> Result<()> {
        if self.eat_kw(kw) {
            Ok(())
        } else {
            Err(self.err(format!("Expected keyword {kw:?}")))
        }
    }

    fn expect(&mut self, kind: &TokenKind) -> Result<()> {
        if self.eat(kind) {
            Ok(())
        } else {
            Err(self.err(format!("Expected {kind:?}")))
        }
    }

    fn expect_ident(&mut self) -> Result<String> {
        match &self.peek().kind {
            TokenKind::Ident(s) => {
                let out = s.clone();
                self.advance();
                Ok(out)
            }
            _ => Err(self.err("Expected identifier")),
        }
    }

    // What to do: Dispatch the next token to the appropriate statement-level parser.
    // What it's doing: Peeks the leading keyword (`CREATE`, `DROP`, `SHOW`, `INSERT`, `SELECT`, `UPDATE`, `DELETE`, `BEGIN`, `COMMIT`, `ROLLBACK`/`ABORT`) and delegates.
    fn parse_statement(&mut self) -> Result<Statement> {
        match &self.peek().kind {
            TokenKind::Keyword(Keyword::Create) => self.parse_create_table(),
            TokenKind::Keyword(Keyword::Drop) => self.parse_drop_table(),
            TokenKind::Keyword(Keyword::Show) => {
                self.advance();
                self.expect_kw(Keyword::Tables)?;
                Ok(Statement::ShowTables)
            }
            TokenKind::Keyword(Keyword::Insert) => self.parse_insert(),
            TokenKind::Keyword(Keyword::Select) => self.parse_select(),
            TokenKind::Keyword(Keyword::Update) => self.parse_update(),
            TokenKind::Keyword(Keyword::Delete) => self.parse_delete(),
            TokenKind::Keyword(Keyword::Begin) => {
                self.advance();
                self.eat_kw(Keyword::Transaction);
                Ok(Statement::Begin)
            }
            TokenKind::Keyword(Keyword::Commit) => {
                self.advance();
                self.eat_kw(Keyword::Transaction);
                Ok(Statement::Commit)
            }
            TokenKind::Keyword(Keyword::Rollback) | TokenKind::Keyword(Keyword::Abort) => {
                self.advance();
                self.eat_kw(Keyword::Transaction);
                Ok(Statement::Rollback)
            }
            _ => Err(self.err("Expected SQL statement")),
        }
    }

    // What to do: Parse `CREATE TABLE [IF NOT EXISTS] <name> (<col defs>)`.
    // What it's doing: Parses optional `IF NOT EXISTS`, table name, and comma-separated `ColumnDef`s with `PRIMARY KEY`, `NOT NULL`, or `NULL` constraints.
    fn parse_create_table(&mut self) -> Result<Statement> {
        self.expect_kw(Keyword::Create)?;
        self.expect_kw(Keyword::Table)?;

        let if_not_exists = if self.eat_kw(Keyword::If) {
            self.expect_kw(Keyword::Not)?;
            self.expect_kw(Keyword::Exists)?;
            true
        } else {
            false
        };

        let name = self.expect_ident()?;
        self.expect(&TokenKind::LParen)?;

        let mut columns = Vec::new();
        loop {
            let col_name = self.expect_ident()?;
            let data_type = self.parse_data_type()?;
            let mut nullable = true;
            let mut is_primary_key = false;

            loop {
                if self.eat_kw(Keyword::Primary) {
                    self.expect_kw(Keyword::Key)?;
                    is_primary_key = true;
                    nullable = false;
                } else if self.eat_kw(Keyword::Not) {
                    self.expect_kw(Keyword::Null)?;
                    nullable = false;
                } else if self.eat_kw(Keyword::Null) {
                    nullable = true;
                } else {
                    break;
                }
            }

            columns.push(ColumnDef {
                name: col_name,
                data_type,
                nullable,
                is_primary_key,
            });

            if !self.eat(&TokenKind::Comma) {
                break;
            }
        }

        self.expect(&TokenKind::RParen)?;
        Ok(Statement::CreateTable {
            name,
            if_not_exists,
            columns,
        })
    }

    // What to do: Parse a SQL column data type token (with optional `VARCHAR(N)` length).
    // What it's doing: Maps INT/INTEGER, FLOAT/REAL/DOUBLE, TEXT/VARCHAR (skipping optional `(N)`), and BOOL/BOOLEAN to `DataType`.
    fn parse_data_type(&mut self) -> Result<DataType> {
        let dt = match &self.peek().kind {
            TokenKind::Keyword(Keyword::Int | Keyword::Integer) => DataType::Integer,
            TokenKind::Keyword(Keyword::Float | Keyword::Real | Keyword::Double) => DataType::Float,
            TokenKind::Keyword(Keyword::Text | Keyword::Varchar) => DataType::Text,
            TokenKind::Keyword(Keyword::Bool | Keyword::Boolean) => DataType::Boolean,
            _ => return Err(self.err("Expected column data type (INT, FLOAT, TEXT, BOOLEAN)")),
        };
        self.advance();
        // Allow optional VARCHAR(N) length specifier cleanly.
        if dt == DataType::Text && self.eat(&TokenKind::LParen) {
            match self.peek().kind {
                TokenKind::Int(_) => {
                    self.advance();
                }
                _ => return Err(self.err("Expected length inside VARCHAR(...)")),
            }
            self.expect(&TokenKind::RParen)?;
        }
        Ok(dt)
    }

    // What to do: Parse `DROP TABLE [IF EXISTS] <name>`.
    // What it's doing: Consumes `DROP TABLE`, checks optional `IF EXISTS`, and reads the table identifier.
    fn parse_drop_table(&mut self) -> Result<Statement> {
        self.expect_kw(Keyword::Drop)?;
        self.expect_kw(Keyword::Table)?;
        let if_exists = if self.eat_kw(Keyword::If) {
            self.expect_kw(Keyword::Exists)?;
            true
        } else {
            false
        };
        let name = self.expect_ident()?;
        Ok(Statement::DropTable { name, if_exists })
    }

    // What to do: Parse `INSERT INTO <table> [(cols)] VALUES (...), (...)`.
    // What it's doing: Parses table name, optional parenthesized column list, and one or more parenthesized expression row tuples.
    fn parse_insert(&mut self) -> Result<Statement> {
        self.expect_kw(Keyword::Insert)?;
        self.expect_kw(Keyword::Into)?;
        let table = self.expect_ident()?;

        let columns = if self.eat(&TokenKind::LParen) {
            let mut cols = Vec::new();
            loop {
                cols.push(self.expect_ident()?);
                if !self.eat(&TokenKind::Comma) {
                    break;
                }
            }
            self.expect(&TokenKind::RParen)?;
            Some(cols)
        } else {
            None
        };

        self.expect_kw(Keyword::Values)?;
        let mut values = Vec::new();
        loop {
            self.expect(&TokenKind::LParen)?;
            let mut row = Vec::new();
            loop {
                row.push(self.parse_expr()?);
                if !self.eat(&TokenKind::Comma) {
                    break;
                }
            }
            self.expect(&TokenKind::RParen)?;
            values.push(row);
            if !self.eat(&TokenKind::Comma) {
                break;
            }
        }

        Ok(Statement::Insert {
            table,
            columns,
            values,
        })
    }

    // What to do: Parse `SELECT <items> FROM <table> [WHERE expr] [ORDER BY ...] [LIMIT n]`.
    // What it's doing: Parses `*` or aliased expressions, requires `FROM <table>`, then parses optional `WHERE`, `ORDER BY col [ASC|DESC]`, and non-negative `LIMIT`.
    fn parse_select(&mut self) -> Result<Statement> {
        self.expect_kw(Keyword::Select)?;
        let mut columns = Vec::new();
        loop {
            if self.eat(&TokenKind::Star) {
                columns.push(SelectItem::Wildcard);
            } else {
                let expr = self.parse_expr()?;
                let alias = if self.eat_kw(Keyword::As) {
                    Some(self.expect_ident()?)
                } else {
                    None
                };
                columns.push(SelectItem::Expr { expr, alias });
            }
            if !self.eat(&TokenKind::Comma) {
                break;
            }
        }

        self.expect_kw(Keyword::From)?;
        let from = self.expect_ident()?;

        let filter = if self.eat_kw(Keyword::Where) {
            Some(self.parse_expr()?)
        } else {
            None
        };

        let mut order_by = Vec::new();
        if self.eat_kw(Keyword::Order) {
            self.expect_kw(Keyword::By)?;
            loop {
                let column = self.expect_ident()?;
                let asc = if self.eat_kw(Keyword::Desc) {
                    false
                } else {
                    self.eat_kw(Keyword::Asc);
                    true
                };
                order_by.push(OrderByExpr { column, asc });
                if !self.eat(&TokenKind::Comma) {
                    break;
                }
            }
        }

        let limit = if self.eat_kw(Keyword::Limit) {
            match self.peek().kind {
                TokenKind::Int(n) if n >= 0 => {
                    self.advance();
                    Some(n as usize)
                }
                _ => return Err(self.err("Expected non-negative integer after LIMIT")),
            }
        } else {
            None
        };

        Ok(Statement::Select {
            columns,
            from,
            filter,
            order_by,
            limit,
        })
    }

    // What to do: Parse `UPDATE <table> SET col = expr, ... [WHERE expr]`.
    // What it's doing: Parses table name, one or more `col = expr` assignments after `SET`, and an optional `WHERE` predicate.
    fn parse_update(&mut self) -> Result<Statement> {
        self.expect_kw(Keyword::Update)?;
        let table = self.expect_ident()?;
        self.expect_kw(Keyword::Set)?;

        let mut assignments = Vec::new();
        loop {
            let column = self.expect_ident()?;
            self.expect(&TokenKind::Eq)?;
            let value = self.parse_expr()?;
            assignments.push(Assignment { column, value });
            if !self.eat(&TokenKind::Comma) {
                break;
            }
        }

        let filter = if self.eat_kw(Keyword::Where) {
            Some(self.parse_expr()?)
        } else {
            None
        };

        Ok(Statement::Update {
            table,
            assignments,
            filter,
        })
    }

    // What to do: Parse `DELETE FROM <table> [WHERE expr]`.
    // What it's doing: Consumes `DELETE FROM <table>` and an optional `WHERE` filter expression.
    fn parse_delete(&mut self) -> Result<Statement> {
        self.expect_kw(Keyword::Delete)?;
        self.expect_kw(Keyword::From)?;
        let table = self.expect_ident()?;
        let filter = if self.eat_kw(Keyword::Where) {
            Some(self.parse_expr()?)
        } else {
            None
        };
        Ok(Statement::Delete { table, filter })
    }

    fn parse_expr(&mut self) -> Result<Expr> {
        self.parse_or()
    }

    // What to do: Parse left-associative `OR` boolean expressions (lowest precedence).
    // What it's doing: Parses an `AND` operand, then loops on `OR` tokens building left-nested `Expr::Binary`.
    fn parse_or(&mut self) -> Result<Expr> {
        let mut left = self.parse_and()?;
        while self.eat_kw(Keyword::Or) {
            let right = self.parse_and()?;
            left = Expr::Binary {
                left: Box::new(left),
                op: BinaryOp::Or,
                right: Box::new(right),
            };
        }
        Ok(left)
    }

    // What to do: Parse left-associative `AND` boolean expressions.
    // What it's doing: Parses a `NOT` operand, then loops on `AND` tokens building left-nested `Expr::Binary`.
    fn parse_and(&mut self) -> Result<Expr> {
        let mut left = self.parse_not()?;
        while self.eat_kw(Keyword::And) {
            let right = self.parse_not()?;
            left = Expr::Binary {
                left: Box::new(left),
                op: BinaryOp::And,
                right: Box::new(right),
            };
        }
        Ok(left)
    }

    // What to do: Parse prefix `NOT` expressions or fall through to comparisons.
    // What it's doing: Consumes `NOT` recursively into `Expr::Unary(Not, ...)`, otherwise calls `parse_comparison`.
    fn parse_not(&mut self) -> Result<Expr> {
        if self.eat_kw(Keyword::Not) {
            let expr = self.parse_not()?;
            Ok(Expr::Unary {
                op: UnaryOp::Not,
                expr: Box::new(expr),
            })
        } else {
            self.parse_comparison()
        }
    }

    // What to do: Parse `IS [NOT] NULL` or binary comparison operators (`=`, `!=`/`<>`, `<`, `<=`, `>`, `>=`).
    // What it's doing: Parses left term; handles `IS [NOT] NULL` immediately, or consumes one non-associative comparison op + right term.
    fn parse_comparison(&mut self) -> Result<Expr> {
        let mut left = self.parse_term()?;
        if self.eat_kw(Keyword::Is) {
            let negated = self.eat_kw(Keyword::Not);
            self.expect_kw(Keyword::Null)?;
            return Ok(Expr::IsNull {
                expr: Box::new(left),
                negated,
            });
        }

        let op = match self.peek().kind {
            TokenKind::Eq => Some(BinaryOp::Eq),
            TokenKind::Neq => Some(BinaryOp::Neq),
            TokenKind::Lt => Some(BinaryOp::Lt),
            TokenKind::Lte => Some(BinaryOp::Lte),
            TokenKind::Gt => Some(BinaryOp::Gt),
            TokenKind::Gte => Some(BinaryOp::Gte),
            _ => None,
        };

        if let Some(op) = op {
            self.advance();
            let right = self.parse_term()?;
            left = Expr::Binary {
                left: Box::new(left),
                op,
                right: Box::new(right),
            };
        }
        Ok(left)
    }

    // What to do: Parse left-associative addition and subtraction (`+`, `-`).
    // What it's doing: Parses a `factor`, then loops on `+`/`-` tokens building left-nested `Expr::Binary`.
    fn parse_term(&mut self) -> Result<Expr> {
        let mut left = self.parse_factor()?;
        loop {
            let op = match self.peek().kind {
                TokenKind::Plus => BinaryOp::Add,
                TokenKind::Minus => BinaryOp::Sub,
                _ => break,
            };
            self.advance();
            let right = self.parse_factor()?;
            left = Expr::Binary {
                left: Box::new(left),
                op,
                right: Box::new(right),
            };
        }
        Ok(left)
    }

    // What to do: Parse left-associative multiplication and division (`*`, `/`).
    // What it's doing: Parses a `unary` operand, then loops on `*`/`/` tokens building left-nested `Expr::Binary`.
    fn parse_factor(&mut self) -> Result<Expr> {
        let mut left = self.parse_unary()?;
        loop {
            let op = match self.peek().kind {
                TokenKind::Star => BinaryOp::Mul,
                TokenKind::Slash => BinaryOp::Div,
                _ => break,
            };
            self.advance();
            let right = self.parse_unary()?;
            left = Expr::Binary {
                left: Box::new(left),
                op,
                right: Box::new(right),
            };
        }
        Ok(left)
    }

    // What to do: Parse unary minus (`-expr`) or fall through to primary expressions.
    // What it's doing: Consumes `-` recursively into `Expr::Unary(Neg, ...)`, otherwise calls `parse_primary`.
    fn parse_unary(&mut self) -> Result<Expr> {
        if self.eat(&TokenKind::Minus) {
            let expr = self.parse_unary()?;
            Ok(Expr::Unary {
                op: UnaryOp::Neg,
                expr: Box::new(expr),
            })
        } else {
            self.parse_primary()
        }
    }

    // What to do: Parse literals, column references (`col` or `table.col`), and parenthesized sub-expressions.
    // What it's doing: Matches Int/Float/String/Bool/Null tokens, `Ident [. Ident]` columns, or `( expr )`, returning SyntaxError otherwise.
    fn parse_primary(&mut self) -> Result<Expr> {
        match self.peek().kind.clone() {
            TokenKind::Int(i) => {
                self.advance();
                Ok(Expr::Literal(Value::Integer(i)))
            }
            TokenKind::Float(f) => {
                self.advance();
                Ok(Expr::Literal(Value::Float(f)))
            }
            TokenKind::String(s) => {
                self.advance();
                Ok(Expr::Literal(Value::Text(s)))
            }
            TokenKind::Keyword(Keyword::True) => {
                self.advance();
                Ok(Expr::Literal(Value::Boolean(true)))
            }
            TokenKind::Keyword(Keyword::False) => {
                self.advance();
                Ok(Expr::Literal(Value::Boolean(false)))
            }
            TokenKind::Keyword(Keyword::Null) => {
                self.advance();
                Ok(Expr::Literal(Value::Null))
            }
            TokenKind::Ident(first) => {
                self.advance();
                if self.eat(&TokenKind::Dot) {
                    let col = self.expect_ident()?;
                    Ok(Expr::Column {
                        table: Some(first),
                        name: col,
                    })
                } else {
                    Ok(Expr::Column {
                        table: None,
                        name: first,
                    })
                }
            }
            TokenKind::LParen => {
                self.advance();
                let expr = self.parse_expr()?;
                self.expect(&TokenKind::RParen)?;
                Ok(expr)
            }
            _ => Err(self.err("Expected expression")),
        }
    }
}
