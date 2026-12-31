//! SQL token types, keyword table, and zero-copy [`Token`].

use std::fmt;

use crate::span::Span;

/// A single lexed token borrowing its raw slice directly from the SQL source.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Token<'a> {
    /// Classification of the token.
    pub kind: TokenKind,
    /// Raw source text covered by this token.
    pub lexeme: &'a str,
    /// Byte span in the original SQL string.
    pub span: Span,
}

impl<'a> Token<'a> {
    /// Creates a new [`Token`].
    pub const fn new(kind: TokenKind, lexeme: &'a str, span: Span) -> Self {
        Self { kind, lexeme, span }
    }
}

/// Classification of every SQL token produced by [`crate::lexer::Lexer`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TokenKind {
    // End of input.
    /// End of input sentinel.
    Eof,

    // Identifiers and placeholders.
    /// Bare (unquoted) identifier.
    Ident,
    /// Double-quoted identifier (supports Unicode and escaped `""`).
    QuotedIdent,
    /// Positional numbered placeholder (`$1`, `$2`, ...).
    DollarPlaceholder,
    /// Positional anonymous placeholder (`?`).
    QuestionPlaceholder,

    // Literals.
    /// Integer numeric literal (e.g. `42`).
    IntLiteral,
    /// Floating-point numeric literal (e.g. `3.14`, `1e-5`).
    FloatLiteral,
    /// Single-quoted string literal (supports `''` escaping).
    StringLiteral,
    /// Dollar-quoted string literal (`$$...$$` or `$tag$...$tag$`).
    DollarStringLiteral,
    /// Hexadecimal literal (`0x...` or `X'...'`).
    HexLiteral,
    /// Bit-string literal (`B'...'`).
    BitLiteral,

    // Operators.
    /// `+`
    Plus,
    /// `-`
    Minus,
    /// `*`
    Star,
    /// `/`
    Slash,
    /// `%`
    Percent,
    /// `^`
    Caret,
    /// `=`
    Eq,
    /// `!=`
    NotEq,
    /// `<>`
    LtGt,
    /// `<`
    Lt,
    /// `<=`
    LtEq,
    /// `>`
    Gt,
    /// `>=`
    GtEq,
    /// `||`
    Concat,
    /// `::`
    DoubleColon,
    /// `->`
    Arrow,
    /// `->>`
    LongArrow,
    /// `@>`
    Contains,
    /// `<@`
    ContainedBy,
    /// `<->`
    DistanceL2,
    /// `<=>`
    DistanceCosine,
    /// `<#>`
    DistanceInnerProduct,
    /// `&`
    Ampersand,
    /// `|`
    Pipe,
    /// `#`
    Hash,
    /// `~`
    Tilde,

    // Punctuation.
    /// `(`
    LParen,
    /// `)`
    RParen,
    /// `[`
    LBracket,
    /// `]`
    RBracket,
    /// `,`
    Comma,
    /// `;`
    Semicolon,
    /// `.`
    Dot,
    /// `:`
    Colon,

    // Keywords.
    /// `ADD`
    Add,
    /// `ALL`
    All,
    /// `ALTER`
    Alter,
    /// `ANALYZE`
    Analyze,
    /// `AND`
    And,
    /// `ANY`
    Any,
    /// `ARRAY`
    Array,
    /// `AS`
    As,
    /// `ASC`
    Asc,
    /// `BEGIN`
    Begin,
    /// `BETWEEN`
    Between,
    /// `BY`
    By,
    /// `CASCADE`
    Cascade,
    /// `CASE`
    Case,
    /// `CAST`
    Cast,
    /// `CHECK`
    Check,
    /// `CHECKPOINT`
    Checkpoint,
    /// `COLUMN`
    Column,
    /// `COMMIT`
    Commit,
    /// `CONCURRENTLY`
    Concurrently,
    /// `CONFLICT`
    Conflict,
    /// `CONSTRAINT`
    Constraint,
    /// `CREATE`
    Create,
    /// `CROSS`
    Cross,
    /// `CUBE`
    Cube,
    /// `CURRENT`
    Current,
    /// `DEFAULT`
    Default,
    /// `DELETE`
    Delete,
    /// `DESC`
    Desc,
    /// `DISTINCT`
    Distinct,
    /// `DO`
    Do,
    /// `DROP`
    Drop,
    /// `ELSE`
    Else,
    /// `END`
    End,
    /// `ENUM`
    Enum,
    /// `ESCAPE`
    Escape,
    /// `EXCEPT`
    Except,
    /// `EXCLUDE`
    Exclude,
    /// `EXISTS`
    Exists,
    /// `EXPLAIN`
    Explain,
    /// `FALSE`
    False,
    /// `FETCH`
    Fetch,
    /// `FILTER`
    Filter,
    /// `FIRST`
    First,
    /// `FOLLOWING`
    Following,
    /// `FOR`
    For,
    /// `FOREIGN`
    Foreign,
    /// `FORMAT`
    Format,
    /// `FROM`
    From,
    /// `FULL`
    Full,
    /// `GROUP`
    Group,
    /// `GROUPING`
    Grouping,
    /// `GROUPS`
    Groups,
    /// `HAVING`
    Having,
    /// `IF`
    If,
    /// `ILIKE`
    Ilike,
    /// `IN`
    In,
    /// `INDEX`
    Index,
    /// `INNER`
    Inner,
    /// `INSERT`
    Insert,
    /// `INTERSECT`
    Intersect,
    /// `INTO`
    Into,
    /// `IS`
    Is,
    /// `ISOLATION`
    Isolation,
    /// `JOIN`
    Join,
    /// `KEY`
    Key,
    /// `LAST`
    Last,
    /// `LEFT`
    Left,
    /// `LEVEL`
    Level,
    /// `LIKE`
    Like,
    /// `LIMIT`
    Limit,
    /// `MATCHED`
    Matched,
    /// `MATERIALIZED`
    Materialized,
    /// `MERGE`
    Merge,
    /// `NATURAL`
    Natural,
    /// `NOT`
    Not,
    /// `NOTHING`
    Nothing,
    /// `NULL`
    Null,
    /// `NULLS`
    Nulls,
    /// `OFFSET`
    Offset,
    /// `ON`
    On,
    /// `ONLY`
    Only,
    /// `OR`
    Or,
    /// `ORDER`
    Order,
    /// `OUTER`
    Outer,
    /// `OVER`
    Over,
    /// `PARTITION`
    Partition,
    /// `PRECEDING`
    Preceding,
    /// `PRIMARY`
    Primary,
    /// `RANGE`
    Range,
    /// `READ`
    Read,
    /// `RECURSIVE`
    Recursive,
    /// `REFERENCES`
    References,
    /// `REINDEX`
    Reindex,
    /// `RELEASE`
    Release,
    /// `RENAME`
    Rename,
    /// `RESET`
    Reset,
    /// `RESTRICT`
    Restrict,
    /// `RETURNING`
    Returning,
    /// `RIGHT`
    Right,
    /// `ROLLBACK`
    Rollback,
    /// `ROLLUP`
    Rollup,
    /// `ROW`
    Row,
    /// `ROWS`
    Rows,
    /// `SAVEPOINT`
    Savepoint,
    /// `SCHEMA`
    Schema,
    /// `SELECT`
    Select,
    /// `SET`
    Set,
    /// `SETS`
    Sets,
    /// `SHOW`
    Show,
    /// `START`
    Start,
    /// `TABLE`
    Table,
    /// `TEMP`
    Temp,
    /// `TEMPORARY`
    Temporary,
    /// `THEN`
    Then,
    /// `TO`
    To,
    /// `TRANSACTION`
    Transaction,
    /// `TRUE`
    True,
    /// `TRUNCATE`
    Truncate,
    /// `TYPE`
    Type,
    /// `UNBOUNDED`
    Unbounded,
    /// `UNION`
    Union,
    /// `UNIQUE`
    Unique,
    /// `UPDATE`
    Update,
    /// `USING`
    Using,
    /// `VACUUM`
    Vacuum,
    /// `VALUES`
    Values,
    /// `VIEW`
    View,
    /// `WHEN`
    When,
    /// `WHERE`
    Where,
    /// `WINDOW`
    Window,
    /// `WITH`
    With,
    /// `WORK`
    Work,
    /// `WRITE`
    Write,
}

/// All recognized SQL keywords in uppercase, used for `"did you mean?"` suggestions.
pub const ALL_KEYWORDS: &[&str] = &[
    "ADD",
    "ALL",
    "ALTER",
    "ANALYZE",
    "AND",
    "ANY",
    "ARRAY",
    "AS",
    "ASC",
    "BEGIN",
    "BETWEEN",
    "BY",
    "CASCADE",
    "CASE",
    "CAST",
    "CHECK",
    "CHECKPOINT",
    "COLUMN",
    "COMMIT",
    "CONCURRENTLY",
    "CONFLICT",
    "CONSTRAINT",
    "CREATE",
    "CROSS",
    "CUBE",
    "CURRENT",
    "DEFAULT",
    "DELETE",
    "DESC",
    "DISTINCT",
    "DO",
    "DROP",
    "ELSE",
    "END",
    "ENUM",
    "ESCAPE",
    "EXCEPT",
    "EXCLUDE",
    "EXISTS",
    "EXPLAIN",
    "FALSE",
    "FETCH",
    "FILTER",
    "FIRST",
    "FOLLOWING",
    "FOR",
    "FOREIGN",
    "FORMAT",
    "FROM",
    "FULL",
    "GROUP",
    "GROUPING",
    "GROUPS",
    "HAVING",
    "IF",
    "ILIKE",
    "IN",
    "INDEX",
    "INNER",
    "INSERT",
    "INTERSECT",
    "INTO",
    "IS",
    "ISOLATION",
    "JOIN",
    "KEY",
    "LAST",
    "LEFT",
    "LEVEL",
    "LIKE",
    "LIMIT",
    "MATCHED",
    "MATERIALIZED",
    "MERGE",
    "NATURAL",
    "NOT",
    "NOTHING",
    "NULL",
    "NULLS",
    "OFFSET",
    "ON",
    "ONLY",
    "OR",
    "ORDER",
    "OUTER",
    "OVER",
    "PARTITION",
    "PRECEDING",
    "PRIMARY",
    "RANGE",
    "READ",
    "RECURSIVE",
    "REFERENCES",
    "REINDEX",
    "RELEASE",
    "RENAME",
    "RESET",
    "RESTRICT",
    "RETURNING",
    "RIGHT",
    "ROLLBACK",
    "ROLLUP",
    "ROW",
    "ROWS",
    "SAVEPOINT",
    "SCHEMA",
    "SELECT",
    "SET",
    "SETS",
    "SHOW",
    "START",
    "TABLE",
    "TEMP",
    "TEMPORARY",
    "THEN",
    "TO",
    "TRANSACTION",
    "TRUE",
    "TRUNCATE",
    "TYPE",
    "UNBOUNDED",
    "UNION",
    "UNIQUE",
    "UPDATE",
    "USING",
    "VACUUM",
    "VALUES",
    "VIEW",
    "WHEN",
    "WHERE",
    "WINDOW",
    "WITH",
    "WORK",
    "WRITE",
];

impl TokenKind {
    /// Looks up a SQL keyword case-insensitively.
    pub fn lookup_keyword(word: &str) -> Option<Self> {
        // Fast path: avoid allocation by matching ASCII-lowercased bytes via eq_ignore_ascii_case.
        let kw = match word.len() {
            2 => {
                if word.eq_ignore_ascii_case("AS") {
                    Self::As
                } else if word.eq_ignore_ascii_case("BY") {
                    Self::By
                } else if word.eq_ignore_ascii_case("DO") {
                    Self::Do
                } else if word.eq_ignore_ascii_case("IF") {
                    Self::If
                } else if word.eq_ignore_ascii_case("IN") {
                    Self::In
                } else if word.eq_ignore_ascii_case("IS") {
                    Self::Is
                } else if word.eq_ignore_ascii_case("ON") {
                    Self::On
                } else if word.eq_ignore_ascii_case("OR") {
                    Self::Or
                } else if word.eq_ignore_ascii_case("TO") {
                    Self::To
                } else {
                    return None;
                }
            }
            3 => {
                if word.eq_ignore_ascii_case("ADD") {
                    Self::Add
                } else if word.eq_ignore_ascii_case("ALL") {
                    Self::All
                } else if word.eq_ignore_ascii_case("AND") {
                    Self::And
                } else if word.eq_ignore_ascii_case("ANY") {
                    Self::Any
                } else if word.eq_ignore_ascii_case("ASC") {
                    Self::Asc
                } else if word.eq_ignore_ascii_case("END") {
                    Self::End
                } else if word.eq_ignore_ascii_case("FOR") {
                    Self::For
                } else if word.eq_ignore_ascii_case("KEY") {
                    Self::Key
                } else if word.eq_ignore_ascii_case("NOT") {
                    Self::Not
                } else if word.eq_ignore_ascii_case("ROW") {
                    Self::Row
                } else if word.eq_ignore_ascii_case("SET") {
                    Self::Set
                } else {
                    return None;
                }
            }
            4 => {
                if word.eq_ignore_ascii_case("CASE") {
                    Self::Case
                } else if word.eq_ignore_ascii_case("CAST") {
                    Self::Cast
                } else if word.eq_ignore_ascii_case("CUBE") {
                    Self::Cube
                } else if word.eq_ignore_ascii_case("DESC") {
                    Self::Desc
                } else if word.eq_ignore_ascii_case("DROP") {
                    Self::Drop
                } else if word.eq_ignore_ascii_case("ELSE") {
                    Self::Else
                } else if word.eq_ignore_ascii_case("ENUM") {
                    Self::Enum
                } else if word.eq_ignore_ascii_case("FROM") {
                    Self::From
                } else if word.eq_ignore_ascii_case("FULL") {
                    Self::Full
                } else if word.eq_ignore_ascii_case("INTO") {
                    Self::Into
                } else if word.eq_ignore_ascii_case("JOIN") {
                    Self::Join
                } else if word.eq_ignore_ascii_case("LAST") {
                    Self::Last
                } else if word.eq_ignore_ascii_case("LEFT") {
                    Self::Left
                } else if word.eq_ignore_ascii_case("LIKE") {
                    Self::Like
                } else if word.eq_ignore_ascii_case("NULL") {
                    Self::Null
                } else if word.eq_ignore_ascii_case("ONLY") {
                    Self::Only
                } else if word.eq_ignore_ascii_case("OVER") {
                    Self::Over
                } else if word.eq_ignore_ascii_case("READ") {
                    Self::Read
                } else if word.eq_ignore_ascii_case("ROWS") {
                    Self::Rows
                } else if word.eq_ignore_ascii_case("SETS") {
                    Self::Sets
                } else if word.eq_ignore_ascii_case("SHOW") {
                    Self::Show
                } else if word.eq_ignore_ascii_case("TEMP") {
                    Self::Temp
                } else if word.eq_ignore_ascii_case("THEN") {
                    Self::Then
                } else if word.eq_ignore_ascii_case("TRUE") {
                    Self::True
                } else if word.eq_ignore_ascii_case("TYPE") {
                    Self::Type
                } else if word.eq_ignore_ascii_case("VIEW") {
                    Self::View
                } else if word.eq_ignore_ascii_case("WHEN") {
                    Self::When
                } else if word.eq_ignore_ascii_case("WITH") {
                    Self::With
                } else if word.eq_ignore_ascii_case("WORK") {
                    Self::Work
                } else {
                    return None;
                }
            }
            5 => {
                if word.eq_ignore_ascii_case("ALTER") {
                    Self::Alter
                } else if word.eq_ignore_ascii_case("ARRAY") {
                    Self::Array
                } else if word.eq_ignore_ascii_case("BEGIN") {
                    Self::Begin
                } else if word.eq_ignore_ascii_case("CHECK") {
                    Self::Check
                } else if word.eq_ignore_ascii_case("CROSS") {
                    Self::Cross
                } else if word.eq_ignore_ascii_case("FALSE") {
                    Self::False
                } else if word.eq_ignore_ascii_case("FETCH") {
                    Self::Fetch
                } else if word.eq_ignore_ascii_case("FIRST") {
                    Self::First
                } else if word.eq_ignore_ascii_case("GROUP") {
                    Self::Group
                } else if word.eq_ignore_ascii_case("ILIKE") {
                    Self::Ilike
                } else if word.eq_ignore_ascii_case("INDEX") {
                    Self::Index
                } else if word.eq_ignore_ascii_case("INNER") {
                    Self::Inner
                } else if word.eq_ignore_ascii_case("LEVEL") {
                    Self::Level
                } else if word.eq_ignore_ascii_case("LIMIT") {
                    Self::Limit
                } else if word.eq_ignore_ascii_case("MERGE") {
                    Self::Merge
                } else if word.eq_ignore_ascii_case("NULLS") {
                    Self::Nulls
                } else if word.eq_ignore_ascii_case("ORDER") {
                    Self::Order
                } else if word.eq_ignore_ascii_case("OUTER") {
                    Self::Outer
                } else if word.eq_ignore_ascii_case("RANGE") {
                    Self::Range
                } else if word.eq_ignore_ascii_case("RESET") {
                    Self::Reset
                } else if word.eq_ignore_ascii_case("RIGHT") {
                    Self::Right
                } else if word.eq_ignore_ascii_case("START") {
                    Self::Start
                } else if word.eq_ignore_ascii_case("TABLE") {
                    Self::Table
                } else if word.eq_ignore_ascii_case("UNION") {
                    Self::Union
                } else if word.eq_ignore_ascii_case("USING") {
                    Self::Using
                } else if word.eq_ignore_ascii_case("WHERE") {
                    Self::Where
                } else if word.eq_ignore_ascii_case("WRITE") {
                    Self::Write
                } else {
                    return None;
                }
            }
            6 => {
                if word.eq_ignore_ascii_case("COLUMN") {
                    Self::Column
                } else if word.eq_ignore_ascii_case("COMMIT") {
                    Self::Commit
                } else if word.eq_ignore_ascii_case("CREATE") {
                    Self::Create
                } else if word.eq_ignore_ascii_case("DELETE") {
                    Self::Delete
                } else if word.eq_ignore_ascii_case("ESCAPE") {
                    Self::Escape
                } else if word.eq_ignore_ascii_case("EXCEPT") {
                    Self::Except
                } else if word.eq_ignore_ascii_case("EXISTS") {
                    Self::Exists
                } else if word.eq_ignore_ascii_case("FILTER") {
                    Self::Filter
                } else if word.eq_ignore_ascii_case("FORMAT") {
                    Self::Format
                } else if word.eq_ignore_ascii_case("GROUPS") {
                    Self::Groups
                } else if word.eq_ignore_ascii_case("HAVING") {
                    Self::Having
                } else if word.eq_ignore_ascii_case("INSERT") {
                    Self::Insert
                } else if word.eq_ignore_ascii_case("OFFSET") {
                    Self::Offset
                } else if word.eq_ignore_ascii_case("RENAME") {
                    Self::Rename
                } else if word.eq_ignore_ascii_case("ROLLUP") {
                    Self::Rollup
                } else if word.eq_ignore_ascii_case("SCHEMA") {
                    Self::Schema
                } else if word.eq_ignore_ascii_case("SELECT") {
                    Self::Select
                } else if word.eq_ignore_ascii_case("UNIQUE") {
                    Self::Unique
                } else if word.eq_ignore_ascii_case("UPDATE") {
                    Self::Update
                } else if word.eq_ignore_ascii_case("VACUUM") {
                    Self::Vacuum
                } else if word.eq_ignore_ascii_case("VALUES") {
                    Self::Values
                } else if word.eq_ignore_ascii_case("WINDOW") {
                    Self::Window
                } else {
                    return None;
                }
            }
            7 => {
                if word.eq_ignore_ascii_case("ANALYZE") {
                    Self::Analyze
                } else if word.eq_ignore_ascii_case("BETWEEN") {
                    Self::Between
                } else if word.eq_ignore_ascii_case("CASCADE") {
                    Self::Cascade
                } else if word.eq_ignore_ascii_case("CURRENT") {
                    Self::Current
                } else if word.eq_ignore_ascii_case("DEFAULT") {
                    Self::Default
                } else if word.eq_ignore_ascii_case("EXCLUDE") {
                    Self::Exclude
                } else if word.eq_ignore_ascii_case("EXPLAIN") {
                    Self::Explain
                } else if word.eq_ignore_ascii_case("FOREIGN") {
                    Self::Foreign
                } else if word.eq_ignore_ascii_case("MATCHED") {
                    Self::Matched
                } else if word.eq_ignore_ascii_case("NATURAL") {
                    Self::Natural
                } else if word.eq_ignore_ascii_case("NOTHING") {
                    Self::Nothing
                } else if word.eq_ignore_ascii_case("PRIMARY") {
                    Self::Primary
                } else if word.eq_ignore_ascii_case("REINDEX") {
                    Self::Reindex
                } else if word.eq_ignore_ascii_case("RELEASE") {
                    Self::Release
                } else {
                    return None;
                }
            }
            8 => {
                if word.eq_ignore_ascii_case("CONFLICT") {
                    Self::Conflict
                } else if word.eq_ignore_ascii_case("DISTINCT") {
                    Self::Distinct
                } else if word.eq_ignore_ascii_case("GROUPING") {
                    Self::Grouping
                } else if word.eq_ignore_ascii_case("RESTRICT") {
                    Self::Restrict
                } else if word.eq_ignore_ascii_case("ROLLBACK") {
                    Self::Rollback
                } else if word.eq_ignore_ascii_case("TRUNCATE") {
                    Self::Truncate
                } else {
                    return None;
                }
            }
            9 => {
                if word.eq_ignore_ascii_case("FOLLOWING") {
                    Self::Following
                } else if word.eq_ignore_ascii_case("INTERSECT") {
                    Self::Intersect
                } else if word.eq_ignore_ascii_case("ISOLATION") {
                    Self::Isolation
                } else if word.eq_ignore_ascii_case("PARTITION") {
                    Self::Partition
                } else if word.eq_ignore_ascii_case("PRECEDING") {
                    Self::Preceding
                } else if word.eq_ignore_ascii_case("RECURSIVE") {
                    Self::Recursive
                } else if word.eq_ignore_ascii_case("RETURNING") {
                    Self::Returning
                } else if word.eq_ignore_ascii_case("SAVEPOINT") {
                    Self::Savepoint
                } else if word.eq_ignore_ascii_case("TEMPORARY") {
                    Self::Temporary
                } else if word.eq_ignore_ascii_case("UNBOUNDED") {
                    Self::Unbounded
                } else {
                    return None;
                }
            }
            10 => {
                if word.eq_ignore_ascii_case("CHECKPOINT") {
                    Self::Checkpoint
                } else if word.eq_ignore_ascii_case("CONSTRAINT") {
                    Self::Constraint
                } else if word.eq_ignore_ascii_case("REFERENCES") {
                    Self::References
                } else {
                    return None;
                }
            }
            11 => {
                if word.eq_ignore_ascii_case("TRANSACTION") {
                    Self::Transaction
                } else {
                    return None;
                }
            }
            12 => {
                if word.eq_ignore_ascii_case("CONCURRENTLY") {
                    Self::Concurrently
                } else if word.eq_ignore_ascii_case("MATERIALIZED") {
                    Self::Materialized
                } else {
                    return None;
                }
            }
            _ => return None,
        };
        Some(kw)
    }

    /// Returns a human-readable description for diagnostics.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Eof => "end of input",
            Self::Ident => "identifier",
            Self::QuotedIdent => "quoted identifier",
            Self::DollarPlaceholder => "parameter placeholder",
            Self::QuestionPlaceholder => "`?`",
            Self::IntLiteral => "integer literal",
            Self::FloatLiteral => "float literal",
            Self::StringLiteral => "string literal",
            Self::DollarStringLiteral => "dollar-quoted string literal",
            Self::HexLiteral => "hex literal",
            Self::BitLiteral => "bit literal",
            Self::Plus => "`+`",
            Self::Minus => "`-`",
            Self::Star => "`*`",
            Self::Slash => "`/`",
            Self::Percent => "`%`",
            Self::Caret => "`^`",
            Self::Eq => "`=`",
            Self::NotEq => "`!=`",
            Self::LtGt => "`<>`",
            Self::Lt => "`<`",
            Self::LtEq => "`<=`",
            Self::Gt => "`>`",
            Self::GtEq => "`>=`",
            Self::Concat => "`||`",
            Self::DoubleColon => "`::`",
            Self::Arrow => "`->`",
            Self::LongArrow => "`->>`",
            Self::Contains => "`@>`",
            Self::ContainedBy => "`<@`",
            Self::DistanceL2 => "`<->`",
            Self::DistanceCosine => "`<=>`",
            Self::DistanceInnerProduct => "`<#>`",
            Self::Ampersand => "`&`",
            Self::Pipe => "`|`",
            Self::Hash => "`#`",
            Self::Tilde => "`~`",
            Self::LParen => "`(`",
            Self::RParen => "`)`",
            Self::LBracket => "`[`",
            Self::RBracket => "`]`",
            Self::Comma => "`,`",
            Self::Semicolon => "`;`",
            Self::Dot => "`.`",
            Self::Colon => "`:`",
            Self::Add => "ADD",
            Self::All => "ALL",
            Self::Alter => "ALTER",
            Self::Analyze => "ANALYZE",
            Self::And => "AND",
            Self::Any => "ANY",
            Self::Array => "ARRAY",
            Self::As => "AS",
            Self::Asc => "ASC",
            Self::Begin => "BEGIN",
            Self::Between => "BETWEEN",
            Self::By => "BY",
            Self::Cascade => "CASCADE",
            Self::Case => "CASE",
            Self::Cast => "CAST",
            Self::Check => "CHECK",
            Self::Checkpoint => "CHECKPOINT",
            Self::Column => "COLUMN",
            Self::Commit => "COMMIT",
            Self::Concurrently => "CONCURRENTLY",
            Self::Conflict => "CONFLICT",
            Self::Constraint => "CONSTRAINT",
            Self::Create => "CREATE",
            Self::Cross => "CROSS",
            Self::Cube => "CUBE",
            Self::Current => "CURRENT",
            Self::Default => "DEFAULT",
            Self::Delete => "DELETE",
            Self::Desc => "DESC",
            Self::Distinct => "DISTINCT",
            Self::Do => "DO",
            Self::Drop => "DROP",
            Self::Else => "ELSE",
            Self::End => "END",
            Self::Enum => "ENUM",
            Self::Escape => "ESCAPE",
            Self::Except => "EXCEPT",
            Self::Exclude => "EXCLUDE",
            Self::Exists => "EXISTS",
            Self::Explain => "EXPLAIN",
            Self::False => "FALSE",
            Self::Fetch => "FETCH",
            Self::Filter => "FILTER",
            Self::First => "FIRST",
            Self::Following => "FOLLOWING",
            Self::For => "FOR",
            Self::Foreign => "FOREIGN",
            Self::Format => "FORMAT",
            Self::From => "FROM",
            Self::Full => "FULL",
            Self::Group => "GROUP",
            Self::Grouping => "GROUPING",
            Self::Groups => "GROUPS",
            Self::Having => "HAVING",
            Self::If => "IF",
            Self::Ilike => "ILIKE",
            Self::In => "IN",
            Self::Index => "INDEX",
            Self::Inner => "INNER",
            Self::Insert => "INSERT",
            Self::Intersect => "INTERSECT",
            Self::Into => "INTO",
            Self::Is => "IS",
            Self::Isolation => "ISOLATION",
            Self::Join => "JOIN",
            Self::Key => "KEY",
            Self::Last => "LAST",
            Self::Left => "LEFT",
            Self::Level => "LEVEL",
            Self::Like => "LIKE",
            Self::Limit => "LIMIT",
            Self::Matched => "MATCHED",
            Self::Materialized => "MATERIALIZED",
            Self::Merge => "MERGE",
            Self::Natural => "NATURAL",
            Self::Not => "NOT",
            Self::Nothing => "NOTHING",
            Self::Null => "NULL",
            Self::Nulls => "NULLS",
            Self::Offset => "OFFSET",
            Self::On => "ON",
            Self::Only => "ONLY",
            Self::Or => "OR",
            Self::Order => "ORDER",
            Self::Outer => "OUTER",
            Self::Over => "OVER",
            Self::Partition => "PARTITION",
            Self::Preceding => "PRECEDING",
            Self::Primary => "PRIMARY",
            Self::Range => "RANGE",
            Self::Read => "READ",
            Self::Recursive => "RECURSIVE",
            Self::References => "REFERENCES",
            Self::Reindex => "REINDEX",
            Self::Release => "RELEASE",
            Self::Rename => "RENAME",
            Self::Reset => "RESET",
            Self::Restrict => "RESTRICT",
            Self::Returning => "RETURNING",
            Self::Right => "RIGHT",
            Self::Rollback => "ROLLBACK",
            Self::Rollup => "ROLLUP",
            Self::Row => "ROW",
            Self::Rows => "ROWS",
            Self::Savepoint => "SAVEPOINT",
            Self::Schema => "SCHEMA",
            Self::Select => "SELECT",
            Self::Set => "SET",
            Self::Sets => "SETS",
            Self::Show => "SHOW",
            Self::Start => "START",
            Self::Table => "TABLE",
            Self::Temp => "TEMP",
            Self::Temporary => "TEMPORARY",
            Self::Then => "THEN",
            Self::To => "TO",
            Self::Transaction => "TRANSACTION",
            Self::True => "TRUE",
            Self::Truncate => "TRUNCATE",
            Self::Type => "TYPE",
            Self::Unbounded => "UNBOUNDED",
            Self::Union => "UNION",
            Self::Unique => "UNIQUE",
            Self::Update => "UPDATE",
            Self::Using => "USING",
            Self::Vacuum => "VACUUM",
            Self::Values => "VALUES",
            Self::View => "VIEW",
            Self::When => "WHEN",
            Self::Where => "WHERE",
            Self::Window => "WINDOW",
            Self::With => "WITH",
            Self::Work => "WORK",
            Self::Write => "WRITE",
        }
    }
}

impl fmt::Display for TokenKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}
