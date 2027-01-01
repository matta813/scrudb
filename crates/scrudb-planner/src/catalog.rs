//! Lightweight planner catalog metadata, index descriptors, partitions, and view definitions.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::fmt;

use scrudb_sql::ast::{DataType, Query};

use crate::stats::{ColumnStats, StatValue, TableStats};

/// Canonical planner column types used for binding, type inference, and overload checking.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ColumnType {
    /// Boolean (`BOOLEAN` / `BOOL`).
    Boolean,
    /// 32-bit signed integer (`INT` / `INTEGER` / `SMALLINT`).
    Int,
    /// 64-bit signed integer (`BIGINT`).
    BigInt,
    /// Floating-point number (`REAL` / `FLOAT` / `DOUBLE PRECISION`).
    Float,
    /// Arbitrary precision numeric (`NUMERIC` / `DECIMAL`).
    Numeric,
    /// UTF-8 string (`TEXT` / `VARCHAR` / `CHAR`).
    Text,
    /// Binary blob (`BYTEA`).
    Bytes,
    /// Calendar date (`DATE`).
    Date,
    /// Timestamp (`TIMESTAMP` / `TIMESTAMPTZ`).
    Timestamp,
    /// UUID (`UUID`).
    Uuid,
    /// JSON / JSONB (`JSON` / `JSONB`).
    Json,
    /// Vector embedding with optional dimension (`VECTOR(n)`).
    Vector(Option<usize>),
    /// Typed array (`T[]`).
    Array(Box<ColumnType>),
    /// Untyped SQL `NULL`.
    Null,
    /// Unknown or unresolved type.
    Unknown,
}

impl ColumnType {
    /// Converts a parsed SQL AST [`DataType`] into a planner [`ColumnType`].
    pub fn from_sql_type(dt: &DataType) -> Self {
        let base = match dt.name.to_ascii_uppercase().as_str() {
            "BOOL" | "BOOLEAN" => Self::Boolean,
            "SMALLINT" | "INT2" | "INT" | "INT4" | "INTEGER" | "SERIAL" => Self::Int,
            "BIGINT" | "INT8" | "BIGSERIAL" => Self::BigInt,
            "REAL" | "FLOAT" | "FLOAT4" | "FLOAT8" | "DOUBLE" | "DOUBLE PRECISION" => Self::Float,
            "NUMERIC" | "DECIMAL" => Self::Numeric,
            "TEXT" | "VARCHAR" | "CHARACTER VARYING" | "CHAR" | "CHARACTER" => Self::Text,
            "BYTEA" | "BLOB" => Self::Bytes,
            "DATE" => Self::Date,
            "TIMESTAMP" | "TIMESTAMPTZ" | "TIMESTAMP WITH TIME ZONE" => Self::Timestamp,
            "UUID" => Self::Uuid,
            "JSON" | "JSONB" => Self::Json,
            "VECTOR" => Self::Vector(dt.args.first().map(|v| *v as usize)),
            _ => Self::Unknown,
        };
        if dt.is_array {
            Self::Array(Box::new(base))
        } else {
            base
        }
    }

    /// Returns `true` if this type is numeric.
    pub fn is_numeric(&self) -> bool {
        matches!(self, Self::Int | Self::BigInt | Self::Float | Self::Numeric)
    }

    /// Returns `true` if this type can be compared with `other`.
    pub fn is_comparable_to(&self, other: &Self) -> bool {
        if *self == *other
            || matches!(self, Self::Null | Self::Unknown)
            || matches!(other, Self::Null | Self::Unknown)
        {
            return true;
        }
        if self.is_numeric() && other.is_numeric() {
            return true;
        }
        matches!(
            (self, other),
            (Self::Date, Self::Timestamp) | (Self::Timestamp, Self::Date)
        )
    }

    /// Computes the common supertype for binary operations and `CASE` branches.
    pub fn common_type(&self, other: &Self) -> Option<Self> {
        if *self == *other {
            return Some(self.clone());
        }
        match (self, other) {
            (Self::Null, t) | (t, Self::Null) => Some(t.clone()),
            (Self::Unknown, t) | (t, Self::Unknown) => Some(t.clone()),
            (Self::Int, Self::BigInt) | (Self::BigInt, Self::Int) => Some(Self::BigInt),
            (Self::Float, t) | (t, Self::Float) if t.is_numeric() => Some(Self::Float),
            (Self::Numeric, t) | (t, Self::Numeric) if t.is_numeric() => Some(Self::Numeric),
            (Self::Date, Self::Timestamp) | (Self::Timestamp, Self::Date) => Some(Self::Timestamp),
            _ => None,
        }
    }
}

impl fmt::Display for ColumnType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Boolean => f.write_str("BOOLEAN"),
            Self::Int => f.write_str("INTEGER"),
            Self::BigInt => f.write_str("BIGINT"),
            Self::Float => f.write_str("DOUBLE PRECISION"),
            Self::Numeric => f.write_str("NUMERIC"),
            Self::Text => f.write_str("TEXT"),
            Self::Bytes => f.write_str("BYTEA"),
            Self::Date => f.write_str("DATE"),
            Self::Timestamp => f.write_str("TIMESTAMP"),
            Self::Uuid => f.write_str("UUID"),
            Self::Json => f.write_str("JSONB"),
            Self::Vector(Some(dim)) => write!(f, "VECTOR({dim})"),
            Self::Vector(None) => f.write_str("VECTOR"),
            Self::Array(inner) => write!(f, "{inner}[]"),
            Self::Null => f.write_str("NULL"),
            Self::Unknown => f.write_str("UNKNOWN"),
        }
    }
}

/// Column definition inside a [`TableMeta`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ColumnMeta {
    /// Column name.
    pub name: String,
    /// Column data type.
    pub data_type: ColumnType,
    /// Whether `NULL` values are permitted.
    pub nullable: bool,
    /// Whether this column participates in the primary key.
    pub primary_key: bool,
    /// Whether this column has a `UNIQUE` constraint.
    pub unique: bool,
    /// Zero-based positional ordinal inside the table.
    pub ordinal: usize,
    /// Whether the column defines a `DEFAULT` expression.
    pub has_default: bool,
}

impl ColumnMeta {
    /// Creates a new nullable [`ColumnMeta`] at ordinal 0 (updated automatically by [`TableMeta::new`]).
    pub fn new(name: impl Into<String>, data_type: ColumnType) -> Self {
        Self {
            name: name.into(),
            data_type,
            nullable: true,
            primary_key: false,
            unique: false,
            ordinal: 0,
            has_default: false,
        }
    }

    /// Marks the column as `NOT NULL`.
    pub fn not_null(mut self) -> Self {
        self.nullable = false;
        self
    }

    /// Marks the column as `PRIMARY KEY` (and `NOT NULL`, `UNIQUE`).
    pub fn primary_key(mut self) -> Self {
        self.primary_key = true;
        self.unique = true;
        self.nullable = false;
        self
    }

    /// Marks the column as `UNIQUE`.
    pub fn unique(mut self) -> Self {
        self.unique = true;
        self
    }
}

/// Supported index access methods for planner cost modeling and index selection.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum IndexKind {
    /// Ordered B+Tree index (equality, range, sorting).
    BTree,
    /// Hash index (equality only).
    Hash,
    /// Generalized Inverted Index (JSON/array containment, full-text).
    Gin,
    /// Hierarchical Navigable Small World vector index (ANN distance).
    Hnsw,
    /// Block Range Index (coarse min/max chunk pruning).
    Brin,
}

impl IndexKind {
    /// Returns a human-readable label for EXPLAIN output.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::BTree => "btree",
            Self::Hash => "hash",
            Self::Gin => "gin",
            Self::Hnsw => "hnsw",
            Self::Brin => "brin",
        }
    }
}

impl fmt::Display for IndexKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Index metadata used by the optimizer for index selection and covering-index matching.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IndexMeta {
    /// Index name.
    pub name: String,
    /// Indexed table name.
    pub table: String,
    /// Access method kind.
    pub kind: IndexKind,
    /// Whether the index enforces uniqueness.
    pub unique: bool,
    /// Ordered key column names.
    pub columns: Vec<String>,
    /// Extra payload columns included for index-only (covering) scans.
    pub include_cols: Vec<String>,
    /// Optional partial-index `WHERE` predicate SQL text.
    pub partial_predicate: Option<String>,
}

impl IndexMeta {
    /// Creates a new [`IndexMeta`].
    pub fn new(
        name: impl Into<String>,
        table: impl Into<String>,
        kind: IndexKind,
        columns: Vec<String>,
    ) -> Self {
        Self {
            name: name.into(),
            table: table.into(),
            kind,
            unique: false,
            columns,
            include_cols: Vec::new(),
            partial_predicate: None,
        }
    }

    /// Marks the index as `UNIQUE`.
    pub fn with_unique(mut self, unique: bool) -> Self {
        self.unique = unique;
        self
    }

    /// Sets covering `INCLUDE (...)` columns.
    pub fn with_include_cols(mut self, include_cols: Vec<String>) -> Self {
        self.include_cols = include_cols;
        self
    }

    /// Sets an optional partial-index predicate text.
    pub fn with_partial_predicate(mut self, predicate: impl Into<String>) -> Self {
        self.partial_predicate = Some(predicate.into());
        self
    }

    /// Returns `true` if `col` matches the leading key column (case-insensitive).
    pub fn matches_leading_column(&self, col: &str) -> bool {
        self.columns
            .first()
            .is_some_and(|lead| lead.eq_ignore_ascii_case(col))
    }

    /// Returns `true` if every column in `required_cols` is present in either
    /// `columns` or `include_cols` (covering / index-only scan eligibility).
    pub fn is_covering_for(&self, required_cols: &[String]) -> bool {
        if required_cols.is_empty() {
            return true;
        }
        required_cols.iter().all(|req| {
            self.columns.iter().any(|c| c.eq_ignore_ascii_case(req))
                || self
                    .include_cols
                    .iter()
                    .any(|c| c.eq_ignore_ascii_case(req))
        })
    }
}

/// Partition or BRIN block-range chunk metadata for scan pruning.
#[derive(Clone, Debug, PartialEq)]
pub struct PartitionMeta {
    /// Partition or chunk name (e.g. `orders_2025_q1` or `brin_chunk_0`).
    pub name: String,
    /// Partition / BRIN summary column name.
    pub column: String,
    /// Minimum observed or declared value (inclusive).
    pub min_value: Option<StatValue>,
    /// Maximum observed or declared value (inclusive).
    pub max_value: Option<StatValue>,
    /// Estimated rows stored in this partition or chunk.
    pub row_count: f64,
    /// `true` if this entry represents a BRIN block-range chunk.
    pub is_brin_chunk: bool,
}

impl PartitionMeta {
    /// Creates a new partition metadata entry.
    pub fn new(
        name: impl Into<String>,
        column: impl Into<String>,
        min_value: Option<StatValue>,
        max_value: Option<StatValue>,
        row_count: f64,
    ) -> Self {
        Self {
            name: name.into(),
            column: column.into(),
            min_value,
            max_value,
            row_count: row_count.max(0.0),
            is_brin_chunk: false,
        }
    }

    /// Marks this entry as a BRIN block-range chunk.
    pub fn as_brin_chunk(mut self) -> Self {
        self.is_brin_chunk = true;
        self
    }

    /// Returns `true` if this partition could contain rows matching `col = value`.
    pub fn may_match_eq(&self, value: &StatValue) -> bool {
        if let Some(min) = &self.min_value
            && value.partial_cmp_value(min) == Some(Ordering::Less)
        {
            return false;
        }
        if let Some(max) = &self.max_value
            && value.partial_cmp_value(max) == Some(Ordering::Greater)
        {
            return false;
        }
        true
    }

    /// Returns `true` if this partition overlaps `[low, high]` (either bound may be open).
    pub fn may_match_range(
        &self,
        low: Option<&StatValue>,
        low_inclusive: bool,
        high: Option<&StatValue>,
        high_inclusive: bool,
    ) -> bool {
        if let (Some(lo), Some(part_max)) = (low, &self.max_value) {
            match part_max.partial_cmp_value(lo) {
                Some(Ordering::Less) => return false,
                Some(Ordering::Equal) if !low_inclusive => return false,
                _ => {}
            }
        }
        if let (Some(hi), Some(part_min)) = (high, &self.min_value) {
            match part_min.partial_cmp_value(hi) {
                Some(Ordering::Greater) => return false,
                Some(Ordering::Equal) if !high_inclusive => return false,
                _ => {}
            }
        }
        true
    }
}

/// Complete table metadata known to the planner.
#[derive(Clone, Debug, PartialEq)]
pub struct TableMeta {
    /// Schema name (default `"public"`).
    pub schema: String,
    /// Table name.
    pub name: String,
    /// Ordered table columns.
    pub columns: Vec<ColumnMeta>,
    /// Estimated total row count.
    pub row_count: f64,
    /// Detailed table and per-column statistics.
    pub stats: TableStats,
    /// Available indexes on this table.
    pub indexes: Vec<IndexMeta>,
    /// Optional table partitions or BRIN chunks.
    pub partitions: Vec<PartitionMeta>,
}

impl TableMeta {
    /// Creates a new [`TableMeta`] assigning sequential column ordinals.
    pub fn new(
        schema: impl Into<String>,
        name: impl Into<String>,
        mut columns: Vec<ColumnMeta>,
        row_count: f64,
    ) -> Self {
        for (idx, col) in columns.iter_mut().enumerate() {
            col.ordinal = idx;
        }
        Self {
            schema: schema.into(),
            name: name.into(),
            columns,
            row_count: row_count.max(0.0),
            stats: TableStats::new(row_count),
            indexes: Vec::new(),
            partitions: Vec::new(),
        }
    }

    /// Returns `schema.name`.
    pub fn qualified_name(&self) -> String {
        format!("{}.{}", self.schema, self.name)
    }

    /// Looks up a column definition by name (case-insensitive).
    pub fn column(&self, name: &str) -> Option<&ColumnMeta> {
        self.columns
            .iter()
            .find(|c| c.name.eq_ignore_ascii_case(name))
    }

    /// Looks up statistics for a column (case-insensitive).
    pub fn column_stats(&self, name: &str) -> Option<&ColumnStats> {
        self.stats.column_stats(name)
    }

    /// Attaches an index to this table.
    pub fn with_index(mut self, index: IndexMeta) -> Self {
        self.indexes.push(index);
        self
    }

    /// Attaches a partition or BRIN chunk to this table.
    pub fn with_partition(mut self, partition: PartitionMeta) -> Self {
        self.partitions.push(partition);
        self
    }

    /// Sets explicit table statistics (syncing `row_count`).
    pub fn with_stats(mut self, stats: TableStats) -> Self {
        self.row_count = stats.row_count;
        self.stats = stats;
        self
    }
}

/// View definition stored in the catalog for inline expansion during binding.
#[derive(Clone, Debug, PartialEq)]
pub struct ViewDef {
    /// Schema name (default `"public"`).
    pub schema: String,
    /// View name.
    pub name: String,
    /// Optional explicit output column names.
    pub columns: Vec<String>,
    /// Underlying SQL query AST.
    pub query: Query,
}

impl ViewDef {
    /// Creates a new [`ViewDef`].
    pub fn new(
        schema: impl Into<String>,
        name: impl Into<String>,
        columns: Vec<String>,
        query: Query,
    ) -> Self {
        Self {
            schema: schema.into(),
            name: name.into(),
            columns,
            query,
        }
    }
}

/// Read-only catalog interface consumed by the binder and optimizer.
pub trait Catalog {
    /// Looks up table metadata by optional schema and table name.
    fn get_table(&self, schema: Option<&str>, name: &str) -> Option<&TableMeta>;

    /// Looks up a view definition by optional schema and view name.
    fn get_view(&self, schema: Option<&str>, name: &str) -> Option<&ViewDef>;

    /// Checks a function name and argument types, returning the inferred result type
    /// when a valid overload exists.
    fn resolve_function(&self, name: &str, arg_types: &[ColumnType]) -> Option<ColumnType> {
        default_resolve_function(name, arg_types)
    }
}

/// Default built-in SQL function overload resolution table.
pub fn default_resolve_function(name: &str, arg_types: &[ColumnType]) -> Option<ColumnType> {
    let upper = name.to_ascii_uppercase();
    match upper.as_str() {
        "COUNT" if arg_types.len() <= 1 => Some(ColumnType::BigInt),
        "SUM" if arg_types.len() == 1 => {
            let t = &arg_types[0];
            if t.is_numeric() || matches!(t, ColumnType::Null | ColumnType::Unknown) {
                if matches!(t, ColumnType::Int | ColumnType::BigInt) {
                    Some(ColumnType::BigInt)
                } else {
                    Some(t.clone())
                }
            } else {
                None
            }
        }
        "AVG" if arg_types.len() == 1 => {
            let t = &arg_types[0];
            if t.is_numeric() || matches!(t, ColumnType::Null | ColumnType::Unknown) {
                Some(ColumnType::Numeric)
            } else {
                None
            }
        }
        "MIN" | "MAX" if arg_types.len() == 1 => Some(arg_types[0].clone()),
        "BOOL_AND" | "BOOL_OR" | "EVERY" if arg_types.len() == 1 => matches!(
            arg_types[0],
            ColumnType::Boolean | ColumnType::Null | ColumnType::Unknown
        )
        .then_some(ColumnType::Boolean),
        "LOWER" | "UPPER" | "TRIM" | "LTRIM" | "RTRIM" if arg_types.len() == 1 => {
            Some(ColumnType::Text)
        }
        "CONCAT" if !arg_types.is_empty() => Some(ColumnType::Text),
        "LENGTH" | "CHAR_LENGTH" | "OCTET_LENGTH" if arg_types.len() == 1 => Some(ColumnType::Int),
        "SUBSTRING" | "SUBSTR" if (2..=3).contains(&arg_types.len()) => Some(ColumnType::Text),
        "COALESCE" if !arg_types.is_empty() => {
            let mut acc = arg_types[0].clone();
            for t in &arg_types[1..] {
                acc = acc.common_type(t).unwrap_or(ColumnType::Unknown);
            }
            Some(acc)
        }
        "NULLIF" if arg_types.len() == 2 => Some(arg_types[0].clone()),
        "GREATEST" | "LEAST" if !arg_types.is_empty() => arg_types
            .iter()
            .find(|t| !matches!(t, ColumnType::Unknown))
            .cloned()
            .or_else(|| Some(arg_types[0].clone())),
        "ABS" if arg_types.len() == 1 && arg_types[0].is_numeric() => Some(arg_types[0].clone()),
        "CEIL" | "CEILING" | "FLOOR" | "ROUND" | "SQRT" if !arg_types.is_empty() => {
            Some(ColumnType::Float)
        }
        "NOW" | "CURRENT_TIMESTAMP" if arg_types.is_empty() => Some(ColumnType::Timestamp),
        "CURRENT_DATE" if arg_types.is_empty() => Some(ColumnType::Date),
        "SET_CONFIG" if arg_types.len() == 3 => Some(ColumnType::Text),
        "CURRENT_SETTING" if (1..=2).contains(&arg_types.len()) => Some(ColumnType::Text),
        "VERSION" | "CURRENT_DATABASE" | "CURRENT_SCHEMA" if arg_types.is_empty() => {
            Some(ColumnType::Text)
        }
        "PG_BACKEND_PID" if arg_types.is_empty() => Some(ColumnType::Int),
        "PG_TABLE_IS_VISIBLE" if arg_types.len() == 1 => Some(ColumnType::Boolean),
        "OBJ_DESCRIPTION" if (1..=2).contains(&arg_types.len()) => Some(ColumnType::Text),
        "COL_DESCRIPTION" if arg_types.len() == 2 => Some(ColumnType::Text),
        "PG_GET_EXPR" if (2..=3).contains(&arg_types.len()) => Some(ColumnType::Text),
        "PG_GET_CONSTRAINTDEF" | "PG_GET_INDEXDEF" if (1..=3).contains(&arg_types.len()) => {
            Some(ColumnType::Text)
        }
        "FORMAT_TYPE" if arg_types.len() == 2 => Some(ColumnType::Text),
        "ROW_NUMBER" | "RANK" | "DENSE_RANK" | "NTILE" => Some(ColumnType::BigInt),
        "LAG" | "LEAD" | "FIRST_VALUE" | "LAST_VALUE" if !arg_types.is_empty() => {
            Some(arg_types[0].clone())
        }
        "STRING_AGG" if arg_types.len() == 2 => Some(ColumnType::Text),
        "ARRAY_AGG" if arg_types.len() == 1 => {
            Some(ColumnType::Array(Box::new(arg_types[0].clone())))
        }
        "VECTOR_DIMS" if arg_types.len() == 1 => Some(ColumnType::Int),
        "L2_DISTANCE" | "COSINE_DISTANCE" if arg_types.len() == 2 => Some(ColumnType::Float),
        _ => None,
    }
}

/// Simple in-memory implementation of [`Catalog`] suitable for tests, embedding, and planning.
#[derive(Clone, Debug, Default)]
pub struct InMemoryCatalog {
    tables: HashMap<(String, String), TableMeta>,
    views: HashMap<(String, String), ViewDef>,
}

impl InMemoryCatalog {
    /// Creates an empty in-memory catalog.
    pub fn new() -> Self {
        Self::default()
    }

    fn key(schema: Option<&str>, name: &str) -> (String, String) {
        (
            schema.unwrap_or("public").to_ascii_lowercase(),
            name.to_ascii_lowercase(),
        )
    }

    /// Registers or replaces a table definition.
    pub fn register_table(&mut self, table: TableMeta) {
        let key = Self::key(Some(&table.schema), &table.name);
        self.tables.insert(key, table);
    }

    /// Removes a table definition by optional schema and table name.
    pub fn remove_table(&mut self, schema: Option<&str>, name: &str) -> Option<TableMeta> {
        let key = Self::key(schema, name);
        self.tables.remove(&key)
    }

    /// Registers or replaces a view definition.
    pub fn register_view(&mut self, view: ViewDef) {
        let key = Self::key(Some(&view.schema), &view.name);
        self.views.insert(key, view);
    }

    /// Registers an index on an existing table. Returns `true` if the table existed.
    pub fn register_index(&mut self, schema: Option<&str>, table: &str, index: IndexMeta) -> bool {
        let key = Self::key(schema, table);
        if let Some(meta) = self.tables.get_mut(&key) {
            meta.indexes.push(index);
            true
        } else {
            false
        }
    }

    /// Registers a partition or BRIN chunk on an existing table. Returns `true` if found.
    pub fn register_partition(
        &mut self,
        schema: Option<&str>,
        table: &str,
        partition: PartitionMeta,
    ) -> bool {
        let key = Self::key(schema, table);
        if let Some(meta) = self.tables.get_mut(&key) {
            meta.partitions.push(partition);
            true
        } else {
            false
        }
    }

    /// Replaces statistics on an existing table. Returns `true` if found.
    pub fn update_table_stats(
        &mut self,
        schema: Option<&str>,
        table: &str,
        stats: TableStats,
    ) -> bool {
        let key = Self::key(schema, table);
        if let Some(meta) = self.tables.get_mut(&key) {
            meta.row_count = stats.row_count;
            meta.stats = stats;
            true
        } else {
            false
        }
    }

    /// Returns the number of registered tables.
    pub fn table_count(&self) -> usize {
        self.tables.len()
    }

    /// Returns the number of registered views.
    pub fn view_count(&self) -> usize {
        self.views.len()
    }
}

impl Catalog for InMemoryCatalog {
    fn get_table(&self, schema: Option<&str>, name: &str) -> Option<&TableMeta> {
        let key = Self::key(schema, name);
        self.tables.get(&key)
    }

    fn get_view(&self, schema: Option<&str>, name: &str) -> Option<&ViewDef> {
        let key = Self::key(schema, name);
        self.views.get(&key)
    }
}
