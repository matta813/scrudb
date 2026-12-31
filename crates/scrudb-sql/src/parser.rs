//! Recursive-descent SQL statement parser and Pratt expression parser.

use crate::ast::{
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
use crate::lexer::Lexer;
use crate::span::{Span, SqlSyntaxError, suggest_keyword};
use crate::token::{ALL_KEYWORDS, Token, TokenKind};

/// Maximum nesting depth allowed for recursive constructs to prevent stack overflows.
const MAX_PARSE_DEPTH: usize = 32;

/// Result of parsing one or more SQL statements along with metadata.
#[derive(Clone, Debug, PartialEq)]
pub struct ParsedBatch {
    /// Parsed statements in order.
    pub statements: Vec<Statement>,
    /// Highest placeholder index / total count of positional parameters observed.
    pub placeholder_count: usize,
}

/// Parses one or more semicolon-separated SQL statements.
pub fn parse_sql(sql: &str) -> Result<Vec<Statement>, SqlSyntaxError> {
    Ok(parse_sql_with_metadata(sql)?.statements)
}

/// Parses one or more semicolon-separated SQL statements and returns placeholder metadata.
pub fn parse_sql_with_metadata(sql: &str) -> Result<ParsedBatch, SqlSyntaxError> {
    let tokens = Lexer::new(sql).tokenize()?;
    let mut parser = Parser::new(sql, tokens);
    let statements = parser.parse_statements()?;
    Ok(ParsedBatch {
        statements,
        placeholder_count: parser.placeholder_count(),
    })
}

/// Parses a single SQL statement (trailing semicolons are allowed).
pub fn parse_statement(sql: &str) -> Result<Statement, SqlSyntaxError> {
    let mut stmts = parse_sql(sql)?;
    if stmts.is_empty() {
        return Err(
            SqlSyntaxError::new("expected a SQL statement", Span::empty(0)).with_source(sql),
        );
    }
    if stmts.len() > 1 {
        return Err(
            SqlSyntaxError::new("expected a single SQL statement", Span::empty(sql.len()))
                .with_source(sql),
        );
    }
    Ok(stmts.remove(0))
}

/// Stateful recursive-descent SQL parser operating over a slice of lexed tokens.
pub struct Parser<'a> {
    source: &'a str,
    tokens: Vec<Token<'a>>,
    pos: usize,
    eof: Token<'a>,
    depth: usize,
    question_count: usize,
    max_placeholder: usize,
}

impl<'a> Parser<'a> {
    /// Creates a new [`Parser`] over the given source and token stream.
    pub fn new(source: &'a str, tokens: Vec<Token<'a>>) -> Self {
        let eof = Token::new(TokenKind::Eof, "", Span::empty(source.len()));
        Self {
            source,
            tokens,
            pos: 0,
            eof,
            depth: 0,
            question_count: 0,
            max_placeholder: 0,
        }
    }

    /// Returns the number / highest index of parameter placeholders seen so far.
    pub fn placeholder_count(&self) -> usize {
        self.max_placeholder
    }

    /// Parses all semicolon-separated statements in the token stream.
    pub fn parse_statements(&mut self) -> Result<Vec<Statement>, SqlSyntaxError> {
        let mut stmts = Vec::new();
        while !self.is_eof() {
            while self.eat(TokenKind::Semicolon).is_some() {}
            if self.is_eof() {
                break;
            }
            let stmt = self.parse_statement()?;
            stmts.push(stmt);
            while self.eat(TokenKind::Semicolon).is_some() {}
        }
        Ok(stmts)
    }

    fn enter_depth(&mut self, span: Span) -> Result<(), SqlSyntaxError> {
        if self.depth >= MAX_PARSE_DEPTH {
            return Err(self.err("maximum nesting depth exceeded", span));
        }
        self.depth += 1;
        Ok(())
    }

    fn leave_depth(&mut self) {
        self.depth = self.depth.saturating_sub(1);
    }

    fn current(&self) -> Token<'a> {
        self.tokens.get(self.pos).copied().unwrap_or(self.eof)
    }

    fn peek_lexeme(&self) -> &str {
        self.tokens.get(self.pos).map_or("", |t| t.lexeme)
    }

    fn peek(&self) -> TokenKind {
        self.current().kind
    }

    fn peek_at(&self, offset: usize) -> TokenKind {
        self.tokens
            .get(self.pos + offset)
            .map(|t| t.kind)
            .unwrap_or(TokenKind::Eof)
    }

    fn is_eof(&self) -> bool {
        self.peek() == TokenKind::Eof
    }

    fn advance(&mut self) -> Token<'a> {
        let tok = self.current();
        if self.pos < self.tokens.len() {
            self.pos += 1;
        }
        tok
    }

    fn eat(&mut self, kind: TokenKind) -> Option<Token<'a>> {
        if self.peek() == kind {
            Some(self.advance())
        } else {
            None
        }
    }

    fn expect(&mut self, kind: TokenKind) -> Result<Token<'a>, SqlSyntaxError> {
        if self.peek() == kind {
            Ok(self.advance())
        } else {
            let tok = self.current();
            Err(self
                .err(
                    format!("unexpected {}, expected {}", tok.kind, kind),
                    tok.span,
                )
                .with_expected([kind.as_str()]))
        }
    }

    fn err(&self, message: impl Into<String>, span: Span) -> SqlSyntaxError {
        SqlSyntaxError::new(message, span).with_source(self.source)
    }

    fn err_unexpected(&self, expected: &[&str]) -> SqlSyntaxError {
        let tok = self.current();
        let mut e = self
            .err(
                if tok.kind == TokenKind::Eof {
                    "unexpected end of input".to_string()
                } else {
                    format!("unexpected token `{}`", tok.lexeme)
                },
                tok.span,
            )
            .with_expected(expected.iter().copied());
        if tok.kind == TokenKind::Ident
            && let Some(suggestion) = suggest_keyword(tok.lexeme, ALL_KEYWORDS)
        {
            e = e.with_suggestion(suggestion);
        }
        e
    }

    /// Parses a single top-level statement.
    pub fn parse_statement(&mut self) -> Result<Statement, SqlSyntaxError> {
        let start = self.current().span;
        self.enter_depth(start)?;
        let res = match self.peek() {
            TokenKind::Select | TokenKind::Values | TokenKind::LParen => {
                Ok(Statement::Query(self.parse_query(None)?))
            }
            TokenKind::With => {
                let with = self.parse_with_clause()?;
                match self.peek() {
                    TokenKind::Insert => Ok(Statement::Insert(self.parse_insert(Some(with))?)),
                    TokenKind::Update => Ok(Statement::Update(self.parse_update(Some(with))?)),
                    TokenKind::Delete => Ok(Statement::Delete(self.parse_delete(Some(with))?)),
                    _ => Ok(Statement::Query(self.parse_query(Some(with))?)),
                }
            }
            TokenKind::Insert => Ok(Statement::Insert(self.parse_insert(None)?)),
            TokenKind::Update => Ok(Statement::Update(self.parse_update(None)?)),
            TokenKind::Delete => Ok(Statement::Delete(self.parse_delete(None)?)),
            TokenKind::Merge => Ok(Statement::Merge(self.parse_merge()?)),
            TokenKind::Create => self.parse_create(),
            TokenKind::Drop => self.parse_drop(),
            TokenKind::Alter => self.parse_alter(),
            TokenKind::Truncate => Ok(Statement::Truncate(self.parse_truncate()?)),
            TokenKind::Begin | TokenKind::Start => self.parse_begin(),
            TokenKind::Commit => self.parse_commit(),
            TokenKind::Rollback => self.parse_rollback(),
            TokenKind::Savepoint => self.parse_savepoint(),
            TokenKind::Release => self.parse_release_savepoint(),
            TokenKind::Set => Ok(Statement::Set(self.parse_set()?)),
            TokenKind::Show => Ok(Statement::Show(self.parse_show()?)),
            TokenKind::Reset => Ok(Statement::Reset(self.parse_reset()?)),
            TokenKind::Explain => Ok(Statement::Explain(self.parse_explain()?)),
            TokenKind::Vacuum => Ok(Statement::Vacuum(self.parse_vacuum()?)),
            TokenKind::Analyze => Ok(Statement::Analyze(self.parse_analyze()?)),
            TokenKind::Checkpoint => {
                let tok = self.advance();
                Ok(Statement::Checkpoint(tok.span))
            }
            TokenKind::Reindex => Ok(Statement::Reindex(self.parse_reindex()?)),
            _ => Err(self.err_unexpected(&[
                "SELECT", "INSERT", "UPDATE", "DELETE", "MERGE", "CREATE", "DROP", "ALTER", "WITH",
                "BEGIN", "COMMIT", "ROLLBACK", "EXPLAIN",
            ])),
        };
        self.leave_depth();
        res
    }

    // -----------------------------------------------------------------------
    // Identifiers & names
    // -----------------------------------------------------------------------

    fn parse_ident(&mut self) -> Result<Ident, SqlSyntaxError> {
        let tok = self.current();
        match tok.kind {
            TokenKind::Ident => {
                self.advance();
                Ok(Ident::new(tok.lexeme, false, tok.span))
            }
            TokenKind::QuotedIdent => {
                self.advance();
                let inner = tok
                    .lexeme
                    .strip_prefix('"')
                    .and_then(|s| s.strip_suffix('"'))
                    .unwrap_or(tok.lexeme)
                    .replace("\"\"", "\"");
                Ok(Ident::new(inner, true, tok.span))
            }
            // Allow non-reserved keywords as identifiers when expected in name positions.
            kind if Self::is_unreserved_keyword(kind) => {
                self.advance();
                Ok(Ident::new(tok.lexeme, false, tok.span))
            }
            _ => Err(self.err_unexpected(&["identifier"])),
        }
    }

    fn is_unreserved_keyword(kind: TokenKind) -> bool {
        matches!(
            kind,
            TokenKind::Key
                | TokenKind::Type
                | TokenKind::Format
                | TokenKind::Level
                | TokenKind::Read
                | TokenKind::Write
                | TokenKind::Work
                | TokenKind::Temp
                | TokenKind::Temporary
                | TokenKind::Column
                | TokenKind::First
                | TokenKind::Last
                | TokenKind::Row
                | TokenKind::Rows
                | TokenKind::Range
                | TokenKind::Groups
                | TokenKind::Matched
                | TokenKind::All
                | TokenKind::Cascade
                | TokenKind::Restrict
                | TokenKind::Sets
                | TokenKind::Filter
                | TokenKind::Index
                | TokenKind::Schema
                | TokenKind::View
                | TokenKind::Enum
                | TokenKind::Conflict
                | TokenKind::Concurrently
                | TokenKind::Materialized
                | TokenKind::Partition
                | TokenKind::Isolation
                | TokenKind::Transaction
                | TokenKind::Savepoint
                | TokenKind::Rename
                | TokenKind::Escape
                | TokenKind::Unbounded
                | TokenKind::Preceding
                | TokenKind::Following
                | TokenKind::Current
                | TokenKind::Exclude
                | TokenKind::Show
                | TokenKind::Reset
                | TokenKind::Analyze
                | TokenKind::Vacuum
                | TokenKind::Checkpoint
                | TokenKind::Reindex
                | TokenKind::Explain
        )
    }

    fn parse_object_name(&mut self) -> Result<ObjectName, SqlSyntaxError> {
        let first = self.parse_ident()?;
        let mut span = first.span;
        let mut parts = vec![first];
        while self.eat(TokenKind::Dot).is_some() {
            let next = self.parse_ident()?;
            span = span.merge(next.span);
            parts.push(next);
        }
        Ok(ObjectName { parts, span })
    }

    // -----------------------------------------------------------------------
    // Queries / SELECT / CTE / Set operations
    // -----------------------------------------------------------------------

    fn parse_with_clause(&mut self) -> Result<WithClause, SqlSyntaxError> {
        let start = self.expect(TokenKind::With)?.span;
        let recursive = self.eat(TokenKind::Recursive).is_some();
        let mut ctes = Vec::new();
        loop {
            let cte_start = self.current().span;
            let name = self.parse_ident()?;
            let columns = if self.eat(TokenKind::LParen).is_some() {
                let cols = self.parse_comma_list(Self::parse_ident)?;
                self.expect(TokenKind::RParen)?;
                cols
            } else {
                Vec::new()
            };
            self.expect(TokenKind::As)?;
            self.expect(TokenKind::LParen)?;
            let query = self.parse_query(None)?;
            let end = self.expect(TokenKind::RParen)?.span;
            ctes.push(Cte {
                name,
                columns,
                query: Box::new(query),
                span: cte_start.merge(end),
            });
            if self.eat(TokenKind::Comma).is_none() {
                break;
            }
        }
        let end = ctes.last().map(|c| c.span).unwrap_or(start);
        Ok(WithClause {
            recursive,
            ctes,
            span: start.merge(end),
        })
    }

    fn parse_query(&mut self, with: Option<WithClause>) -> Result<Query, SqlSyntaxError> {
        let start = with
            .as_ref()
            .map(|w| w.span)
            .unwrap_or_else(|| self.current().span);
        self.enter_depth(start)?;
        let res = (|| {
            let body = self.parse_set_op_union()?;

            let order_by = if self.eat(TokenKind::Order).is_some() {
                self.expect(TokenKind::By)?;
                self.parse_order_by_list()?
            } else {
                Vec::new()
            };

            let mut limit = None;
            let mut offset = None;
            loop {
                if self.eat(TokenKind::Limit).is_some() {
                    limit = Some(self.parse_expr()?);
                    // Optional trailing ROW / ROWS.
                    if self.eat(TokenKind::Row).is_none() {
                        self.eat(TokenKind::Rows);
                    }
                } else if self.eat(TokenKind::Offset).is_some() {
                    offset = Some(self.parse_expr()?);
                    // Optional trailing ROW / ROWS.
                    if self.eat(TokenKind::Row).is_none() {
                        self.eat(TokenKind::Rows);
                    }
                } else {
                    break;
                }
            }

            let end = self
                .tokens
                .get(self.pos.saturating_sub(1))
                .map(|t| t.span)
                .unwrap_or(start);

            Ok(Query {
                with,
                body,
                order_by,
                limit,
                offset,
                span: start.merge(end),
            })
        })();
        self.leave_depth();
        res
    }

    /// Parses `UNION` / `EXCEPT` (lower precedence than `INTERSECT`).
    fn parse_set_op_union(&mut self) -> Result<QueryBody, SqlSyntaxError> {
        let mut left = self.parse_set_op_intersect()?;
        while matches!(self.peek(), TokenKind::Union | TokenKind::Except) {
            let op_tok = self.advance();
            let op = match op_tok.kind {
                TokenKind::Union => SetOp::Union,
                _ => SetOp::Except,
            };
            let all = if self.eat(TokenKind::All).is_some() {
                true
            } else {
                self.eat(TokenKind::Distinct);
                false
            };
            let right = self.parse_set_op_intersect()?;
            let span = body_span(&left).merge(body_span(&right));
            left = QueryBody::SetOperation {
                op,
                all,
                left: Box::new(left),
                right: Box::new(right),
                span,
            };
        }
        Ok(left)
    }

    /// Parses `INTERSECT` (higher precedence than `UNION` / `EXCEPT`).
    fn parse_set_op_intersect(&mut self) -> Result<QueryBody, SqlSyntaxError> {
        let mut left = self.parse_query_primary()?;
        while self.eat(TokenKind::Intersect).is_some() {
            let all = if self.eat(TokenKind::All).is_some() {
                true
            } else {
                self.eat(TokenKind::Distinct);
                false
            };
            let right = self.parse_query_primary()?;
            let span = body_span(&left).merge(body_span(&right));
            left = QueryBody::SetOperation {
                op: SetOp::Intersect,
                all,
                left: Box::new(left),
                right: Box::new(right),
                span,
            };
        }
        Ok(left)
    }

    fn parse_query_primary(&mut self) -> Result<QueryBody, SqlSyntaxError> {
        match self.peek() {
            TokenKind::Select => Ok(QueryBody::Select(Box::new(self.parse_select()?))),
            TokenKind::Values => Ok(QueryBody::Values(self.parse_values_rows()?)),
            TokenKind::LParen => {
                self.advance();
                let q = self.parse_query(None)?;
                self.expect(TokenKind::RParen)?;
                Ok(QueryBody::Query(Box::new(q)))
            }
            _ => Err(self.err_unexpected(&["SELECT", "VALUES", "`(`"])),
        }
    }

    fn parse_values_rows(&mut self) -> Result<Vec<Vec<Expr>>, SqlSyntaxError> {
        self.expect(TokenKind::Values)?;
        let mut rows = Vec::new();
        loop {
            self.expect(TokenKind::LParen)?;
            let row = if self.peek() == TokenKind::RParen {
                Vec::new()
            } else {
                self.parse_comma_list(Self::parse_expr)?
            };
            self.expect(TokenKind::RParen)?;
            rows.push(row);
            if self.eat(TokenKind::Comma).is_none() {
                break;
            }
        }
        Ok(rows)
    }

    fn parse_select(&mut self) -> Result<Select, SqlSyntaxError> {
        let start = self.expect(TokenKind::Select)?.span;
        let distinct = if self.eat(TokenKind::Distinct).is_some() {
            true
        } else {
            self.eat(TokenKind::All);
            false
        };

        let projection = self.parse_select_items()?;

        let from = if self.eat(TokenKind::From).is_some() {
            self.parse_comma_list(Self::parse_table_factor)?
        } else {
            Vec::new()
        };

        let selection = if self.eat(TokenKind::Where).is_some() {
            Some(self.parse_expr()?)
        } else {
            None
        };

        let group_by = if self.eat(TokenKind::Group).is_some() {
            self.expect(TokenKind::By)?;
            self.parse_group_by_items()?
        } else {
            Vec::new()
        };

        let having = if self.eat(TokenKind::Having).is_some() {
            Some(self.parse_expr()?)
        } else {
            None
        };

        let end = self
            .tokens
            .get(self.pos.saturating_sub(1))
            .map(|t| t.span)
            .unwrap_or(start);

        Ok(Select {
            distinct,
            projection,
            from,
            selection,
            group_by,
            having,
            span: start.merge(end),
        })
    }

    fn parse_select_items(&mut self) -> Result<Vec<SelectItem>, SqlSyntaxError> {
        self.parse_comma_list(Self::parse_select_item)
    }

    fn parse_select_item(&mut self) -> Result<SelectItem, SqlSyntaxError> {
        if let Some(star) = self.eat(TokenKind::Star) {
            return Ok(SelectItem::Wildcard(star.span));
        }

        // Check for `tbl.*` or `schema.tbl.*`
        let checkpoint = self.pos;
        if let Some(qual) = self.try_parse_qualified_wildcard() {
            return Ok(qual);
        }
        self.pos = checkpoint;

        let expr = self.parse_expr()?;
        let start = expr.span();
        let alias = self.parse_optional_alias()?;
        let end = alias.as_ref().map(|a| a.span).unwrap_or(start);
        Ok(SelectItem::Expr {
            expr,
            alias,
            span: start.merge(end),
        })
    }

    fn try_parse_qualified_wildcard(&mut self) -> Option<SelectItem> {
        let mut parts = Vec::new();
        let first = self.current();
        if !matches!(first.kind, TokenKind::Ident | TokenKind::QuotedIdent) {
            return None;
        }
        let mut span = first.span;
        parts.push(self.parse_ident().ok()?);
        while self.eat(TokenKind::Dot).is_some() {
            if let Some(star) = self.eat(TokenKind::Star) {
                let end = star.span;
                return Some(SelectItem::QualifiedWildcard {
                    qualifier: ObjectName { parts, span },
                    span: span.merge(end),
                });
            }
            let next_tok = self.current();
            if !matches!(next_tok.kind, TokenKind::Ident | TokenKind::QuotedIdent) {
                return None;
            }
            let ident = self.parse_ident().ok()?;
            span = span.merge(ident.span);
            parts.push(ident);
        }
        None
    }

    fn parse_table_factor(&mut self) -> Result<TableFactor, SqlSyntaxError> {
        let relation = self.parse_table_relation()?;
        let start = relation_span(&relation);
        let mut joins = Vec::new();

        while let Some(join) = self.try_parse_join()? {
            joins.push(join);
        }

        let end = joins.last().map(|j| j.span).unwrap_or(start);
        Ok(TableFactor {
            relation,
            joins,
            span: start.merge(end),
        })
    }

    fn parse_table_relation(&mut self) -> Result<TableRelation, SqlSyntaxError> {
        if self.eat(TokenKind::LParen).is_some() {
            let start = self
                .tokens
                .get(self.pos.saturating_sub(1))
                .map(|t| t.span)
                .unwrap_or_default();
            let query = self.parse_query(None)?;
            let rparen = self.expect(TokenKind::RParen)?.span;
            let alias = self.parse_optional_table_alias()?;
            let end = alias.as_ref().map(|a| a.span).unwrap_or(rparen);
            Ok(TableRelation::Subquery {
                query: Box::new(query),
                alias,
                span: start.merge(end),
            })
        } else {
            let name = self.parse_object_name()?;
            let start = name.span;
            let alias = self.parse_optional_table_alias()?;
            let end = alias.as_ref().map(|a| a.span).unwrap_or(start);
            Ok(TableRelation::Table {
                name,
                alias,
                span: start.merge(end),
            })
        }
    }

    fn parse_optional_alias(&mut self) -> Result<Option<Ident>, SqlSyntaxError> {
        if self.eat(TokenKind::As).is_some()
            || matches!(self.peek(), TokenKind::Ident | TokenKind::QuotedIdent)
        {
            Ok(Some(self.parse_ident()?))
        } else {
            Ok(None)
        }
    }

    fn parse_optional_table_alias(&mut self) -> Result<Option<TableAlias>, SqlSyntaxError> {
        let explicit_as = self.eat(TokenKind::As).is_some();
        if !explicit_as && !matches!(self.peek(), TokenKind::Ident | TokenKind::QuotedIdent) {
            return Ok(None);
        }
        let name = self.parse_ident()?;
        let start = name.span;
        let columns = if self.eat(TokenKind::LParen).is_some() {
            let cols = self.parse_comma_list(Self::parse_ident)?;
            self.expect(TokenKind::RParen)?;
            cols
        } else {
            Vec::new()
        };
        let end = self
            .tokens
            .get(self.pos.saturating_sub(1))
            .map(|t| t.span)
            .unwrap_or(start);
        Ok(Some(TableAlias {
            name,
            columns,
            span: start.merge(end),
        }))
    }

    fn try_parse_join(&mut self) -> Result<Option<Join>, SqlSyntaxError> {
        let start = self.current().span;
        let kind = match self.peek() {
            TokenKind::Join => {
                self.advance();
                JoinKind::Inner
            }
            TokenKind::Inner => {
                self.advance();
                self.expect(TokenKind::Join)?;
                JoinKind::Inner
            }
            TokenKind::Left => {
                self.advance();
                self.eat(TokenKind::Outer);
                self.expect(TokenKind::Join)?;
                JoinKind::Left
            }
            TokenKind::Right => {
                self.advance();
                self.eat(TokenKind::Outer);
                self.expect(TokenKind::Join)?;
                JoinKind::Right
            }
            TokenKind::Full => {
                self.advance();
                self.eat(TokenKind::Outer);
                self.expect(TokenKind::Join)?;
                JoinKind::Full
            }
            TokenKind::Cross => {
                self.advance();
                self.expect(TokenKind::Join)?;
                JoinKind::Cross
            }
            TokenKind::Natural => {
                self.advance();
                if matches!(
                    self.peek(),
                    TokenKind::Inner | TokenKind::Left | TokenKind::Right | TokenKind::Full
                ) {
                    self.advance();
                    self.eat(TokenKind::Outer);
                }
                self.expect(TokenKind::Join)?;
                JoinKind::Natural
            }
            _ => return Ok(None),
        };

        let relation = self.parse_table_relation()?;
        let constraint = if self.eat(TokenKind::On).is_some() {
            JoinConstraint::On(self.parse_expr()?)
        } else if self.eat(TokenKind::Using).is_some() {
            self.expect(TokenKind::LParen)?;
            let cols = self.parse_comma_list(Self::parse_ident)?;
            self.expect(TokenKind::RParen)?;
            JoinConstraint::Using(cols)
        } else {
            JoinConstraint::None
        };

        let end = self
            .tokens
            .get(self.pos.saturating_sub(1))
            .map(|t| t.span)
            .unwrap_or(relation_span(&relation));

        Ok(Some(Join {
            kind,
            relation,
            constraint,
            span: start.merge(end),
        }))
    }

    fn parse_group_by_items(&mut self) -> Result<Vec<GroupByItem>, SqlSyntaxError> {
        self.parse_comma_list(|p| {
            if p.eat(TokenKind::Rollup).is_some() {
                p.expect(TokenKind::LParen)?;
                let exprs = p.parse_comma_list(Self::parse_expr)?;
                p.expect(TokenKind::RParen)?;
                Ok(GroupByItem::Rollup(exprs))
            } else if p.eat(TokenKind::Cube).is_some() {
                p.expect(TokenKind::LParen)?;
                let exprs = p.parse_comma_list(Self::parse_expr)?;
                p.expect(TokenKind::RParen)?;
                Ok(GroupByItem::Cube(exprs))
            } else if p.eat(TokenKind::Grouping).is_some() {
                p.expect(TokenKind::Sets)?;
                p.expect(TokenKind::LParen)?;
                let sets = p.parse_comma_list(|p2| {
                    p2.expect(TokenKind::LParen)?;
                    let list = if p2.peek() == TokenKind::RParen {
                        Vec::new()
                    } else {
                        p2.parse_comma_list(Self::parse_expr)?
                    };
                    p2.expect(TokenKind::RParen)?;
                    Ok(list)
                })?;
                p.expect(TokenKind::RParen)?;
                Ok(GroupByItem::GroupingSets(sets))
            } else {
                Ok(GroupByItem::Expr(p.parse_expr()?))
            }
        })
    }

    fn parse_order_by_list(&mut self) -> Result<Vec<OrderByExpr>, SqlSyntaxError> {
        self.parse_comma_list(|p| {
            let expr = p.parse_expr()?;
            let start = expr.span();
            let asc = if p.eat(TokenKind::Asc).is_some() {
                Some(true)
            } else if p.eat(TokenKind::Desc).is_some() {
                Some(false)
            } else {
                None
            };
            let nulls_first = if p.eat(TokenKind::Nulls).is_some() {
                if p.eat(TokenKind::First).is_some() {
                    Some(true)
                } else {
                    p.expect(TokenKind::Last)?;
                    Some(false)
                }
            } else {
                None
            };
            let end = p
                .tokens
                .get(p.pos.saturating_sub(1))
                .map(|t| t.span)
                .unwrap_or(start);
            Ok(OrderByExpr {
                expr,
                asc,
                nulls_first,
                span: start.merge(end),
            })
        })
    }

    // -----------------------------------------------------------------------
    // DML: INSERT, UPDATE, DELETE, MERGE
    // -----------------------------------------------------------------------

    fn parse_insert(&mut self, with: Option<WithClause>) -> Result<InsertStmt, SqlSyntaxError> {
        let start = with
            .as_ref()
            .map(|w| w.span)
            .unwrap_or_else(|| self.current().span);
        self.expect(TokenKind::Insert)?;
        self.expect(TokenKind::Into)?;
        let table = self.parse_object_name()?;

        let columns =
            if self.peek() == TokenKind::LParen && !self.looks_like_subquery_after_lparen() {
                self.advance();
                let cols = self.parse_comma_list(Self::parse_ident)?;
                self.expect(TokenKind::RParen)?;
                cols
            } else {
                Vec::new()
            };

        let source = if self.eat(TokenKind::Default).is_some() {
            self.expect(TokenKind::Values)?;
            InsertSource::DefaultValues
        } else if self.peek() == TokenKind::Values {
            InsertSource::Values(self.parse_values_rows()?)
        } else {
            let sub_with = if self.peek() == TokenKind::With {
                Some(self.parse_with_clause()?)
            } else {
                None
            };
            InsertSource::Query(Box::new(self.parse_query(sub_with)?))
        };

        let on_conflict = if self.eat(TokenKind::On).is_some() {
            let oc_start = self
                .tokens
                .get(self.pos.saturating_sub(1))
                .map(|t| t.span)
                .unwrap_or(start);
            self.expect(TokenKind::Conflict)?;
            let target_columns = if self.eat(TokenKind::LParen).is_some() {
                let cols = self.parse_comma_list(Self::parse_ident)?;
                self.expect(TokenKind::RParen)?;
                cols
            } else {
                Vec::new()
            };
            self.expect(TokenKind::Do)?;
            let action = if self.eat(TokenKind::Nothing).is_some() {
                OnConflictAction::DoNothing
            } else {
                self.expect(TokenKind::Update)?;
                self.expect(TokenKind::Set)?;
                let assignments = self.parse_assignments()?;
                let selection = if self.eat(TokenKind::Where).is_some() {
                    Some(self.parse_expr()?)
                } else {
                    None
                };
                OnConflictAction::DoUpdate {
                    assignments,
                    selection,
                }
            };
            let end = self
                .tokens
                .get(self.pos.saturating_sub(1))
                .map(|t| t.span)
                .unwrap_or(oc_start);
            Some(OnConflict {
                target_columns,
                action,
                span: oc_start.merge(end),
            })
        } else {
            None
        };

        let returning = if self.eat(TokenKind::Returning).is_some() {
            self.parse_select_items()?
        } else {
            Vec::new()
        };

        let end = self
            .tokens
            .get(self.pos.saturating_sub(1))
            .map(|t| t.span)
            .unwrap_or(start);

        Ok(InsertStmt {
            with,
            table,
            columns,
            source,
            on_conflict,
            returning,
            span: start.merge(end),
        })
    }

    fn looks_like_subquery_after_lparen(&self) -> bool {
        matches!(self.peek_at(1), TokenKind::Select | TokenKind::With)
    }

    fn parse_assignments(&mut self) -> Result<Vec<Assignment>, SqlSyntaxError> {
        self.parse_comma_list(|p| {
            let column = p.parse_ident()?;
            let start = column.span;
            p.expect(TokenKind::Eq)?;
            let value = p.parse_expr()?;
            let end = value.span();
            Ok(Assignment {
                column,
                value,
                span: start.merge(end),
            })
        })
    }

    fn parse_update(&mut self, with: Option<WithClause>) -> Result<UpdateStmt, SqlSyntaxError> {
        let start = with
            .as_ref()
            .map(|w| w.span)
            .unwrap_or_else(|| self.current().span);
        self.expect(TokenKind::Update)?;
        let table = self.parse_object_name()?;
        let alias = self.parse_optional_alias()?;
        self.expect(TokenKind::Set)?;
        let assignments = self.parse_assignments()?;
        let from = if self.eat(TokenKind::From).is_some() {
            self.parse_comma_list(Self::parse_table_factor)?
        } else {
            Vec::new()
        };
        let selection = if self.eat(TokenKind::Where).is_some() {
            Some(self.parse_expr()?)
        } else {
            None
        };
        let returning = if self.eat(TokenKind::Returning).is_some() {
            self.parse_select_items()?
        } else {
            Vec::new()
        };
        let end = self
            .tokens
            .get(self.pos.saturating_sub(1))
            .map(|t| t.span)
            .unwrap_or(start);

        Ok(UpdateStmt {
            with,
            table,
            alias,
            assignments,
            from,
            selection,
            returning,
            span: start.merge(end),
        })
    }

    fn parse_delete(&mut self, with: Option<WithClause>) -> Result<DeleteStmt, SqlSyntaxError> {
        let start = with
            .as_ref()
            .map(|w| w.span)
            .unwrap_or_else(|| self.current().span);
        self.expect(TokenKind::Delete)?;
        self.expect(TokenKind::From)?;
        let table = self.parse_object_name()?;
        let alias = self.parse_optional_alias()?;
        let selection = if self.eat(TokenKind::Where).is_some() {
            Some(self.parse_expr()?)
        } else {
            None
        };
        let returning = if self.eat(TokenKind::Returning).is_some() {
            self.parse_select_items()?
        } else {
            Vec::new()
        };
        let end = self
            .tokens
            .get(self.pos.saturating_sub(1))
            .map(|t| t.span)
            .unwrap_or(start);

        Ok(DeleteStmt {
            with,
            table,
            alias,
            selection,
            returning,
            span: start.merge(end),
        })
    }

    fn parse_merge(&mut self) -> Result<MergeStmt, SqlSyntaxError> {
        let start = self.expect(TokenKind::Merge)?.span;
        self.expect(TokenKind::Into)?;
        let target = self.parse_object_name()?;
        let target_alias = self.parse_optional_alias()?;
        self.expect(TokenKind::Using)?;
        let source = self.parse_table_relation()?;
        self.expect(TokenKind::On)?;
        let on = self.parse_expr()?;

        let mut clauses = Vec::new();
        while self.peek() == TokenKind::When {
            let c_start = self.advance().span;
            let matched = if self.eat(TokenKind::Not).is_some() {
                self.expect(TokenKind::Matched)?;
                false
            } else {
                self.expect(TokenKind::Matched)?;
                true
            };
            let predicate = if self.eat(TokenKind::And).is_some() {
                Some(self.parse_expr()?)
            } else {
                None
            };
            self.expect(TokenKind::Then)?;
            let action = match self.peek() {
                TokenKind::Update => {
                    self.advance();
                    self.expect(TokenKind::Set)?;
                    MergeAction::Update(self.parse_assignments()?)
                }
                TokenKind::Delete => {
                    self.advance();
                    MergeAction::Delete
                }
                TokenKind::Insert => {
                    self.advance();
                    let columns = if self.eat(TokenKind::LParen).is_some() {
                        let cols = self.parse_comma_list(Self::parse_ident)?;
                        self.expect(TokenKind::RParen)?;
                        cols
                    } else {
                        Vec::new()
                    };
                    self.expect(TokenKind::Values)?;
                    self.expect(TokenKind::LParen)?;
                    let values = self.parse_comma_list(Self::parse_expr)?;
                    self.expect(TokenKind::RParen)?;
                    MergeAction::Insert { columns, values }
                }
                TokenKind::Do => {
                    self.advance();
                    self.expect(TokenKind::Nothing)?;
                    MergeAction::DoNothing
                }
                _ => {
                    return Err(self.err_unexpected(&["UPDATE", "DELETE", "INSERT", "DO NOTHING"]));
                }
            };
            let end = self
                .tokens
                .get(self.pos.saturating_sub(1))
                .map(|t| t.span)
                .unwrap_or(c_start);
            clauses.push(MergeClause {
                matched,
                predicate,
                action,
                span: c_start.merge(end),
            });
        }

        if clauses.is_empty() {
            return Err(self.err_unexpected(&["WHEN"]));
        }

        let end = clauses.last().map(|c| c.span).unwrap_or(start);
        Ok(MergeStmt {
            target,
            target_alias,
            source,
            on,
            clauses,
            span: start.merge(end),
        })
    }

    // -----------------------------------------------------------------------
    // DDL: CREATE / DROP / ALTER / TRUNCATE
    // -----------------------------------------------------------------------

    fn skip_constraint_attrs(&mut self) {
        loop {
            if self.peek() == TokenKind::Not {
                let next_is_def_or_val = self
                    .tokens
                    .get(self.pos + 1)
                    .map(|t| {
                        t.lexeme.eq_ignore_ascii_case("DEFERRABLE")
                            || t.lexeme.eq_ignore_ascii_case("VALID")
                    })
                    .unwrap_or(false);
                if next_is_def_or_val {
                    self.advance();
                    self.advance();
                    continue;
                }
                break;
            }
            if self.eat_ident_keyword("DEFERRABLE")
                || self.eat_ident_keyword("INITIALLY")
                || self.eat_ident_keyword("DEFERRED")
                || self.eat_ident_keyword("IMMEDIATE")
            {
                continue;
            }
            break;
        }
    }

    fn eat_ident_keyword(&mut self, kw: &str) -> bool {
        if self.peek() == TokenKind::Ident && self.current().lexeme.eq_ignore_ascii_case(kw) {
            self.advance();
            true
        } else {
            false
        }
    }

    fn parse_create(&mut self) -> Result<Statement, SqlSyntaxError> {
        let start = self.expect(TokenKind::Create)?.span;
        let _or_replace = if self.eat(TokenKind::Or).is_some() {
            if !self.eat_ident_keyword("REPLACE") {
                return Err(self.err_unexpected(&["REPLACE"]));
            }
            true
        } else {
            false
        };
        let temporary =
            self.eat(TokenKind::Temp).is_some() || self.eat(TokenKind::Temporary).is_some();

        if self.eat_ident_keyword("FUNCTION")
            || self.eat_ident_keyword("PROCEDURE")
            || self.eat_ident_keyword("TRIGGER")
            || (self.eat(TokenKind::Constraint).is_some() && self.eat_ident_keyword("TRIGGER"))
        {
            while !matches!(self.peek(), TokenKind::Semicolon | TokenKind::Eof) {
                self.advance();
            }
            return Ok(Statement::Set(SetStmt {
                name: ObjectName {
                    parts: vec![Ident {
                        value: "scrudb_ddl_noop".to_string(),
                        quoted: false,
                        span: start,
                    }],
                    span: start,
                },
                value: None,
                span: start,
            }));
        }

        match self.peek() {
            TokenKind::Table => Ok(Statement::CreateTable(
                self.parse_create_table(start, temporary)?,
            )),
            TokenKind::Unique => {
                self.advance();
                self.expect(TokenKind::Index)?;
                Ok(Statement::CreateIndex(
                    self.parse_create_index(start, true)?,
                ))
            }
            TokenKind::Index => {
                self.advance();
                Ok(Statement::CreateIndex(
                    self.parse_create_index(start, false)?,
                ))
            }
            TokenKind::Materialized => {
                self.advance();
                self.expect(TokenKind::View)?;
                Ok(Statement::CreateView(self.parse_create_view(start, true)?))
            }
            TokenKind::View => {
                self.advance();
                Ok(Statement::CreateView(self.parse_create_view(start, false)?))
            }
            _ => Err(self.err_unexpected(&["TABLE", "INDEX", "UNIQUE INDEX", "VIEW"])),
        }
    }

    fn parse_create_table(
        &mut self,
        start: Span,
        temporary: bool,
    ) -> Result<CreateTableStmt, SqlSyntaxError> {
        self.expect(TokenKind::Table)?;
        let if_not_exists = self.parse_if_not_exists()?;
        let name = self.parse_object_name()?;
        self.expect(TokenKind::LParen)?;

        let mut columns = Vec::new();
        let mut constraints = Vec::new();

        if self.peek() != TokenKind::RParen {
            loop {
                if self.is_table_constraint_start() {
                    constraints.push(self.parse_table_constraint()?);
                } else {
                    columns.push(self.parse_column_def()?);
                }
                if self.eat(TokenKind::Comma).is_none() {
                    break;
                }
                if self.peek() == TokenKind::RParen {
                    break;
                }
            }
        }

        let end = self.expect(TokenKind::RParen)?.span;
        Ok(CreateTableStmt {
            temporary,
            if_not_exists,
            name,
            columns,
            constraints,
            span: start.merge(end),
        })
    }

    fn is_table_constraint_start(&self) -> bool {
        matches!(
            self.peek(),
            TokenKind::Constraint
                | TokenKind::Primary
                | TokenKind::Unique
                | TokenKind::Foreign
                | TokenKind::Check
        )
    }

    fn parse_column_def(&mut self) -> Result<ColumnDef, SqlSyntaxError> {
        let name = self.parse_ident()?;
        let start = name.span;
        let data_type = self.parse_data_type()?;
        let mut constraints = Vec::new();

        loop {
            match self.peek() {
                TokenKind::Constraint => {
                    self.advance();
                    let _ = self.parse_ident()?;
                }
                TokenKind::Primary => {
                    self.advance();
                    self.expect(TokenKind::Key)?;
                    constraints.push(ColumnConstraint::PrimaryKey);
                }
                TokenKind::Not => {
                    self.advance();
                    self.expect(TokenKind::Null)?;
                    constraints.push(ColumnConstraint::NotNull);
                }
                TokenKind::Null => {
                    self.advance();
                    constraints.push(ColumnConstraint::Null);
                }
                TokenKind::Unique => {
                    self.advance();
                    constraints.push(ColumnConstraint::Unique);
                }
                TokenKind::Default => {
                    self.advance();
                    constraints.push(ColumnConstraint::Default(self.parse_expr()?));
                }
                TokenKind::Check => {
                    self.advance();
                    self.expect(TokenKind::LParen)?;
                    let expr = self.parse_expr()?;
                    self.expect(TokenKind::RParen)?;
                    constraints.push(ColumnConstraint::Check(expr));
                }
                TokenKind::References => {
                    self.advance();
                    let table = self.parse_object_name()?;
                    let column = if self.eat(TokenKind::LParen).is_some() {
                        let col = self.parse_ident()?;
                        self.expect(TokenKind::RParen)?;
                        Some(col)
                    } else {
                        None
                    };
                    constraints.push(ColumnConstraint::References { table, column });
                }
                TokenKind::Ident if self.peek_lexeme().eq_ignore_ascii_case("GENERATED") => {
                    self.advance();
                    if self.peek_lexeme().eq_ignore_ascii_case("BY") {
                        self.advance();
                        if self.peek() == TokenKind::Default {
                            self.advance();
                        }
                    } else if self.peek_lexeme().eq_ignore_ascii_case("ALWAYS") {
                        self.advance();
                    }
                    self.expect(TokenKind::As)?;
                    if self.peek_lexeme().eq_ignore_ascii_case("IDENTITY") {
                        self.advance();
                    }
                    if self.eat(TokenKind::LParen).is_some() {
                        while self.peek() != TokenKind::RParen && self.peek() != TokenKind::Eof {
                            self.advance();
                        }
                        self.expect(TokenKind::RParen)?;
                    }
                }
                TokenKind::Ident if self.peek_lexeme().eq_ignore_ascii_case("DEFERRABLE") => {
                    self.advance();
                    if self.peek_lexeme().eq_ignore_ascii_case("INITIALLY") {
                        self.advance();
                        if self.peek_lexeme().eq_ignore_ascii_case("DEFERRED")
                            || self.peek_lexeme().eq_ignore_ascii_case("IMMEDIATE")
                        {
                            self.advance();
                        }
                    }
                }
                _ => break,
            }
        }

        let end = self
            .tokens
            .get(self.pos.saturating_sub(1))
            .map(|t| t.span)
            .unwrap_or(data_type.span);

        Ok(ColumnDef {
            name,
            data_type,
            constraints,
            span: start.merge(end),
        })
    }

    fn parse_table_constraint(&mut self) -> Result<TableConstraint, SqlSyntaxError> {
        let name = if self.eat(TokenKind::Constraint).is_some() {
            Some(self.parse_ident()?)
        } else {
            None
        };

        match self.peek() {
            TokenKind::Primary => {
                self.advance();
                self.expect(TokenKind::Key)?;
                self.expect(TokenKind::LParen)?;
                let columns = self.parse_comma_list(Self::parse_ident)?;
                self.expect(TokenKind::RParen)?;
                self.skip_constraint_attrs();
                Ok(TableConstraint::PrimaryKey { name, columns })
            }
            TokenKind::Unique => {
                self.advance();
                self.expect(TokenKind::LParen)?;
                let columns = self.parse_comma_list(Self::parse_ident)?;
                self.expect(TokenKind::RParen)?;
                self.skip_constraint_attrs();
                Ok(TableConstraint::Unique { name, columns })
            }
            TokenKind::Foreign => {
                self.advance();
                self.expect(TokenKind::Key)?;
                self.expect(TokenKind::LParen)?;
                let columns = self.parse_comma_list(Self::parse_ident)?;
                self.expect(TokenKind::RParen)?;
                self.expect(TokenKind::References)?;
                let ref_table = self.parse_object_name()?;
                let ref_columns = if self.eat(TokenKind::LParen).is_some() {
                    let cols = self.parse_comma_list(Self::parse_ident)?;
                    self.expect(TokenKind::RParen)?;
                    cols
                } else {
                    Vec::new()
                };
                // Consume optional FK referential actions and deferrability clauses.
                loop {
                    if self.peek() == TokenKind::On {
                        self.advance();
                        if matches!(self.peek(), TokenKind::Delete | TokenKind::Update) {
                            self.advance();
                            if self.eat(TokenKind::Cascade).is_some()
                                || self.eat(TokenKind::Restrict).is_some()
                            {
                                continue;
                            }
                            if self.eat(TokenKind::Set).is_some() {
                                if self.eat(TokenKind::Null).is_none() {
                                    self.eat(TokenKind::Default);
                                }
                                continue;
                            }
                            if self.peek_lexeme().eq_ignore_ascii_case("NO") {
                                self.advance();
                                if self.peek_lexeme().eq_ignore_ascii_case("ACTION") {
                                    self.advance();
                                }
                                continue;
                            }
                        }
                        break;
                    }
                    if self.peek() == TokenKind::Not {
                        self.advance();
                        if self.peek_lexeme().eq_ignore_ascii_case("DEFERRABLE") {
                            self.advance();
                            continue;
                        }
                        if self.peek_lexeme().eq_ignore_ascii_case("VALID") {
                            self.advance();
                            continue;
                        }
                        break;
                    }
                    if self.peek_lexeme().eq_ignore_ascii_case("DEFERRABLE") {
                        self.advance();
                        continue;
                    }
                    if self.peek_lexeme().eq_ignore_ascii_case("INITIALLY") {
                        self.advance();
                        if self.peek_lexeme().eq_ignore_ascii_case("DEFERRED")
                            || self.peek_lexeme().eq_ignore_ascii_case("IMMEDIATE")
                        {
                            self.advance();
                        }
                        continue;
                    }
                    break;
                }
                Ok(TableConstraint::ForeignKey {
                    name,
                    columns,
                    ref_table,
                    ref_columns,
                })
            }
            TokenKind::Check => {
                self.advance();
                self.expect(TokenKind::LParen)?;
                let expr = self.parse_expr()?;
                self.expect(TokenKind::RParen)?;
                Ok(TableConstraint::Check { name, expr })
            }
            _ => Err(self.err_unexpected(&["PRIMARY KEY", "UNIQUE", "FOREIGN KEY", "CHECK"])),
        }
    }

    fn parse_data_type(&mut self) -> Result<DataType, SqlSyntaxError> {
        let first = self.parse_ident()?;
        let start = first.span;
        let mut name = first.value.to_ascii_uppercase();
        let mut end = start;

        // Support multi-word type names like DOUBLE PRECISION or CHARACTER VARYING.
        if (name == "DOUBLE" || name == "CHARACTER") && matches!(self.peek(), TokenKind::Ident) {
            let second = self.advance();
            name.push(' ');
            name.push_str(&second.lexeme.to_ascii_uppercase());
            end = second.span;
        }

        let mut args = Vec::new();
        if self.eat(TokenKind::LParen).is_some() {
            loop {
                let num_tok = self.expect(TokenKind::IntLiteral)?;
                let val = num_tok
                    .lexeme
                    .replace('_', "")
                    .parse::<u64>()
                    .map_err(|_| self.err("invalid type length", num_tok.span))?;
                args.push(val);
                if self.eat(TokenKind::Comma).is_none() {
                    break;
                }
            }
            end = self.expect(TokenKind::RParen)?.span;
        }

        let mut is_array = false;
        while self.eat(TokenKind::LBracket).is_some() {
            end = self.expect(TokenKind::RBracket)?.span;
            is_array = true;
        }

        // Support `TIMESTAMP WITH TIME ZONE` / `TIMESTAMP WITHOUT TIME ZONE`
        // and `TIME WITH TIME ZONE` / `TIME WITHOUT TIME ZONE`.
        if (name == "TIMESTAMP" || name == "TIME")
            && (self.peek() == TokenKind::With
                || self.peek_lexeme().eq_ignore_ascii_case("WITHOUT"))
        {
            let with_tok = self.advance();
            let kw = with_tok.lexeme.to_ascii_uppercase();
            if self.peek_lexeme().eq_ignore_ascii_case("TIME") {
                self.advance();
                if self.peek_lexeme().eq_ignore_ascii_case("ZONE") {
                    let zone_tok = self.advance();
                    name = format!("{name} {kw} TIME ZONE");
                    end = zone_tok.span;
                }
            }
        }

        Ok(DataType {
            name,
            args,
            is_array,
            span: start.merge(end),
        })
    }

    fn parse_create_index(
        &mut self,
        start: Span,
        unique: bool,
    ) -> Result<CreateIndexStmt, SqlSyntaxError> {
        let concurrently = self.eat(TokenKind::Concurrently).is_some();
        let if_not_exists = self.parse_if_not_exists()?;
        let name = if self.peek() == TokenKind::On {
            None
        } else {
            Some(self.parse_ident()?)
        };
        self.expect(TokenKind::On)?;
        let table = self.parse_object_name()?;
        let using = if self.eat(TokenKind::Using).is_some() {
            Some(self.parse_ident()?)
        } else {
            None
        };
        self.expect(TokenKind::LParen)?;
        let columns = self.parse_comma_list(|p| {
            let expr = p.parse_expr()?;
            // Optional PostgreSQL operator class (e.g. varchar_pattern_ops, gin_trgm_ops).
            if matches!(p.peek(), TokenKind::Ident) {
                p.advance();
            }
            if matches!(p.peek(), TokenKind::Asc | TokenKind::Desc) {
                p.advance();
            }
            if p.eat(TokenKind::Nulls).is_some() {
                let _ = p.eat(TokenKind::First).or_else(|| p.eat(TokenKind::Last));
            }
            Ok(expr)
        })?;
        self.expect(TokenKind::RParen)?;
        // Optional INCLUDE (col1, col2, ...) clause.
        if self.peek_lexeme().eq_ignore_ascii_case("INCLUDE") {
            self.advance();
            self.expect(TokenKind::LParen)?;
            let _ = self.parse_comma_list(Self::parse_ident)?;
            self.expect(TokenKind::RParen)?;
        }
        let predicate = if self.eat(TokenKind::Where).is_some() {
            Some(self.parse_expr()?)
        } else {
            None
        };
        let end = self
            .tokens
            .get(self.pos.saturating_sub(1))
            .map(|t| t.span)
            .unwrap_or(start);

        Ok(CreateIndexStmt {
            unique,
            concurrently,
            if_not_exists,
            name,
            table,
            using,
            columns,
            predicate,
            span: start.merge(end),
        })
    }

    fn parse_create_view(
        &mut self,
        start: Span,
        materialized: bool,
    ) -> Result<CreateViewStmt, SqlSyntaxError> {
        let if_not_exists = self.parse_if_not_exists()?;
        let name = self.parse_object_name()?;
        let columns = if self.eat(TokenKind::LParen).is_some() {
            let cols = self.parse_comma_list(Self::parse_ident)?;
            self.expect(TokenKind::RParen)?;
            cols
        } else {
            Vec::new()
        };
        self.expect(TokenKind::As)?;
        let with = if self.peek() == TokenKind::With {
            Some(self.parse_with_clause()?)
        } else {
            None
        };
        let query = self.parse_query(with)?;
        let end = query.span;
        Ok(CreateViewStmt {
            materialized,
            if_not_exists,
            name,
            columns,
            query: Box::new(query),
            span: start.merge(end),
        })
    }

    fn parse_drop(&mut self) -> Result<Statement, SqlSyntaxError> {
        let start = self.expect(TokenKind::Drop)?.span;
        let is_table = self.eat(TokenKind::Table).is_some();
        let kind = if is_table {
            "TABLE".to_string()
        } else if self.eat(TokenKind::Index).is_some() {
            let _ = self.eat(TokenKind::Concurrently);
            "INDEX".to_string()
        } else if self.eat(TokenKind::View).is_some() {
            "VIEW".to_string()
        } else if self.eat(TokenKind::Type).is_some() {
            "TYPE".to_string()
        } else if self.eat(TokenKind::Schema).is_some() {
            "SCHEMA".to_string()
        } else if self.eat_ident_keyword("TRIGGER") || self.eat_ident_keyword("FUNCTION") {
            let mut names = Vec::new();
            while !matches!(self.peek(), TokenKind::Semicolon | TokenKind::Eof) {
                if let TokenKind::Ident | TokenKind::QuotedIdent = self.peek()
                    && names.is_empty()
                {
                    let kw = self.current().lexeme.to_ascii_uppercase();
                    if kw != "IF"
                        && kw != "EXISTS"
                        && let Ok(n) = self.parse_object_name()
                    {
                        names.push(n);
                        continue;
                    }
                }
                self.advance();
            }
            return Ok(Statement::DropObject {
                kind: "OBJECT".to_string(),
                if_exists: true,
                names,
            });
        } else {
            return Err(self.err_unexpected(&["TABLE", "INDEX", "VIEW", "TYPE", "SCHEMA"]));
        };
        let if_exists = self.parse_if_exists()?;
        let names = self.parse_comma_list(Self::parse_object_name)?;
        let cascade = if self.eat(TokenKind::Cascade).is_some() {
            true
        } else {
            self.eat(TokenKind::Restrict);
            false
        };
        let end = self
            .tokens
            .get(self.pos.saturating_sub(1))
            .map(|t| t.span)
            .unwrap_or(start);
        if is_table {
            Ok(Statement::DropTable(DropTableStmt {
                if_exists,
                names,
                cascade,
                span: start.merge(end),
            }))
        } else {
            Ok(Statement::DropObject {
                kind,
                if_exists,
                names,
            })
        }
    }

    fn parse_alter(&mut self) -> Result<Statement, SqlSyntaxError> {
        let start = self.expect(TokenKind::Alter)?.span;
        if self.eat(TokenKind::Index).is_some() {
            let _if_exists = if self.eat(TokenKind::If).is_some() {
                self.expect(TokenKind::Exists)?;
                true
            } else {
                false
            };
            let name = self.parse_object_name()?;
            while !matches!(self.peek(), TokenKind::Semicolon | TokenKind::Eof) {
                self.advance();
            }
            return Ok(Statement::Set(SetStmt {
                name,
                value: None,
                span: start,
            }));
        }
        self.expect(TokenKind::Table)?;
        let name = self.parse_object_name()?;

        let operation = match self.peek() {
            TokenKind::Add => {
                self.advance();
                if self.is_table_constraint_start() {
                    AlterTableOp::AddConstraint(self.parse_table_constraint()?)
                } else {
                    self.eat(TokenKind::Column);
                    AlterTableOp::AddColumn(self.parse_column_def()?)
                }
            }
            TokenKind::Drop => {
                self.advance();
                if self.eat(TokenKind::Constraint).is_some() {
                    let if_exists = self.parse_if_exists()?;
                    let con_name = self.parse_ident()?;
                    if self.eat(TokenKind::Cascade).is_none() {
                        self.eat(TokenKind::Restrict);
                    }
                    AlterTableOp::DropConstraint {
                        name: con_name,
                        if_exists,
                    }
                } else {
                    self.eat(TokenKind::Column);
                    let if_exists = self.parse_if_exists()?;
                    let col_name = self.parse_ident()?;
                    let cascade = if self.eat(TokenKind::Cascade).is_some() {
                        true
                    } else {
                        self.eat(TokenKind::Restrict);
                        false
                    };
                    AlterTableOp::DropColumn {
                        name: col_name,
                        if_exists,
                        cascade,
                    }
                }
            }
            TokenKind::Alter => {
                self.advance();
                self.eat(TokenKind::Column);
                let col_name = self.parse_ident()?;
                let mut parts = Vec::new();
                while !matches!(self.peek(), TokenKind::Semicolon | TokenKind::Eof) {
                    parts.push(self.advance().lexeme.to_string());
                }
                AlterTableOp::AlterColumn {
                    name: col_name,
                    action: parts.join(" "),
                }
            }
            TokenKind::Rename => {
                self.advance();
                if self.eat(TokenKind::To).is_some() {
                    AlterTableOp::RenameTable(self.parse_ident()?)
                } else {
                    self.eat(TokenKind::Column);
                    let old_name = self.parse_ident()?;
                    self.expect(TokenKind::To)?;
                    let new_name = self.parse_ident()?;
                    AlterTableOp::RenameColumn { old_name, new_name }
                }
            }
            _ => return Err(self.err_unexpected(&["ADD", "DROP", "ALTER", "RENAME"])),
        };

        let end = self
            .tokens
            .get(self.pos.saturating_sub(1))
            .map(|t| t.span)
            .unwrap_or(start);
        Ok(Statement::AlterTable(AlterTableStmt {
            name,
            operation,
            span: start.merge(end),
        }))
    }

    fn parse_truncate(&mut self) -> Result<TruncateStmt, SqlSyntaxError> {
        let start = self.expect(TokenKind::Truncate)?.span;
        self.eat(TokenKind::Table);
        let tables = self.parse_comma_list(Self::parse_object_name)?;
        let cascade = if self.eat(TokenKind::Cascade).is_some() {
            true
        } else {
            self.eat(TokenKind::Restrict);
            false
        };
        let end = self
            .tokens
            .get(self.pos.saturating_sub(1))
            .map(|t| t.span)
            .unwrap_or(start);
        Ok(TruncateStmt {
            tables,
            cascade,
            span: start.merge(end),
        })
    }

    fn parse_if_exists(&mut self) -> Result<bool, SqlSyntaxError> {
        if self.eat(TokenKind::If).is_some() {
            self.expect(TokenKind::Exists)?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    fn parse_if_not_exists(&mut self) -> Result<bool, SqlSyntaxError> {
        if self.eat(TokenKind::If).is_some() {
            self.expect(TokenKind::Not)?;
            self.expect(TokenKind::Exists)?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    // -----------------------------------------------------------------------
    // Transactions, session, admin, EXPLAIN
    // -----------------------------------------------------------------------

    fn parse_begin(&mut self) -> Result<Statement, SqlSyntaxError> {
        let first = self.advance();
        let start = first.span;
        if first.kind == TokenKind::Start {
            self.expect(TokenKind::Transaction)?;
        } else if self.eat(TokenKind::Work).is_none() {
            self.eat(TokenKind::Transaction);
        }

        let mut isolation = None;
        let mut read_only = None;

        loop {
            if self.eat(TokenKind::Isolation).is_some() {
                self.expect(TokenKind::Level)?;
                let mut words = Vec::new();
                while matches!(self.peek(), TokenKind::Ident | TokenKind::Read) {
                    words.push(self.advance().lexeme.to_ascii_uppercase());
                }
                if words.is_empty() {
                    return Err(self.err_unexpected(&["isolation level"]));
                }
                isolation = Some(words.join(" "));
            } else if self.eat(TokenKind::Read).is_some() {
                if self.eat(TokenKind::Only).is_some() {
                    read_only = Some(true);
                } else if self.eat(TokenKind::Write).is_some() {
                    read_only = Some(false);
                } else {
                    return Err(self.err_unexpected(&["ONLY", "WRITE"]));
                }
            } else if self.eat(TokenKind::Comma).is_some() {
                continue;
            } else {
                break;
            }
        }

        let end = self
            .tokens
            .get(self.pos.saturating_sub(1))
            .map(|t| t.span)
            .unwrap_or(start);

        Ok(Statement::Transaction(TransactionStmt::Begin {
            isolation,
            read_only,
            span: start.merge(end),
        }))
    }

    fn parse_commit(&mut self) -> Result<Statement, SqlSyntaxError> {
        let start = self.expect(TokenKind::Commit)?.span;
        if self.eat(TokenKind::Work).is_none() {
            self.eat(TokenKind::Transaction);
        }
        let end = self
            .tokens
            .get(self.pos.saturating_sub(1))
            .map(|t| t.span)
            .unwrap_or(start);
        Ok(Statement::Transaction(TransactionStmt::Commit(
            start.merge(end),
        )))
    }

    fn parse_rollback(&mut self) -> Result<Statement, SqlSyntaxError> {
        let start = self.expect(TokenKind::Rollback)?.span;
        if self.eat(TokenKind::Work).is_none() {
            self.eat(TokenKind::Transaction);
        }
        if self.eat(TokenKind::To).is_some() {
            self.eat(TokenKind::Savepoint);
            let name = self.parse_ident()?;
            let end = name.span;
            Ok(Statement::Savepoint(SavepointStmt::RollbackTo {
                name,
                span: start.merge(end),
            }))
        } else {
            let end = self
                .tokens
                .get(self.pos.saturating_sub(1))
                .map(|t| t.span)
                .unwrap_or(start);
            Ok(Statement::Transaction(TransactionStmt::Rollback(
                start.merge(end),
            )))
        }
    }

    fn parse_savepoint(&mut self) -> Result<Statement, SqlSyntaxError> {
        let start = self.expect(TokenKind::Savepoint)?.span;
        let name = self.parse_ident()?;
        let end = name.span;
        Ok(Statement::Savepoint(SavepointStmt::Create {
            name,
            span: start.merge(end),
        }))
    }

    fn parse_release_savepoint(&mut self) -> Result<Statement, SqlSyntaxError> {
        let start = self.expect(TokenKind::Release)?.span;
        self.eat(TokenKind::Savepoint);
        let name = self.parse_ident()?;
        let end = name.span;
        Ok(Statement::Savepoint(SavepointStmt::Release {
            name,
            span: start.merge(end),
        }))
    }

    fn parse_set(&mut self) -> Result<SetStmt, SqlSyntaxError> {
        let start = self.expect(TokenKind::Set)?.span;
        if self.peek_lexeme().eq_ignore_ascii_case("CONSTRAINTS") {
            let con_kw = self.advance();
            let mut parts = Vec::new();
            while !matches!(self.peek(), TokenKind::Semicolon | TokenKind::Eof) {
                parts.push(self.advance().lexeme.to_string());
            }
            let end = self
                .tokens
                .get(self.pos.saturating_sub(1))
                .map(|t| t.span)
                .unwrap_or(con_kw.span);
            return Ok(SetStmt {
                name: ObjectName {
                    parts: vec![Ident::new("CONSTRAINTS", false, con_kw.span)],
                    span: con_kw.span,
                },
                value: Some(Expr::Literal {
                    value: LiteralValue::String(parts.join(" ")),
                    span: start.merge(end),
                }),
                span: start.merge(end),
            });
        }
        let name = self.parse_object_name()?;
        if self.eat(TokenKind::Eq).is_none() {
            self.expect(TokenKind::To)?;
        }
        let value = if self.eat(TokenKind::Default).is_some() {
            None
        } else {
            Some(self.parse_expr()?)
        };
        let end = self
            .tokens
            .get(self.pos.saturating_sub(1))
            .map(|t| t.span)
            .unwrap_or(start);
        Ok(SetStmt {
            name,
            value,
            span: start.merge(end),
        })
    }

    fn parse_show(&mut self) -> Result<ShowStmt, SqlSyntaxError> {
        let start = self.expect(TokenKind::Show)?.span;
        let name = self.parse_object_name()?;
        let end = name.span;
        Ok(ShowStmt {
            name,
            span: start.merge(end),
        })
    }

    fn parse_reset(&mut self) -> Result<ResetStmt, SqlSyntaxError> {
        let start = self.expect(TokenKind::Reset)?.span;
        let name = self.parse_object_name()?;
        let end = name.span;
        Ok(ResetStmt {
            name,
            span: start.merge(end),
        })
    }

    fn parse_explain(&mut self) -> Result<ExplainStmt, SqlSyntaxError> {
        let start = self.expect(TokenKind::Explain)?.span;
        let mut analyze = false;
        let mut format = None;

        if self.eat(TokenKind::LParen).is_some() {
            loop {
                match self.peek() {
                    TokenKind::Analyze => {
                        self.advance();
                        analyze = true;
                    }
                    TokenKind::Format => {
                        self.advance();
                        let fmt_tok = self.parse_ident()?;
                        format = Some(fmt_tok.value.to_ascii_uppercase());
                    }
                    _ => return Err(self.err_unexpected(&["ANALYZE", "FORMAT"])),
                }
                if self.eat(TokenKind::Comma).is_none() {
                    break;
                }
            }
            self.expect(TokenKind::RParen)?;
        } else {
            if self.eat(TokenKind::Analyze).is_some() {
                analyze = true;
            }
            if self.eat(TokenKind::Format).is_some() {
                let fmt_tok = self.parse_ident()?;
                format = Some(fmt_tok.value.to_ascii_uppercase());
            }
        }

        let statement = self.parse_statement()?;
        let end = self
            .tokens
            .get(self.pos.saturating_sub(1))
            .map(|t| t.span)
            .unwrap_or(start);

        Ok(ExplainStmt {
            analyze,
            format,
            statement: Box::new(statement),
            span: start.merge(end),
        })
    }

    fn parse_vacuum(&mut self) -> Result<VacuumStmt, SqlSyntaxError> {
        let start = self.expect(TokenKind::Vacuum)?.span;
        let table = if self.starts_object_name() {
            Some(self.parse_object_name()?)
        } else {
            None
        };
        let end = table.as_ref().map(|t| t.span).unwrap_or(start);
        Ok(VacuumStmt {
            table,
            span: start.merge(end),
        })
    }

    fn parse_analyze(&mut self) -> Result<AnalyzeStmt, SqlSyntaxError> {
        let start = self.expect(TokenKind::Analyze)?.span;
        let table = if self.starts_object_name() {
            Some(self.parse_object_name()?)
        } else {
            None
        };
        let end = table.as_ref().map(|t| t.span).unwrap_or(start);
        Ok(AnalyzeStmt {
            table,
            span: start.merge(end),
        })
    }

    fn parse_reindex(&mut self) -> Result<ReindexStmt, SqlSyntaxError> {
        let start = self.expect(TokenKind::Reindex)?.span;
        // Skip optional object kind keyword (TABLE, INDEX, SCHEMA).
        if matches!(
            self.peek(),
            TokenKind::Table | TokenKind::Index | TokenKind::Schema
        ) {
            self.advance();
        }
        let target = if self.starts_object_name() {
            Some(self.parse_object_name()?)
        } else {
            None
        };
        let end = target.as_ref().map(|t| t.span).unwrap_or(start);
        Ok(ReindexStmt {
            target,
            span: start.merge(end),
        })
    }

    fn starts_object_name(&self) -> bool {
        matches!(self.peek(), TokenKind::Ident | TokenKind::QuotedIdent)
    }

    // -----------------------------------------------------------------------
    // Pratt expression parser
    // -----------------------------------------------------------------------

    /// Parses a full SQL expression.
    pub fn parse_expr(&mut self) -> Result<Expr, SqlSyntaxError> {
        self.parse_expr_bp(0)
    }

    fn parse_expr_bp(&mut self, min_bp: u8) -> Result<Expr, SqlSyntaxError> {
        let start = self.current().span;
        self.enter_depth(start)?;
        let res = (|| {
            let mut lhs = self.parse_prefix_expr()?;

            loop {
                // Postfix type cast: `expr::type`
                if self.peek() == TokenKind::DoubleColon && 100 >= min_bp {
                    self.advance();
                    let data_type = self.parse_data_type()?;
                    let span = lhs.span().merge(data_type.span);
                    lhs = Expr::Cast {
                        expr: Box::new(lhs),
                        data_type,
                        span,
                    };
                    continue;
                }

                // Special SQL predicates with binding power 35..=40.
                if self.peek() == TokenKind::Is && 35 >= min_bp {
                    self.advance();
                    let negated = self.eat(TokenKind::Not).is_some();
                    let span_end;
                    lhs = if let Some(tok) = self.eat(TokenKind::Null) {
                        span_end = tok.span;
                        Expr::IsNull {
                            span: lhs.span().merge(span_end),
                            expr: Box::new(lhs),
                            negated,
                        }
                    } else if let Some(tok) = self.eat(TokenKind::True) {
                        span_end = tok.span;
                        Expr::IsBool {
                            span: lhs.span().merge(span_end),
                            expr: Box::new(lhs),
                            value: true,
                            negated,
                        }
                    } else if let Some(tok) = self.eat(TokenKind::False) {
                        span_end = tok.span;
                        Expr::IsBool {
                            span: lhs.span().merge(span_end),
                            expr: Box::new(lhs),
                            value: false,
                            negated,
                        }
                    } else {
                        return Err(self.err_unexpected(&["NULL", "TRUE", "FALSE"]));
                    };
                    continue;
                }

                // `[NOT] IN`, `[NOT] BETWEEN`, `[NOT] LIKE|ILIKE`
                if 40 >= min_bp {
                    let negated = self.peek() == TokenKind::Not
                        && matches!(
                            self.peek_at(1),
                            TokenKind::In | TokenKind::Between | TokenKind::Like | TokenKind::Ilike
                        );
                    if negated
                        || matches!(
                            self.peek(),
                            TokenKind::In | TokenKind::Between | TokenKind::Like | TokenKind::Ilike
                        )
                    {
                        if negated {
                            self.advance();
                        }
                        lhs = match self.peek() {
                            TokenKind::In => self.parse_in_expr(lhs, negated)?,
                            TokenKind::Between => self.parse_between_expr(lhs, negated)?,
                            TokenKind::Like => self.parse_like_expr(lhs, false, negated)?,
                            TokenKind::Ilike => self.parse_like_expr(lhs, true, negated)?,
                            _ => unreachable!(),
                        };
                        continue;
                    }
                }

                // Binary operators via Pratt binding powers.
                let Some((l_bp, r_bp, op)) = infix_binding_power(self.peek()) else {
                    break;
                };
                if l_bp < min_bp {
                    break;
                }
                self.advance();
                let rhs = self.parse_expr_bp(r_bp)?;
                let span = lhs.span().merge(rhs.span());
                lhs = Expr::Binary {
                    left: Box::new(lhs),
                    op,
                    right: Box::new(rhs),
                    span,
                };
            }

            Ok(lhs)
        })();
        self.leave_depth();
        res
    }

    fn parse_prefix_expr(&mut self) -> Result<Expr, SqlSyntaxError> {
        let tok = self.current();
        match tok.kind {
            // Unary prefix operators.
            TokenKind::Plus => {
                self.advance();
                let expr = self.parse_expr_bp(90)?;
                let span = tok.span.merge(expr.span());
                Ok(Expr::Unary {
                    op: UnaryOp::Plus,
                    expr: Box::new(expr),
                    span,
                })
            }
            TokenKind::Minus => {
                self.advance();
                let expr = self.parse_expr_bp(90)?;
                let span = tok.span.merge(expr.span());
                Ok(Expr::Unary {
                    op: UnaryOp::Minus,
                    expr: Box::new(expr),
                    span,
                })
            }
            TokenKind::Tilde => {
                self.advance();
                let expr = self.parse_expr_bp(90)?;
                let span = tok.span.merge(expr.span());
                Ok(Expr::Unary {
                    op: UnaryOp::BitNot,
                    expr: Box::new(expr),
                    span,
                })
            }
            TokenKind::Not => {
                self.advance();
                if self.eat(TokenKind::Exists).is_some() {
                    self.expect(TokenKind::LParen)?;
                    let subquery = self.parse_query(None)?;
                    let end = self.expect(TokenKind::RParen)?.span;
                    return Ok(Expr::Exists {
                        subquery: Box::new(subquery),
                        negated: true,
                        span: tok.span.merge(end),
                    });
                }
                let expr = self.parse_expr_bp(30)?;
                let span = tok.span.merge(expr.span());
                Ok(Expr::Unary {
                    op: UnaryOp::Not,
                    expr: Box::new(expr),
                    span,
                })
            }

            // EXISTS (SELECT ...)
            TokenKind::Exists => {
                self.advance();
                self.expect(TokenKind::LParen)?;
                let subquery = self.parse_query(None)?;
                let end = self.expect(TokenKind::RParen)?.span;
                Ok(Expr::Exists {
                    subquery: Box::new(subquery),
                    negated: false,
                    span: tok.span.merge(end),
                })
            }

            // Literals.
            TokenKind::IntLiteral => {
                self.advance();
                Ok(Expr::Literal {
                    value: LiteralValue::Int(tok.lexeme.to_string()),
                    span: tok.span,
                })
            }
            TokenKind::FloatLiteral => {
                self.advance();
                Ok(Expr::Literal {
                    value: LiteralValue::Float(tok.lexeme.to_string()),
                    span: tok.span,
                })
            }
            TokenKind::StringLiteral => {
                self.advance();
                let inner = tok
                    .lexeme
                    .strip_prefix('\'')
                    .and_then(|s| s.strip_suffix('\''))
                    .unwrap_or(tok.lexeme)
                    .replace("''", "'");
                Ok(Expr::Literal {
                    value: LiteralValue::String(inner),
                    span: tok.span,
                })
            }
            TokenKind::DollarStringLiteral => {
                self.advance();
                let value = strip_dollar_quotes(tok.lexeme);
                Ok(Expr::Literal {
                    value: LiteralValue::String(value.to_string()),
                    span: tok.span,
                })
            }
            TokenKind::HexLiteral => {
                self.advance();
                Ok(Expr::Literal {
                    value: LiteralValue::Hex(tok.lexeme.to_string()),
                    span: tok.span,
                })
            }
            TokenKind::BitLiteral => {
                self.advance();
                Ok(Expr::Literal {
                    value: LiteralValue::Bit(tok.lexeme.to_string()),
                    span: tok.span,
                })
            }
            TokenKind::True => {
                self.advance();
                Ok(Expr::Literal {
                    value: LiteralValue::Bool(true),
                    span: tok.span,
                })
            }
            TokenKind::False => {
                self.advance();
                Ok(Expr::Literal {
                    value: LiteralValue::Bool(false),
                    span: tok.span,
                })
            }
            TokenKind::Null => {
                self.advance();
                Ok(Expr::Literal {
                    value: LiteralValue::Null,
                    span: tok.span,
                })
            }

            // Placeholders.
            TokenKind::DollarPlaceholder => {
                self.advance();
                let index = tok
                    .lexeme
                    .strip_prefix('$')
                    .unwrap_or("0")
                    .parse::<usize>()
                    .map_err(|_| self.err("invalid parameter placeholder", tok.span))?;
                if index == 0 {
                    return Err(self.err("parameter placeholders are 1-based", tok.span));
                }
                if index > self.max_placeholder {
                    self.max_placeholder = index;
                }
                Ok(Expr::Placeholder {
                    index,
                    raw: tok.lexeme.to_string(),
                    span: tok.span,
                })
            }
            TokenKind::QuestionPlaceholder => {
                self.advance();
                self.question_count += 1;
                let index = self.question_count;
                if index > self.max_placeholder {
                    self.max_placeholder = index;
                }
                Ok(Expr::Placeholder {
                    index,
                    raw: "?".to_string(),
                    span: tok.span,
                })
            }

            // CAST(expr AS type)
            TokenKind::Cast => {
                self.advance();
                self.expect(TokenKind::LParen)?;
                let expr = self.parse_expr()?;
                self.expect(TokenKind::As)?;
                let data_type = self.parse_data_type()?;
                let end = self.expect(TokenKind::RParen)?.span;
                Ok(Expr::Cast {
                    expr: Box::new(expr),
                    data_type,
                    span: tok.span.merge(end),
                })
            }

            // CASE [operand] WHEN ... THEN ... [ELSE ...] END
            TokenKind::Case => self.parse_case_expr(),

            // ARRAY[e1, e2, ...]
            TokenKind::Array => {
                self.advance();
                self.expect(TokenKind::LBracket)?;
                let elements = if self.peek() == TokenKind::RBracket {
                    Vec::new()
                } else {
                    self.parse_comma_list(Self::parse_expr)?
                };
                let end = self.expect(TokenKind::RBracket)?.span;
                Ok(Expr::Array {
                    elements,
                    span: tok.span.merge(end),
                })
            }

            // Parenthesized expression or scalar subquery.
            TokenKind::LParen => {
                self.advance();
                if matches!(self.peek(), TokenKind::Select | TokenKind::With) {
                    let with = if self.peek() == TokenKind::With {
                        Some(self.parse_with_clause()?)
                    } else {
                        None
                    };
                    let query = self.parse_query(with)?;
                    let end = self.expect(TokenKind::RParen)?.span;
                    Ok(Expr::Subquery {
                        query: Box::new(query),
                        span: tok.span.merge(end),
                    })
                } else {
                    let expr = self.parse_expr()?;
                    self.expect(TokenKind::RParen)?;
                    Ok(expr)
                }
            }

            // Identifiers, compound identifiers, and function calls (including window functions).
            TokenKind::Ident | TokenKind::QuotedIdent => self.parse_ident_or_call(),
            kind if Self::is_unreserved_keyword(kind) && self.peek_at(1) == TokenKind::LParen => {
                self.parse_ident_or_call()
            }
            TokenKind::Default => {
                self.advance();
                Ok(Expr::Identifier(Ident::new("DEFAULT", false, tok.span)))
            }

            _ => Err(self.err_unexpected(&["expression"])),
        }
    }

    fn parse_ident_or_call(&mut self) -> Result<Expr, SqlSyntaxError> {
        let name = self.parse_object_name()?;
        let start = name.span;

        if self.peek() == TokenKind::LParen {
            self.advance();
            let distinct = if self.eat(TokenKind::Distinct).is_some() {
                true
            } else {
                self.eat(TokenKind::All);
                false
            };
            let args = if self.peek() == TokenKind::RParen {
                Vec::new()
            } else {
                self.parse_comma_list(|p| {
                    if let Some(star) = p.eat(TokenKind::Star) {
                        Ok(FunctionArg::Wildcard(star.span))
                    } else {
                        Ok(FunctionArg::Expr(p.parse_expr()?))
                    }
                })?
            };
            let mut end = self.expect(TokenKind::RParen)?.span;

            let filter = if self.eat(TokenKind::Filter).is_some() {
                self.expect(TokenKind::LParen)?;
                self.expect(TokenKind::Where)?;
                let pred = self.parse_expr()?;
                end = self.expect(TokenKind::RParen)?.span;
                Some(Box::new(pred))
            } else {
                None
            };

            let func = Expr::Function {
                name,
                distinct,
                args,
                filter,
                span: start.merge(end),
            };

            if self.eat(TokenKind::Over).is_some() {
                let spec = self.parse_window_spec()?;
                let span = start.merge(spec.span);
                return Ok(Expr::Window {
                    function: Box::new(func),
                    spec,
                    span,
                });
            }

            return Ok(func);
        }

        if name.parts.len() == 1 {
            Ok(Expr::Identifier(name.parts.into_iter().next().unwrap()))
        } else {
            Ok(Expr::CompoundIdentifier(name))
        }
    }

    fn parse_window_spec(&mut self) -> Result<WindowSpec, SqlSyntaxError> {
        let start = self.expect(TokenKind::LParen)?.span;
        let partition_by = if self.eat(TokenKind::Partition).is_some() {
            self.expect(TokenKind::By)?;
            self.parse_comma_list(Self::parse_expr)?
        } else {
            Vec::new()
        };
        let order_by = if self.eat(TokenKind::Order).is_some() {
            self.expect(TokenKind::By)?;
            self.parse_order_by_list()?
        } else {
            Vec::new()
        };
        let frame = if matches!(
            self.peek(),
            TokenKind::Rows | TokenKind::Range | TokenKind::Groups
        ) {
            Some(self.parse_window_frame()?)
        } else {
            None
        };
        let end = self.expect(TokenKind::RParen)?.span;
        Ok(WindowSpec {
            partition_by,
            order_by,
            frame,
            span: start.merge(end),
        })
    }

    fn parse_window_frame(&mut self) -> Result<WindowFrame, SqlSyntaxError> {
        let unit_tok = self.advance();
        let units = match unit_tok.kind {
            TokenKind::Rows => WindowFrameUnits::Rows,
            TokenKind::Range => WindowFrameUnits::Range,
            TokenKind::Groups => WindowFrameUnits::Groups,
            _ => unreachable!(),
        };

        let (start, end_bound) = if self.eat(TokenKind::Between).is_some() {
            let s = self.parse_window_frame_bound()?;
            self.expect(TokenKind::And)?;
            let e = self.parse_window_frame_bound()?;
            (s, Some(e))
        } else {
            (self.parse_window_frame_bound()?, None)
        };

        let end = self
            .tokens
            .get(self.pos.saturating_sub(1))
            .map(|t| t.span)
            .unwrap_or(unit_tok.span);
        Ok(WindowFrame {
            units,
            start,
            end: end_bound,
            span: unit_tok.span.merge(end),
        })
    }

    fn parse_window_frame_bound(&mut self) -> Result<WindowFrameBound, SqlSyntaxError> {
        if self.eat(TokenKind::Current).is_some() {
            self.expect(TokenKind::Row)?;
            Ok(WindowFrameBound::CurrentRow)
        } else if self.eat(TokenKind::Unbounded).is_some() {
            if self.eat(TokenKind::Preceding).is_some() {
                Ok(WindowFrameBound::UnboundedPreceding)
            } else {
                self.expect(TokenKind::Following)?;
                Ok(WindowFrameBound::UnboundedFollowing)
            }
        } else {
            let expr = self.parse_expr_bp(60)?;
            if self.eat(TokenKind::Preceding).is_some() {
                Ok(WindowFrameBound::Preceding(Box::new(expr)))
            } else {
                self.expect(TokenKind::Following)?;
                Ok(WindowFrameBound::Following(Box::new(expr)))
            }
        }
    }

    fn parse_case_expr(&mut self) -> Result<Expr, SqlSyntaxError> {
        let start = self.expect(TokenKind::Case)?.span;
        let operand = if self.peek() == TokenKind::When {
            None
        } else {
            Some(Box::new(self.parse_expr()?))
        };

        let mut when_then = Vec::new();
        while self.eat(TokenKind::When).is_some() {
            let cond = self.parse_expr()?;
            self.expect(TokenKind::Then)?;
            let res = self.parse_expr()?;
            when_then.push((cond, res));
        }

        if when_then.is_empty() {
            return Err(self.err_unexpected(&["WHEN"]));
        }

        let else_expr = if self.eat(TokenKind::Else).is_some() {
            Some(Box::new(self.parse_expr()?))
        } else {
            None
        };

        let end = self.expect(TokenKind::End)?.span;
        Ok(Expr::Case {
            operand,
            when_then,
            else_expr,
            span: start.merge(end),
        })
    }

    fn parse_in_expr(&mut self, expr: Expr, negated: bool) -> Result<Expr, SqlSyntaxError> {
        let start = expr.span();
        self.expect(TokenKind::In)?;
        self.expect(TokenKind::LParen)?;
        if matches!(self.peek(), TokenKind::Select | TokenKind::With) {
            let with = if self.peek() == TokenKind::With {
                Some(self.parse_with_clause()?)
            } else {
                None
            };
            let subquery = self.parse_query(with)?;
            let end = self.expect(TokenKind::RParen)?.span;
            Ok(Expr::InSubquery {
                expr: Box::new(expr),
                subquery: Box::new(subquery),
                negated,
                span: start.merge(end),
            })
        } else {
            let list = self.parse_comma_list(Self::parse_expr)?;
            let end = self.expect(TokenKind::RParen)?.span;
            Ok(Expr::InList {
                expr: Box::new(expr),
                list,
                negated,
                span: start.merge(end),
            })
        }
    }

    fn parse_between_expr(&mut self, expr: Expr, negated: bool) -> Result<Expr, SqlSyntaxError> {
        let start = expr.span();
        self.expect(TokenKind::Between)?;
        let low = self.parse_expr_bp(41)?;
        self.expect(TokenKind::And)?;
        let high = self.parse_expr_bp(41)?;
        let end = high.span();
        Ok(Expr::Between {
            expr: Box::new(expr),
            low: Box::new(low),
            high: Box::new(high),
            negated,
            span: start.merge(end),
        })
    }

    fn parse_like_expr(
        &mut self,
        expr: Expr,
        case_insensitive: bool,
        negated: bool,
    ) -> Result<Expr, SqlSyntaxError> {
        let start = expr.span();
        self.advance(); // LIKE or ILIKE
        let pattern = self.parse_expr_bp(41)?;
        let escape = if self.eat(TokenKind::Escape).is_some() {
            Some(Box::new(self.parse_expr_bp(41)?))
        } else {
            None
        };
        let end = escape
            .as_deref()
            .map(Expr::span)
            .unwrap_or_else(|| pattern.span());
        Ok(Expr::Like {
            expr: Box::new(expr),
            pattern: Box::new(pattern),
            case_insensitive,
            negated,
            escape,
            span: start.merge(end),
        })
    }

    fn parse_comma_list<T, F>(&mut self, mut f: F) -> Result<Vec<T>, SqlSyntaxError>
    where
        F: FnMut(&mut Self) -> Result<T, SqlSyntaxError>,
    {
        let mut items = vec![f(self)?];
        while self.eat(TokenKind::Comma).is_some() {
            items.push(f(self)?);
        }
        Ok(items)
    }
}

fn infix_binding_power(kind: TokenKind) -> Option<(u8, u8, BinaryOp)> {
    let bp = match kind {
        TokenKind::Or => (10, 11, BinaryOp::Or),
        TokenKind::And => (20, 21, BinaryOp::And),
        TokenKind::Eq => (40, 41, BinaryOp::Eq),
        TokenKind::NotEq | TokenKind::LtGt => (40, 41, BinaryOp::NotEq),
        TokenKind::Lt => (40, 41, BinaryOp::Lt),
        TokenKind::LtEq => (40, 41, BinaryOp::LtEq),
        TokenKind::Gt => (40, 41, BinaryOp::Gt),
        TokenKind::GtEq => (40, 41, BinaryOp::GtEq),
        TokenKind::Contains => (40, 41, BinaryOp::Contains),
        TokenKind::ContainedBy => (40, 41, BinaryOp::ContainedBy),
        TokenKind::Concat => (50, 51, BinaryOp::Concat),
        TokenKind::Arrow => (50, 51, BinaryOp::Arrow),
        TokenKind::LongArrow => (50, 51, BinaryOp::LongArrow),
        TokenKind::DistanceL2 => (50, 51, BinaryOp::DistanceL2),
        TokenKind::DistanceCosine => (50, 51, BinaryOp::DistanceCosine),
        TokenKind::DistanceInnerProduct => (50, 51, BinaryOp::DistanceInnerProduct),
        TokenKind::Pipe => (50, 51, BinaryOp::BitOr),
        TokenKind::Ampersand => (50, 51, BinaryOp::BitAnd),
        TokenKind::Hash => (50, 51, BinaryOp::BitXor),
        TokenKind::Plus => (60, 61, BinaryOp::Plus),
        TokenKind::Minus => (60, 61, BinaryOp::Minus),
        TokenKind::Star => (70, 71, BinaryOp::Multiply),
        TokenKind::Slash => (70, 71, BinaryOp::Divide),
        TokenKind::Percent => (70, 71, BinaryOp::Modulo),
        TokenKind::Caret => (81, 80, BinaryOp::Power), // right-associative
        _ => return None,
    };
    Some(bp)
}

fn body_span(body: &QueryBody) -> Span {
    match body {
        QueryBody::Select(s) => s.span,
        QueryBody::Query(q) => q.span,
        QueryBody::SetOperation { span, .. } => *span,
        QueryBody::Values(rows) => match (
            rows.first().and_then(|r| r.first()),
            rows.last().and_then(|r| r.last()),
        ) {
            (Some(a), Some(b)) => a.span().merge(b.span()),
            _ => Span::default(),
        },
    }
}

fn relation_span(rel: &TableRelation) -> Span {
    match rel {
        TableRelation::Table { span, .. } | TableRelation::Subquery { span, .. } => *span,
    }
}

fn strip_dollar_quotes(raw: &str) -> &str {
    let Some(rest) = raw.strip_prefix('$') else {
        return raw;
    };
    let Some(end_tag) = rest.find('$') else {
        return raw;
    };
    let delim_len = end_tag + 2;
    if raw.len() >= delim_len * 2 {
        &raw[delim_len..raw.len() - delim_len]
    } else {
        ""
    }
}
