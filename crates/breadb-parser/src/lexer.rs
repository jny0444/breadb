use breadb_core::{DbError, Result};

#[derive(Debug, Clone, PartialEq)]
pub enum TokenKind {
    Ident(String),
    Int(i64),
    Float(f64),
    String(String),
    Keyword(Keyword),

    LParen,
    RParen,
    Comma,
    Semicolon,
    Dot,
    Star,
    Plus,
    Minus,
    Slash,
    Eq,
    Neq,
    Lt,
    Lte,
    Gt,
    Gte,
    Eof,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Keyword {
    Select,
    From,
    Where,
    Insert,
    Into,
    Values,
    Update,
    Set,
    Delete,
    Create,
    Drop,
    Table,
    Tables,
    Show,
    If,
    Not,
    Exists,
    Primary,
    Key,
    Null,
    And,
    Or,
    Is,
    As,
    Order,
    By,
    Asc,
    Desc,
    Limit,
    Begin,
    Transaction,
    Commit,
    Rollback,
    Abort,
    Int,
    Integer,
    Float,
    Real,
    Double,
    Text,
    Varchar,
    Bool,
    Boolean,
    True,
    False,
}

impl Keyword {
    // What to do: Map an identifier word to a SQL Keyword if it matches (case-insensitively).
    // What it's doing: Uppercases `s` and matches against supported SQL keywords, returning `None` for regular identifiers.
    fn from_str(s: &str) -> Option<Self> {
        match s.to_ascii_uppercase().as_str() {
            "SELECT" => Some(Self::Select),
            "FROM" => Some(Self::From),
            "WHERE" => Some(Self::Where),
            "INSERT" => Some(Self::Insert),
            "INTO" => Some(Self::Into),
            "VALUES" => Some(Self::Values),
            "UPDATE" => Some(Self::Update),
            "SET" => Some(Self::Set),
            "DELETE" => Some(Self::Delete),
            "CREATE" => Some(Self::Create),
            "DROP" => Some(Self::Drop),
            "TABLE" => Some(Self::Table),
            "TABLES" => Some(Self::Tables),
            "SHOW" => Some(Self::Show),
            "IF" => Some(Self::If),
            "NOT" => Some(Self::Not),
            "EXISTS" => Some(Self::Exists),
            "PRIMARY" => Some(Self::Primary),
            "KEY" => Some(Self::Key),
            "NULL" => Some(Self::Null),
            "AND" => Some(Self::And),
            "OR" => Some(Self::Or),
            "IS" => Some(Self::Is),
            "AS" => Some(Self::As),
            "ORDER" => Some(Self::Order),
            "BY" => Some(Self::By),
            "ASC" => Some(Self::Asc),
            "DESC" => Some(Self::Desc),
            "LIMIT" => Some(Self::Limit),
            "BEGIN" => Some(Self::Begin),
            "TRANSACTION" => Some(Self::Transaction),
            "COMMIT" => Some(Self::Commit),
            "ROLLBACK" => Some(Self::Rollback),
            "ABORT" => Some(Self::Abort),
            "INT" => Some(Self::Int),
            "INTEGER" => Some(Self::Integer),
            "FLOAT" => Some(Self::Float),
            "REAL" => Some(Self::Real),
            "DOUBLE" => Some(Self::Double),
            "TEXT" => Some(Self::Text),
            "VARCHAR" => Some(Self::Varchar),
            "BOOL" => Some(Self::Bool),
            "BOOLEAN" => Some(Self::Boolean),
            "TRUE" => Some(Self::True),
            "FALSE" => Some(Self::False),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Token {
    pub kind: TokenKind,
    pub pos: usize,
}

// What to do: Tokenize a SQL string into a stream of `Token`s ending with `TokenKind::Eof`.
// What it's doing: Skips whitespace and `--` comments, parses punctuation/operators (`!=`/`<>`), `'...'` strings (with `''` escape), `"..."` idents, numbers, and keywords/idents.
pub fn tokenize(input: &str) -> Result<Vec<Token>> {
    let mut tokens = Vec::new();
    let bytes = input.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }

        // Line comment `-- ...`
        if b == b'-' && i + 1 < bytes.len() && bytes[i + 1] == b'-' {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }

        let start = i;
        let kind = match b {
            b'(' => {
                i += 1;
                TokenKind::LParen
            }
            b')' => {
                i += 1;
                TokenKind::RParen
            }
            b',' => {
                i += 1;
                TokenKind::Comma
            }
            b';' => {
                i += 1;
                TokenKind::Semicolon
            }
            b'.' => {
                i += 1;
                TokenKind::Dot
            }
            b'*' => {
                i += 1;
                TokenKind::Star
            }
            b'+' => {
                i += 1;
                TokenKind::Plus
            }
            b'-' => {
                i += 1;
                TokenKind::Minus
            }
            b'/' => {
                i += 1;
                TokenKind::Slash
            }
            b'=' => {
                i += 1;
                TokenKind::Eq
            }
            b'!' => {
                if i + 1 < bytes.len() && bytes[i + 1] == b'=' {
                    i += 2;
                    TokenKind::Neq
                } else {
                    return Err(DbError::SyntaxError {
                        pos: start,
                        message: "Unexpected '!' (expected '!=')".into(),
                    });
                }
            }
            b'<' => {
                if i + 1 < bytes.len() && bytes[i + 1] == b'=' {
                    i += 2;
                    TokenKind::Lte
                } else if i + 1 < bytes.len() && bytes[i + 1] == b'>' {
                    i += 2;
                    TokenKind::Neq
                } else {
                    i += 1;
                    TokenKind::Lt
                }
            }
            b'>' => {
                if i + 1 < bytes.len() && bytes[i + 1] == b'=' {
                    i += 2;
                    TokenKind::Gte
                } else {
                    i += 1;
                    TokenKind::Gt
                }
            }
            b'\'' => {
                i += 1;
                let mut s = String::new();
                let mut closed = false;
                while i < bytes.len() {
                    let ch = input[i..].chars().next().unwrap();
                    if ch == '\'' {
                        i += 1;
                        if i < bytes.len() && bytes[i] == b'\'' {
                            s.push('\'');
                            i += 1;
                        } else {
                            closed = true;
                            break;
                        }
                    } else {
                        s.push(ch);
                        i += ch.len_utf8();
                    }
                }
                if !closed {
                    return Err(DbError::SyntaxError {
                        pos: start,
                        message: "Unterminated string literal".into(),
                    });
                }
                TokenKind::String(s)
            }
            b'"' => {
                i += 1;
                let mut ident = String::new();
                let mut closed = false;
                while i < bytes.len() {
                    let ch = input[i..].chars().next().unwrap();
                    if ch == '"' {
                        i += 1;
                        closed = true;
                        break;
                    }
                    ident.push(ch);
                    i += ch.len_utf8();
                }
                if !closed {
                    return Err(DbError::SyntaxError {
                        pos: start,
                        message: "Unterminated quoted identifier".into(),
                    });
                }
                TokenKind::Ident(ident)
            }
            b'0'..=b'9' => {
                while i < bytes.len() && bytes[i].is_ascii_digit() {
                    i += 1;
                }
                let mut is_float = false;
                if i < bytes.len() && bytes[i] == b'.' {
                    is_float = true;
                    i += 1;
                    while i < bytes.len() && bytes[i].is_ascii_digit() {
                        i += 1;
                    }
                }
                let slice = &input[start..i];
                if is_float {
                    let v = slice.parse::<f64>().map_err(|_| DbError::SyntaxError {
                        pos: start,
                        message: format!("Invalid float literal '{slice}'"),
                    })?;
                    TokenKind::Float(v)
                } else {
                    let v = slice.parse::<i64>().map_err(|_| DbError::SyntaxError {
                        pos: start,
                        message: format!("Invalid integer literal '{slice}'"),
                    })?;
                    TokenKind::Int(v)
                }
            }
            b'a'..=b'z' | b'A'..=b'Z' | b'_' => {
                while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                    i += 1;
                }
                let word = &input[start..i];
                if let Some(kw) = Keyword::from_str(word) {
                    TokenKind::Keyword(kw)
                } else {
                    TokenKind::Ident(word.to_string())
                }
            }
            _ => {
                let ch = input[i..].chars().next().unwrap();
                return Err(DbError::SyntaxError {
                    pos: start,
                    message: format!("Unexpected character '{ch}'"),
                });
            }
        };

        tokens.push(Token { kind, pos: start });
    }

    tokens.push(Token {
        kind: TokenKind::Eof,
        pos: input.len(),
    });
    Ok(tokens)
}
