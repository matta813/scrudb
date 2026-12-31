//! Abstract syntax tree (AST) types for `scrudb` SQL statements and expressions.

use crate::span::Span;

/// An identifier (bare or double-quoted) with its source span.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Ident {
    /// Unquoted identifier value.
    pub value: String,
    /// Whether the identifier was originally double-quoted.
    pub quoted: bool,
    /// Source byte span.
    pub span: Span,
}

impl Ident {
    /// Creates a new [`Ident`].
    pub fn new(value: impl Into<String>, quoted: bool, span: Span) -> Self {
        Self {
            value: value.into(),
            quoted,
            span,
        }
    }
}

/// A dot-separated object name such as `schema.table` or `users`.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ObjectName {
    /// Name parts from outermost to innermost.
    pub parts: Vec<Ident>,
    /// Combined byte span.
    pub span: Span,
}

/// A top-level SQL statement.
#[derive(Clone, Debug, PartialEq)]
pub enum Statement {
    /// A `SELECT` / `WITH` / set-operation query.
    Query(Query),
    /// An `INSERT` statement.
    Insert(InsertStmt),
    /// An `UPDATE` statement.
    Update(UpdateStmt),
    /// A `DELETE` statement.
    Delete(DeleteStmt),
    /// A `MERGE` statement.
    Merge(MergeStmt),
    /// A `CREATE TABLE` statement.
    CreateTable(CreateTableStmt),
    /// A `DROP TABLE` statement.
    DropTable(DropTableStmt),
    /// A `DROP INDEX` / `DROP VIEW` / `DROP TYPE` statement.
    DropObject {
        /// Object kind (`INDEX`, `VIEW`, `TYPE`, `SCHEMA`).
        kind: String,
        /// Whether `IF EXISTS` was specified.
        if_exists: bool,
        /// Target object names.
        names: Vec<ObjectName>,
    },
    /// An `ALTER TABLE` statement.
    AlterTable(AlterTableStmt),
    /// A `TRUNCATE [TABLE]` statement.
    Truncate(TruncateStmt),
    /// A `CREATE [UNIQUE] INDEX` statement.
    CreateIndex(CreateIndexStmt),
    /// A `CREATE [MATERIALIZED] VIEW` statement.
    CreateView(CreateViewStmt),
    /// A transaction control statement (`BEGIN`, `START TRANSACTION`, `COMMIT`, `ROLLBACK`).
    Transaction(TransactionStmt),
    /// A savepoint statement (`SAVEPOINT`, `ROLLBACK TO`, `RELEASE`).
    Savepoint(SavepointStmt),
    /// A session `SET` statement.
    Set(SetStmt),
    /// A session `SHOW` statement.
    Show(ShowStmt),
    /// A session `RESET` statement.
    Reset(ResetStmt),
    /// An `EXPLAIN` statement.
    Explain(ExplainStmt),
    /// A `VACUUM` statement.
    Vacuum(VacuumStmt),
    /// An `ANALYZE` statement.
    Analyze(AnalyzeStmt),
    /// A `CHECKPOINT` statement.
    Checkpoint(Span),
    /// A `REINDEX` statement.
    Reindex(ReindexStmt),
}

/// A query with optional CTEs, set-operation body, `ORDER BY`, `LIMIT`, and `OFFSET`.
#[derive(Clone, Debug, PartialEq)]
pub struct Query {
    /// Optional `WITH [RECURSIVE]` common table expressions.
    pub with: Option<WithClause>,
    /// Query body (`SELECT`, `VALUES`, set operation, or parenthesized query).
    pub body: QueryBody,
    /// Optional `ORDER BY` items.
    pub order_by: Vec<OrderByExpr>,
    /// Optional `LIMIT` expression.
    pub limit: Option<Expr>,
    /// Optional `OFFSET` expression.
    pub offset: Option<Expr>,
    /// Source byte span.
    pub span: Span,
}

/// A `WITH [RECURSIVE]` clause containing one or more CTEs.
#[derive(Clone, Debug, PartialEq)]
pub struct WithClause {
    /// Whether `RECURSIVE` was specified.
    pub recursive: bool,
    /// Common table expressions in declaration order.
    pub ctes: Vec<Cte>,
    /// Source byte span.
    pub span: Span,
}

/// A single Common Table Expression (`name [(cols)] AS (query)`).
#[derive(Clone, Debug, PartialEq)]
pub struct Cte {
    /// CTE alias.
    pub name: Ident,
    /// Optional explicit column names.
    pub columns: Vec<Ident>,
    /// Defining query.
    pub query: Box<Query>,
    /// Source byte span.
    pub span: Span,
}

/// The body of a [`Query`].
#[derive(Clone, Debug, PartialEq)]
pub enum QueryBody {
    /// A single `SELECT` block.
    Select(Box<Select>),
    /// A `VALUES (...), (...)` clause.
    Values(Vec<Vec<Expr>>),
    /// A parenthesized sub-query.
    Query(Box<Query>),
    /// A binary set operation (`UNION`, `INTERSECT`, `EXCEPT`).
    SetOperation {
        /// Set operator.
        op: SetOp,
        /// Whether `ALL` was specified (otherwise `DISTINCT` semantics).
        all: bool,
        /// Left operand.
        left: Box<QueryBody>,
        /// Right operand.
        right: Box<QueryBody>,
        /// Combined span.
        span: Span,
    },
}

/// SQL set operation kinds.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SetOp {
    /// `UNION`
    Union,
    /// `INTERSECT`
    Intersect,
    /// `EXCEPT`
    Except,
}

/// A single `SELECT` clause.
#[derive(Clone, Debug, PartialEq)]
pub struct Select {
    /// Whether `DISTINCT` was specified.
    pub distinct: bool,
    /// Projected result columns.
    pub projection: Vec<SelectItem>,
    /// `FROM` table references.
    pub from: Vec<TableFactor>,
    /// Optional `WHERE` predicate.
    pub selection: Option<Expr>,
    /// `GROUP BY` items (expressions, `ROLLUP`, `CUBE`, `GROUPING SETS`).
    pub group_by: Vec<GroupByItem>,
    /// Optional `HAVING` predicate.
    pub having: Option<Expr>,
    /// Source byte span.
    pub span: Span,
}

/// An item in a `SELECT` projection list.
#[derive(Clone, Debug, PartialEq)]
pub enum SelectItem {
    /// `*`
    Wildcard(Span),
    /// `table.*`
    QualifiedWildcard {
        /// Table or alias qualifier.
        qualifier: ObjectName,
        /// Source byte span.
        span: Span,
    },
    /// `expr [[AS] alias]`
    Expr {
        /// Projected expression.
        expr: Expr,
        /// Optional alias.
        alias: Option<Ident>,
        /// Source byte span.
        span: Span,
    },
}

/// A `FROM` clause entry with optional chained joins.
#[derive(Clone, Debug, PartialEq)]
pub struct TableFactor {
    /// Primary table source.
    pub relation: TableRelation,
    /// Joins attached to this relation in left-to-right order.
    pub joins: Vec<Join>,
    /// Source byte span.
    pub span: Span,
}

/// A base relation in a `FROM` or `JOIN` clause.
#[derive(Clone, Debug, PartialEq)]
pub enum TableRelation {
    /// Named table with optional alias.
    Table {
        /// Table name.
        name: ObjectName,
        /// Optional alias.
        alias: Option<TableAlias>,
        /// Source byte span.
        span: Span,
    },
    /// Derived subquery table `(SELECT ...) AS alias`.
    Subquery {
        /// Subquery.
        query: Box<Query>,
        /// Optional alias.
        alias: Option<TableAlias>,
        /// Source byte span.
        span: Span,
    },
}

/// Table alias with optional column alias list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TableAlias {
    /// Alias name.
    pub name: Ident,
    /// Optional renamed columns.
    pub columns: Vec<Ident>,
    /// Source byte span.
    pub span: Span,
}

/// A SQL `JOIN` clause.
#[derive(Clone, Debug, PartialEq)]
pub struct Join {
    /// Join kind (`INNER`, `LEFT`, `RIGHT`, `FULL`, `CROSS`, `NATURAL`).
    pub kind: JoinKind,
    /// Right-hand relation.
    pub relation: TableRelation,
    /// Join condition (`ON`, `USING`, or `None`).
    pub constraint: JoinConstraint,
    /// Source byte span.
    pub span: Span,
}

/// Join type classification.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum JoinKind {
    /// `INNER JOIN` (or plain `JOIN`).
    Inner,
    /// `LEFT [OUTER] JOIN`.
    Left,
    /// `RIGHT [OUTER] JOIN`.
    Right,
    /// `FULL [OUTER] JOIN`.
    Full,
    /// `CROSS JOIN`.
    Cross,
    /// `NATURAL [LEFT|RIGHT|FULL|INNER] JOIN`.
    Natural,
}

/// Join condition syntax.
#[derive(Clone, Debug, PartialEq)]
pub enum JoinConstraint {
    /// `ON <expr>`
    On(Expr),
    /// `USING (col1, col2, ...)`
    Using(Vec<Ident>),
    /// No explicit condition (e.g. `CROSS JOIN` or `NATURAL JOIN`).
    None,
}

/// An item inside `GROUP BY`.
#[derive(Clone, Debug, PartialEq)]
pub enum GroupByItem {
    /// Plain grouping expression.
    Expr(Expr),
    /// `ROLLUP (e1, e2, ...)`
    Rollup(Vec<Expr>),
    /// `CUBE (e1, e2, ...)`
    Cube(Vec<Expr>),
    /// `GROUPING SETS ((...), (...))`
    GroupingSets(Vec<Vec<Expr>>),
}

/// An item inside `ORDER BY`.
#[derive(Clone, Debug, PartialEq)]
pub struct OrderByExpr {
    /// Sort expression.
    pub expr: Expr,
    /// `true` for `ASC`, `false` for `DESC`, `None` if unspecified.
    pub asc: Option<bool>,
    /// `true` for `NULLS FIRST`, `false` for `NULLS LAST`, `None` if unspecified.
    pub nulls_first: Option<bool>,
    /// Source byte span.
    pub span: Span,
}

/// An `INSERT` statement.
#[derive(Clone, Debug, PartialEq)]
pub struct InsertStmt {
    /// Optional `WITH` clause.
    pub with: Option<WithClause>,
    /// Target table name.
    pub table: ObjectName,
    /// Optional target column list.
    pub columns: Vec<Ident>,
    /// Source rows (`VALUES` or `SELECT`).
    pub source: InsertSource,
    /// Optional `ON CONFLICT` clause.
    pub on_conflict: Option<OnConflict>,
    /// Optional `RETURNING` projection.
    pub returning: Vec<SelectItem>,
    /// Source byte span.
    pub span: Span,
}

/// Source of rows for an `INSERT` statement.
#[derive(Clone, Debug, PartialEq)]
pub enum InsertSource {
    /// `VALUES (...), (...)`
    Values(Vec<Vec<Expr>>),
    /// `SELECT ...` / `WITH ... SELECT ...`
    Query(Box<Query>),
    /// `DEFAULT VALUES`
    DefaultValues,
}

/// An `ON CONFLICT` upsert clause.
#[derive(Clone, Debug, PartialEq)]
pub struct OnConflict {
    /// Optional conflict target columns.
    pub target_columns: Vec<Ident>,
    /// Conflict resolution action.
    pub action: OnConflictAction,
    /// Source byte span.
    pub span: Span,
}

/// Action taken on conflict in `INSERT ... ON CONFLICT`.
#[derive(Clone, Debug, PartialEq)]
pub enum OnConflictAction {
    /// `DO NOTHING`
    DoNothing,
    /// `DO UPDATE SET ... [WHERE ...]`
    DoUpdate {
        /// Column assignments.
        assignments: Vec<Assignment>,
        /// Optional `WHERE` predicate.
        selection: Option<Expr>,
    },
}

/// A `col = expr` assignment.
#[derive(Clone, Debug, PartialEq)]
pub struct Assignment {
    /// Target column name.
    pub column: Ident,
    /// Assigned expression.
    pub value: Expr,
    /// Source byte span.
    pub span: Span,
}

/// An `UPDATE` statement.
#[derive(Clone, Debug, PartialEq)]
pub struct UpdateStmt {
    /// Optional `WITH` clause.
    pub with: Option<WithClause>,
    /// Target table.
    pub table: ObjectName,
    /// Optional table alias.
    pub alias: Option<Ident>,
    /// `SET` assignments.
    pub assignments: Vec<Assignment>,
    /// Optional `FROM` clause.
    pub from: Vec<TableFactor>,
    /// Optional `WHERE` predicate.
    pub selection: Option<Expr>,
    /// Optional `RETURNING` projection.
    pub returning: Vec<SelectItem>,
    /// Source byte span.
    pub span: Span,
}

/// A `DELETE` statement.
#[derive(Clone, Debug, PartialEq)]
pub struct DeleteStmt {
    /// Optional `WITH` clause.
    pub with: Option<WithClause>,
    /// Target table.
    pub table: ObjectName,
    /// Optional table alias.
    pub alias: Option<Ident>,
    /// Optional `WHERE` predicate.
    pub selection: Option<Expr>,
    /// Optional `RETURNING` projection.
    pub returning: Vec<SelectItem>,
    /// Source byte span.
    pub span: Span,
}

/// A `MERGE INTO` statement.
#[derive(Clone, Debug, PartialEq)]
pub struct MergeStmt {
    /// Target table.
    pub target: ObjectName,
    /// Optional target alias.
    pub target_alias: Option<Ident>,
    /// Source table or subquery.
    pub source: TableRelation,
    /// `ON` join condition.
    pub on: Expr,
    /// `WHEN [NOT] MATCHED` clauses.
    pub clauses: Vec<MergeClause>,
    /// Source byte span.
    pub span: Span,
}

/// A single `WHEN` branch of a [`MergeStmt`].
#[derive(Clone, Debug, PartialEq)]
pub struct MergeClause {
    /// `true` for `WHEN MATCHED`, `false` for `WHEN NOT MATCHED`.
    pub matched: bool,
    /// Optional extra predicate (`AND <expr>`).
    pub predicate: Option<Expr>,
    /// Action to perform.
    pub action: MergeAction,
    /// Source byte span.
    pub span: Span,
}

/// Action inside a [`MergeClause`].
#[derive(Clone, Debug, PartialEq)]
pub enum MergeAction {
    /// `UPDATE SET ...`
    Update(Vec<Assignment>),
    /// `DELETE`
    Delete,
    /// `INSERT [(cols)] VALUES (...)`
    Insert {
        /// Optional column list.
        columns: Vec<Ident>,
        /// Values to insert.
        values: Vec<Expr>,
    },
    /// `DO NOTHING`
    DoNothing,
}

/// A `CREATE TABLE` statement.
#[derive(Clone, Debug, PartialEq)]
pub struct CreateTableStmt {
    /// Whether `TEMPORARY` / `TEMP` was specified.
    pub temporary: bool,
    /// Whether `IF NOT EXISTS` was specified.
    pub if_not_exists: bool,
    /// Table name.
    pub name: ObjectName,
    /// Column definitions.
    pub columns: Vec<ColumnDef>,
    /// Table-level constraints.
    pub constraints: Vec<TableConstraint>,
    /// Source byte span.
    pub span: Span,
}

/// A column definition in `CREATE TABLE` or `ALTER TABLE ADD COLUMN`.
#[derive(Clone, Debug, PartialEq)]
pub struct ColumnDef {
    /// Column name.
    pub name: Ident,
    /// Column data type.
    pub data_type: DataType,
    /// Column constraints.
    pub constraints: Vec<ColumnConstraint>,
    /// Source byte span.
    pub span: Span,
}

/// SQL data type representation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DataType {
    /// Type name (e.g. `INTEGER`, `VARCHAR`, `NUMERIC`, `TEXT[]`).
    pub name: String,
    /// Optional type arguments (e.g. `[255]` or `[10, 2]`).
    pub args: Vec<u64>,
    /// Whether this type is an array type (`[]`).
    pub is_array: bool,
    /// Source byte span.
    pub span: Span,
}

/// A column-level constraint.
#[derive(Clone, Debug, PartialEq)]
pub enum ColumnConstraint {
    /// `PRIMARY KEY`
    PrimaryKey,
    /// `NOT NULL`
    NotNull,
    /// `NULL`
    Null,
    /// `UNIQUE`
    Unique,
    /// `DEFAULT <expr>`
    Default(Expr),
    /// `CHECK (<expr>)`
    Check(Expr),
    /// `REFERENCES table [(col)]`
    References {
        /// Referenced table.
        table: ObjectName,
        /// Optional referenced column.
        column: Option<Ident>,
    },
}

/// A table-level constraint.
#[derive(Clone, Debug, PartialEq)]
pub enum TableConstraint {
    /// `[CONSTRAINT name] PRIMARY KEY (cols...)`
    PrimaryKey {
        /// Optional constraint name.
        name: Option<Ident>,
        /// Key columns.
        columns: Vec<Ident>,
    },
    /// `[CONSTRAINT name] UNIQUE (cols...)`
    Unique {
        /// Optional constraint name.
        name: Option<Ident>,
        /// Unique columns.
        columns: Vec<Ident>,
    },
    /// `[CONSTRAINT name] FOREIGN KEY (cols...) REFERENCES table [(ref_cols...)]`
    ForeignKey {
        /// Optional constraint name.
        name: Option<Ident>,
        /// Local columns.
        columns: Vec<Ident>,
        /// Referenced table.
        ref_table: ObjectName,
        /// Referenced columns.
        ref_columns: Vec<Ident>,
    },
    /// `[CONSTRAINT name] CHECK (expr)`
    Check {
        /// Optional constraint name.
        name: Option<Ident>,
        /// Check expression.
        expr: Expr,
    },
}

/// A `DROP TABLE` statement.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DropTableStmt {
    /// Whether `IF EXISTS` was specified.
    pub if_exists: bool,
    /// Table names to drop.
    pub names: Vec<ObjectName>,
    /// Whether `CASCADE` was specified.
    pub cascade: bool,
    /// Source byte span.
    pub span: Span,
}

/// An `ALTER TABLE` statement.
#[derive(Clone, Debug, PartialEq)]
pub struct AlterTableStmt {
    /// Target table.
    pub name: ObjectName,
    /// Alteration operation.
    pub operation: AlterTableOp,
    /// Source byte span.
    pub span: Span,
}

/// Supported `ALTER TABLE` operations.
#[derive(Clone, Debug, PartialEq)]
pub enum AlterTableOp {
    /// `ADD [COLUMN] <col_def>`
    AddColumn(ColumnDef),
    /// `DROP [COLUMN] [IF EXISTS] <name> [CASCADE]`
    DropColumn {
        /// Column name.
        name: Ident,
        /// Whether `IF EXISTS` was specified.
        if_exists: bool,
        /// Whether `CASCADE` was specified.
        cascade: bool,
    },
    /// `RENAME TO <new_name>`
    RenameTable(Ident),
    /// `RENAME [COLUMN] <old> TO <new>`
    RenameColumn {
        /// Existing column name.
        old_name: Ident,
        /// New column name.
        new_name: Ident,
    },
    /// `ADD <table_constraint>`
    AddConstraint(TableConstraint),
    /// `DROP CONSTRAINT [IF EXISTS] <name> [CASCADE|RESTRICT]`
    DropConstraint {
        /// Constraint name.
        name: Ident,
        /// Whether `IF EXISTS` was specified.
        if_exists: bool,
    },
    /// `ALTER [COLUMN] <name> <action>`
    AlterColumn {
        /// Column name.
        name: Ident,
        /// Raw action description (e.g. `DROP NOT NULL`, `SET NOT NULL`, `TYPE ...`).
        action: String,
    },
}

/// A `TRUNCATE [TABLE]` statement.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TruncateStmt {
    /// Tables to truncate.
    pub tables: Vec<ObjectName>,
    /// Whether `CASCADE` was specified.
    pub cascade: bool,
    /// Source byte span.
    pub span: Span,
}

/// A `CREATE [UNIQUE] INDEX` statement.
#[derive(Clone, Debug, PartialEq)]
pub struct CreateIndexStmt {
    /// Whether `UNIQUE` was specified.
    pub unique: bool,
    /// Whether `CONCURRENTLY` was specified.
    pub concurrently: bool,
    /// Whether `IF NOT EXISTS` was specified.
    pub if_not_exists: bool,
    /// Optional index name.
    pub name: Option<Ident>,
    /// Indexed table name.
    pub table: ObjectName,
    /// Optional index method (`USING btree`, `hnsw`, etc.).
    pub using: Option<Ident>,
    /// Indexed expressions or columns.
    pub columns: Vec<Expr>,
    /// Optional partial index predicate (`WHERE ...`).
    pub predicate: Option<Expr>,
    /// Source byte span.
    pub span: Span,
}

/// A `CREATE [MATERIALIZED] VIEW` statement.
#[derive(Clone, Debug, PartialEq)]
pub struct CreateViewStmt {
    /// Whether `MATERIALIZED` was specified.
    pub materialized: bool,
    /// Whether `IF NOT EXISTS` was specified.
    pub if_not_exists: bool,
    /// View name.
    pub name: ObjectName,
    /// Optional view column list.
    pub columns: Vec<Ident>,
    /// Defining query.
    pub query: Box<Query>,
    /// Source byte span.
    pub span: Span,
}

/// A transaction control statement.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TransactionStmt {
    /// `BEGIN` / `START TRANSACTION`.
    Begin {
        /// Optional isolation level text (e.g. `SERIALIZABLE`).
        isolation: Option<String>,
        /// Optional `READ ONLY` (`Some(true)`) / `READ WRITE` (`Some(false)`).
        read_only: Option<bool>,
        /// Source byte span.
        span: Span,
    },
    /// `COMMIT [WORK | TRANSACTION]`.
    Commit(Span),
    /// `ROLLBACK [WORK | TRANSACTION]`.
    Rollback(Span),
}

/// A savepoint statement.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SavepointStmt {
    /// `SAVEPOINT name`
    Create {
        /// Savepoint name.
        name: Ident,
        /// Source byte span.
        span: Span,
    },
    /// `ROLLBACK [WORK|TRANSACTION] TO [SAVEPOINT] name`
    RollbackTo {
        /// Savepoint name.
        name: Ident,
        /// Source byte span.
        span: Span,
    },
    /// `RELEASE [SAVEPOINT] name`
    Release {
        /// Savepoint name.
        name: Ident,
        /// Source byte span.
        span: Span,
    },
}

/// A session `SET` statement.
#[derive(Clone, Debug, PartialEq)]
pub struct SetStmt {
    /// Variable name.
    pub name: ObjectName,
    /// Assigned value expression (or `None` for `DEFAULT`).
    pub value: Option<Expr>,
    /// Source byte span.
    pub span: Span,
}

/// A session `SHOW` statement.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShowStmt {
    /// Variable name (`ALL` or specific setting).
    pub name: ObjectName,
    /// Source byte span.
    pub span: Span,
}

/// A session `RESET` statement.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResetStmt {
    /// Variable name (`ALL` or specific setting).
    pub name: ObjectName,
    /// Source byte span.
    pub span: Span,
}

/// An `EXPLAIN` statement.
#[derive(Clone, Debug, PartialEq)]
pub struct ExplainStmt {
    /// Whether `ANALYZE` was specified.
    pub analyze: bool,
    /// Optional output format (e.g. `TEXT`, `JSON`).
    pub format: Option<String>,
    /// Explained inner statement.
    pub statement: Box<Statement>,
    /// Source byte span.
    pub span: Span,
}

/// A `VACUUM` statement.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VacuumStmt {
    /// Optional target table.
    pub table: Option<ObjectName>,
    /// Source byte span.
    pub span: Span,
}

/// An `ANALYZE` statement.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AnalyzeStmt {
    /// Optional target table.
    pub table: Option<ObjectName>,
    /// Source byte span.
    pub span: Span,
}

/// A `REINDEX` statement.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReindexStmt {
    /// Optional target object name.
    pub target: Option<ObjectName>,
    /// Source byte span.
    pub span: Span,
}

/// A SQL expression with source span.
#[derive(Clone, Debug, PartialEq)]
pub enum Expr {
    /// Scalar literal value.
    Literal {
        /// Literal value.
        value: LiteralValue,
        /// Source byte span.
        span: Span,
    },
    /// Simple identifier (`col`).
    Identifier(Ident),
    /// Qualified identifier (`tbl.col` or `schema.tbl.col`).
    CompoundIdentifier(ObjectName),
    /// Positional parameter placeholder (`$1`, `?`).
    Placeholder {
        /// 1-based parameter index assigned by the parser.
        index: usize,
        /// Raw placeholder token text (`$1` or `?`).
        raw: String,
        /// Source byte span.
        span: Span,
    },
    /// Binary operator expression.
    Binary {
        /// Left operand.
        left: Box<Expr>,
        /// Operator.
        op: BinaryOp,
        /// Right operand.
        right: Box<Expr>,
        /// Source byte span.
        span: Span,
    },
    /// Unary prefix operator expression.
    Unary {
        /// Operator.
        op: UnaryOp,
        /// Operand.
        expr: Box<Expr>,
        /// Source byte span.
        span: Span,
    },
    /// Function call (`fn(args...) [FILTER (WHERE ...)]`).
    Function {
        /// Function name.
        name: ObjectName,
        /// Whether `DISTINCT` was specified inside arguments.
        distinct: bool,
        /// Argument expressions (`*` is represented as `Wildcard`).
        args: Vec<FunctionArg>,
        /// Optional `FILTER (WHERE <expr>)` clause.
        filter: Option<Box<Expr>>,
        /// Source byte span.
        span: Span,
    },
    /// `CASE [operand] WHEN ... THEN ... [ELSE ...] END`.
    Case {
        /// Optional base operand for simple `CASE`.
        operand: Option<Box<Expr>>,
        /// `(condition, result)` branches.
        when_then: Vec<(Expr, Expr)>,
        /// Optional `ELSE` result.
        else_expr: Option<Box<Expr>>,
        /// Source byte span.
        span: Span,
    },
    /// `CAST(expr AS type)` or `expr::type`.
    Cast {
        /// Expression being cast.
        expr: Box<Expr>,
        /// Target type.
        data_type: DataType,
        /// Source byte span.
        span: Span,
    },
    /// `expr IS [NOT] NULL`.
    IsNull {
        /// Tested expression.
        expr: Box<Expr>,
        /// `true` for `IS NOT NULL`.
        negated: bool,
        /// Source byte span.
        span: Span,
    },
    /// `expr IS [NOT] TRUE|FALSE`.
    IsBool {
        /// Tested expression.
        expr: Box<Expr>,
        /// Expected boolean value.
        value: bool,
        /// `true` for `IS NOT`.
        negated: bool,
        /// Source byte span.
        span: Span,
    },
    /// `expr [NOT] IN (e1, e2, ...)`.
    InList {
        /// Tested expression.
        expr: Box<Expr>,
        /// List values.
        list: Vec<Expr>,
        /// `true` for `NOT IN`.
        negated: bool,
        /// Source byte span.
        span: Span,
    },
    /// `expr [NOT] IN (SELECT ...)`.
    InSubquery {
        /// Tested expression.
        expr: Box<Expr>,
        /// Subquery.
        subquery: Box<Query>,
        /// `true` for `NOT IN`.
        negated: bool,
        /// Source byte span.
        span: Span,
    },
    /// `expr [NOT] BETWEEN low AND high`.
    Between {
        /// Tested expression.
        expr: Box<Expr>,
        /// Lower bound.
        low: Box<Expr>,
        /// Upper bound.
        high: Box<Expr>,
        /// `true` for `NOT BETWEEN`.
        negated: bool,
        /// Source byte span.
        span: Span,
    },
    /// `expr [NOT] (LIKE | ILIKE) pattern [ESCAPE escape]`.
    Like {
        /// Tested expression.
        expr: Box<Expr>,
        /// Pattern expression.
        pattern: Box<Expr>,
        /// `true` for `ILIKE`.
        case_insensitive: bool,
        /// `true` for `NOT LIKE` / `NOT ILIKE`.
        negated: bool,
        /// Optional `ESCAPE` expression.
        escape: Option<Box<Expr>>,
        /// Source byte span.
        span: Span,
    },
    /// `[NOT] EXISTS (SELECT ...)`.
    Exists {
        /// Subquery.
        subquery: Box<Query>,
        /// `true` for `NOT EXISTS`.
        negated: bool,
        /// Source byte span.
        span: Span,
    },
    /// Scalar subquery `(SELECT ...)`.
    Subquery {
        /// Inner query.
        query: Box<Query>,
        /// Source byte span.
        span: Span,
    },
    /// Array literal `ARRAY[e1, e2, ...]`.
    Array {
        /// Array elements.
        elements: Vec<Expr>,
        /// Source byte span.
        span: Span,
    },
    /// Window function call `<fn_expr> OVER (<window_spec>)`.
    Window {
        /// Underlying function expression.
        function: Box<Expr>,
        /// Window specification.
        spec: WindowSpec,
        /// Source byte span.
        span: Span,
    },
}

impl Expr {
    /// Returns the source byte span of this expression.
    pub fn span(&self) -> Span {
        match self {
            Self::Literal { span, .. }
            | Self::Placeholder { span, .. }
            | Self::Binary { span, .. }
            | Self::Unary { span, .. }
            | Self::Function { span, .. }
            | Self::Case { span, .. }
            | Self::Cast { span, .. }
            | Self::IsNull { span, .. }
            | Self::IsBool { span, .. }
            | Self::InList { span, .. }
            | Self::InSubquery { span, .. }
            | Self::Between { span, .. }
            | Self::Like { span, .. }
            | Self::Exists { span, .. }
            | Self::Subquery { span, .. }
            | Self::Array { span, .. }
            | Self::Window { span, .. } => *span,
            Self::Identifier(ident) => ident.span,
            Self::CompoundIdentifier(name) => name.span,
        }
    }
}

/// Scalar SQL literal values.
#[derive(Clone, Debug, PartialEq)]
pub enum LiteralValue {
    /// Integer literal text (preserved for exact precision handling downstream).
    Int(String),
    /// Floating-point literal text.
    Float(String),
    /// Unescaped string literal value.
    String(String),
    /// Boolean literal (`TRUE` / `FALSE`).
    Bool(bool),
    /// `NULL`.
    Null,
    /// Hexadecimal literal text.
    Hex(String),
    /// Bit-string literal text.
    Bit(String),
}

/// Function call argument.
#[derive(Clone, Debug, PartialEq)]
pub enum FunctionArg {
    /// `*` (e.g. `COUNT(*)`).
    Wildcard(Span),
    /// Ordinary expression argument.
    Expr(Expr),
}

/// Binary operators.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BinaryOp {
    /// `+`
    Plus,
    /// `-`
    Minus,
    /// `*`
    Multiply,
    /// `/`
    Divide,
    /// `%`
    Modulo,
    /// `^`
    Power,
    /// `=`
    Eq,
    /// `!=` / `<>`
    NotEq,
    /// `<`
    Lt,
    /// `<=`
    LtEq,
    /// `>`
    Gt,
    /// `>=`
    GtEq,
    /// `AND`
    And,
    /// `OR`
    Or,
    /// `||`
    Concat,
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
    BitAnd,
    /// `|`
    BitOr,
    /// `#`
    BitXor,
}

/// Unary prefix operators.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum UnaryOp {
    /// `+`
    Plus,
    /// `-`
    Minus,
    /// `NOT`
    Not,
    /// `~`
    BitNot,
}

/// Window specification inside `OVER (...)`.
#[derive(Clone, Debug, PartialEq)]
pub struct WindowSpec {
    /// Optional `PARTITION BY` expressions.
    pub partition_by: Vec<Expr>,
    /// Optional `ORDER BY` expressions.
    pub order_by: Vec<OrderByExpr>,
    /// Optional window frame (`ROWS` / `RANGE` / `GROUPS`).
    pub frame: Option<WindowFrame>,
    /// Source byte span.
    pub span: Span,
}

/// A window frame clause (`ROWS|RANGE|GROUPS BETWEEN start AND end`).
#[derive(Clone, Debug, PartialEq)]
pub struct WindowFrame {
    /// Frame unit.
    pub units: WindowFrameUnits,
    /// Start bound.
    pub start: WindowFrameBound,
    /// Optional end bound (if `BETWEEN ... AND ...`).
    pub end: Option<WindowFrameBound>,
    /// Source byte span.
    pub span: Span,
}

/// Units of a window frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum WindowFrameUnits {
    /// `ROWS`
    Rows,
    /// `RANGE`
    Range,
    /// `GROUPS`
    Groups,
}

/// Bound of a window frame.
#[derive(Clone, Debug, PartialEq)]
pub enum WindowFrameBound {
    /// `CURRENT ROW`
    CurrentRow,
    /// `UNBOUNDED PRECEDING`
    UnboundedPreceding,
    /// `UNBOUNDED FOLLOWING`
    UnboundedFollowing,
    /// `<expr> PRECEDING`
    Preceding(Box<Expr>),
    /// `<expr> FOLLOWING`
    Following(Box<Expr>),
}
