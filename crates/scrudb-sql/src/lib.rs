//! Zero-copy SQL lexer, AST, and parser crate for `scrudb`.

pub mod ast;
pub mod lexer;
pub mod parser;
pub mod span;
pub mod token;

pub use ast::{
    AlterTableOp, AlterTableStmt, AnalyzeStmt, Assignment, BinaryOp, ColumnConstraint, ColumnDef,
    CreateIndexStmt, CreateTableStmt, CreateViewStmt, Cte, DataType, DeleteStmt, DropTableStmt,
    ExplainStmt, Expr, FunctionArg, GroupByItem, Ident, InsertSource, InsertStmt, Join,
    JoinConstraint, JoinKind, LiteralValue, MergeAction, MergeClause, MergeStmt, ObjectName,
    OnConflict, OnConflictAction, OrderByExpr, Query, QueryBody, ReindexStmt, ResetStmt,
    SavepointStmt, Select, SelectItem, SetOp, SetStmt, ShowStmt, Statement, TableAlias,
    TableConstraint, TableFactor, TableRelation, TransactionStmt, TruncateStmt, UnaryOp,
    UpdateStmt, VacuumStmt, WindowFrame, WindowFrameBound, WindowFrameUnits, WindowSpec,
    WithClause,
};
pub use lexer::{Lexer, split_statements};
pub use parser::{ParsedBatch, Parser, parse_sql, parse_sql_with_metadata, parse_statement};
pub use span::{LineCol, Span, SqlSyntaxError, edit_distance, line_col, suggest_keyword};
pub use token::{ALL_KEYWORDS, Token, TokenKind};
