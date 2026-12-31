//! Table constraints, default expressions, schema versioning, transactional DDL,
//! and `ALTER TABLE` evolution over [`InMemoryCatalog`].

use std::collections::HashMap;
use std::fmt;

use scrudb_common::{DbError, ErrorKind, Result, SqlState};

use crate::catalog::{Catalog, ColumnMeta, InMemoryCatalog, TableMeta, ViewDef};
use crate::types::{TemporalValue, TypedValue, UuidValue};

/// Referential integrity action for foreign key `ON DELETE` clauses.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ForeignKeyAction {
    /// Delete referencing rows automatically.
    Cascade,
    /// Reject deletion if referencing rows exist.
    Restrict,
    /// Set referencing columns to `NULL`.
    SetNull,
    /// No action (defer check / reject if still referenced).
    NoAction,
}

impl ForeignKeyAction {
    /// Returns the uppercase SQL representation of this action.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Cascade => "CASCADE",
            Self::Restrict => "RESTRICT",
            Self::SetNull => "SET NULL",
            Self::NoAction => "NO ACTION",
        }
    }
}

impl fmt::Display for ForeignKeyAction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Logical kind of a table or column constraint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConstraintKind {
    /// `NOT NULL`.
    NotNull,
    /// `UNIQUE`.
    Unique,
    /// `PRIMARY KEY`.
    PrimaryKey,
    /// `CHECK (<expr>)`.
    Check {
        /// Raw SQL check predicate expression.
        expr: String,
    },
    /// `FOREIGN KEY (...) REFERENCES ref_table(ref_cols) ON DELETE <action>`.
    ForeignKey {
        /// Referenced table name (optionally schema-qualified as `schema.table`).
        ref_table: String,
        /// Referenced column names in key order.
        ref_cols: Vec<String>,
        /// Referential action executed when a referenced row is deleted.
        on_delete: ForeignKeyAction,
    },
}

/// Named constraint definition attached to a table in [`CatalogSnapshot`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConstraintDef {
    /// Constraint name (unique within the owning table).
    pub name: String,
    /// Columns covered by this constraint (empty for table-wide `CHECK` expressions).
    pub columns: Vec<String>,
    /// Kind and parameters of the constraint.
    pub kind: ConstraintKind,
}

impl ConstraintDef {
    /// Creates a new [`ConstraintDef`].
    pub fn new(name: impl Into<String>, columns: Vec<String>, kind: ConstraintKind) -> Self {
        Self {
            name: name.into(),
            columns,
            kind,
        }
    }

    /// Creates a `NOT NULL` constraint for a single column.
    pub fn not_null(name: impl Into<String>, column: impl Into<String>) -> Self {
        Self::new(name, vec![column.into()], ConstraintKind::NotNull)
    }

    /// Creates a `UNIQUE` constraint over one or more columns.
    pub fn unique(name: impl Into<String>, columns: Vec<String>) -> Self {
        Self::new(name, columns, ConstraintKind::Unique)
    }

    /// Creates a `PRIMARY KEY` constraint over one or more columns.
    pub fn primary_key(name: impl Into<String>, columns: Vec<String>) -> Self {
        Self::new(name, columns, ConstraintKind::PrimaryKey)
    }

    /// Creates a `CHECK` constraint from a SQL predicate string.
    pub fn check(name: impl Into<String>, columns: Vec<String>, expr: impl Into<String>) -> Self {
        Self::new(name, columns, ConstraintKind::Check { expr: expr.into() })
    }

    /// Creates a `FOREIGN KEY` constraint.
    pub fn foreign_key(
        name: impl Into<String>,
        columns: Vec<String>,
        ref_table: impl Into<String>,
        ref_cols: Vec<String>,
        on_delete: ForeignKeyAction,
    ) -> Self {
        Self::new(
            name,
            columns,
            ConstraintKind::ForeignKey {
                ref_table: ref_table.into(),
                ref_cols,
                on_delete,
            },
        )
    }
}

/// Column `DEFAULT` expression specification.
#[derive(Clone, Debug, PartialEq)]
pub enum DefaultExpr {
    /// Constant literal value.
    Literal(TypedValue),
    /// Current UTC timestamp (`NOW()` / `CURRENT_TIMESTAMP`).
    Now,
    /// Generated RFC 9562 UUIDv7 value.
    UuidV7,
    /// Monotonic integer identity generator (`GENERATED ... AS IDENTITY`).
    Identity {
        /// Initial sequence value.
        start: i64,
        /// Step increment per generated value.
        increment: i64,
        /// Next value to be yielded.
        current: i64,
    },
}

impl DefaultExpr {
    /// Creates an identity default starting at `start` with step `increment`.
    pub const fn identity(start: i64, increment: i64) -> Self {
        Self::Identity {
            start,
            increment,
            current: start,
        }
    }

    /// Evaluates this default expression deterministically using the supplied clock and seed.
    pub fn evaluate(&mut self, timestamp_ms: u64, seed: u64) -> TypedValue {
        match self {
            Self::Literal(val) => val.clone(),
            Self::Now => TypedValue::Temporal(TemporalValue::TimestampTz(
                (timestamp_ms as i64).saturating_mul(1_000),
            )),
            Self::UuidV7 => TypedValue::Uuid(UuidValue::new_v7_from_seed(timestamp_ms, seed, 0)),
            Self::Identity {
                increment, current, ..
            } => {
                let emitted = *current;
                *current = current.saturating_add(*increment);
                TypedValue::BigInt(emitted)
            }
        }
    }
}

/// Monotonically increasing schema version number for transactional DDL snapshots.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SchemaVersion(pub u64);

impl SchemaVersion {
    /// Initial schema version (`1`).
    pub const INITIAL: Self = Self(1);

    /// Returns the raw integer version.
    pub const fn as_u64(self) -> u64 {
        self.0
    }

    /// Returns the next sequential version.
    pub const fn next(self) -> Self {
        Self(self.0 + 1)
    }
}

impl Default for SchemaVersion {
    fn default() -> Self {
        Self::INITIAL
    }
}

impl fmt::Display for SchemaVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "v{}", self.0)
    }
}

/// Supported `ALTER TABLE` schema evolution operations.
#[derive(Clone, Debug, PartialEq)]
pub enum AlterTableOp {
    /// Adds a new column with optional default expression and constraints.
    AddColumn {
        /// New column metadata (ordinal is assigned automatically).
        column: ColumnMeta,
        /// Optional `DEFAULT` expression.
        default: Option<DefaultExpr>,
        /// Optional column constraints to register alongside the column.
        constraints: Vec<ConstraintDef>,
    },
    /// Drops an existing column (or no-ops when `if_exists` is `true`).
    DropColumn {
        /// Name of the column to remove.
        name: String,
        /// If `true`, silently ignore missing columns.
        if_exists: bool,
    },
    /// Renames a column and updates references inside constraints and indexes.
    RenameColumn {
        /// Existing column name.
        old_name: String,
        /// Replacement column name.
        new_name: String,
    },
    /// Renames the table within its schema.
    RenameTable {
        /// New table name.
        new_name: String,
    },
    /// Adds a validated constraint to the table.
    AddConstraint {
        /// Constraint definition to add.
        constraint: ConstraintDef,
    },
    /// Drops a named constraint (or no-ops when `if_exists` is `true`).
    DropConstraint {
        /// Name of the constraint to remove.
        name: String,
        /// If `true`, silently ignore missing constraints.
        if_exists: bool,
    },
}

/// Versioned catalog snapshot supporting transactional DDL and `ALTER TABLE` evolution.
#[derive(Clone, Debug)]
pub struct CatalogSnapshot {
    version: SchemaVersion,
    tx_base: Option<SchemaVersion>,
    catalog: InMemoryCatalog,
    constraints: HashMap<(String, String), Vec<ConstraintDef>>,
    defaults: HashMap<(String, String, String), DefaultExpr>,
    history: Vec<(SchemaVersion, String)>,
}

impl Default for CatalogSnapshot {
    fn default() -> Self {
        Self::new()
    }
}

impl CatalogSnapshot {
    /// Creates an empty snapshot at [`SchemaVersion::INITIAL`].
    pub fn new() -> Self {
        Self {
            version: SchemaVersion::INITIAL,
            tx_base: None,
            catalog: InMemoryCatalog::new(),
            constraints: HashMap::new(),
            defaults: HashMap::new(),
            history: Vec::new(),
        }
    }

    /// Wraps an existing [`InMemoryCatalog`] at [`SchemaVersion::INITIAL`].
    pub fn from_catalog(catalog: InMemoryCatalog) -> Self {
        Self {
            version: SchemaVersion::INITIAL,
            tx_base: None,
            catalog,
            constraints: HashMap::new(),
            defaults: HashMap::new(),
            history: Vec::new(),
        }
    }

    fn table_key(schema: Option<&str>, name: &str) -> (String, String) {
        (
            schema.unwrap_or("public").to_ascii_lowercase(),
            name.to_ascii_lowercase(),
        )
    }

    fn default_key(schema: Option<&str>, table: &str, col: &str) -> (String, String, String) {
        (
            schema.unwrap_or("public").to_ascii_lowercase(),
            table.to_ascii_lowercase(),
            col.to_ascii_lowercase(),
        )
    }

    fn parse_ref_table(default_schema: &str, ref_table: &str) -> (String, String) {
        match ref_table.split_once('.') {
            Some((s, t)) => (s.to_ascii_lowercase(), t.to_ascii_lowercase()),
            None => (
                default_schema.to_ascii_lowercase(),
                ref_table.to_ascii_lowercase(),
            ),
        }
    }

    /// Returns the current [`SchemaVersion`].
    pub const fn version(&self) -> SchemaVersion {
        self.version
    }

    /// Returns a read-only reference to the underlying [`InMemoryCatalog`].
    pub const fn catalog(&self) -> &InMemoryCatalog {
        &self.catalog
    }

    /// Returns all constraints registered on `(schema, table)`.
    pub fn table_constraints(&self, schema: Option<&str>, table: &str) -> &[ConstraintDef] {
        let key = Self::table_key(schema, table);
        self.constraints.get(&key).map(Vec::as_slice).unwrap_or(&[])
    }

    /// Looks up the [`DefaultExpr`] for a column, if defined.
    pub fn column_default(
        &self,
        schema: Option<&str>,
        table: &str,
        column: &str,
    ) -> Option<&DefaultExpr> {
        let key = Self::default_key(schema, table, column);
        self.defaults.get(&key)
    }

    /// Returns the audit history of committed DDL operations.
    pub fn history(&self) -> &[(SchemaVersion, String)] {
        &self.history
    }

    /// Starts a transactional DDL working copy branched from the current snapshot.
    pub fn begin_ddl(&self) -> Self {
        let mut staged = self.clone();
        staged.tx_base = Some(self.version);
        staged
    }

    /// Atomically commits a staged DDL snapshot created by [`Self::begin_ddl`].
    ///
    /// Fails with [`ErrorKind::SerializationFailure`] if this snapshot advanced since
    /// `begin_ddl` was called.
    pub fn commit_ddl(&mut self, mut staged: Self) -> Result<SchemaVersion> {
        let base = staged.tx_base.ok_or_else(|| {
            DbError::new(
                ErrorKind::InvalidInput,
                "snapshot was not started with begin_ddl",
            )
        })?;
        if base != self.version {
            return Err(DbError::new(
                ErrorKind::SerializationFailure,
                format!(
                    "DDL conflict: base version {base} does not match current version {}",
                    self.version
                ),
            ));
        }
        staged.tx_base = None;
        *self = staged;
        Ok(self.version)
    }

    fn bump_version(&mut self, summary: impl Into<String>) -> SchemaVersion {
        self.version = self.version.next();
        self.history.push((self.version, summary.into()));
        self.version
    }

    /// Registers a new table together with optional constraints and default expressions.
    pub fn register_table(
        &mut self,
        mut table: TableMeta,
        constraints: Vec<ConstraintDef>,
        defaults: Vec<(String, DefaultExpr)>,
    ) -> Result<SchemaVersion> {
        let key = Self::table_key(Some(&table.schema), &table.name);
        if self
            .catalog
            .get_table(Some(&table.schema), &table.name)
            .is_some()
        {
            return Err(DbError::new(
                ErrorKind::DuplicateTable,
                format!("table '{}' already exists", table.qualified_name()),
            ));
        }
        let schema_name = table.schema.clone();
        let table_name = table.name.clone();

        for (col_name, _) in &defaults {
            if let Some(col) = table
                .columns
                .iter_mut()
                .find(|c| c.name.eq_ignore_ascii_case(col_name))
            {
                col.has_default = true;
            } else {
                return Err(DbError::new(
                    ErrorKind::UndefinedColumn,
                    format!("column '{col_name}' does not exist in table '{table_name}'"),
                ));
            }
        }

        // Validate constraints against the table being registered (or existing tables for FKs).
        for c in &constraints {
            self.validate_constraint_against_table(&table, c, Some(&table))?;
            apply_constraint_flags(&mut table, c);
        }

        self.catalog.register_table(table);
        for (col_name, expr) in defaults {
            self.defaults.insert(
                Self::default_key(Some(&schema_name), &table_name, &col_name),
                expr,
            );
        }
        if !constraints.is_empty() {
            self.constraints.insert(key, constraints);
        }
        Ok(self.bump_version(format!("CREATE TABLE {schema_name}.{table_name}")))
    }

    fn validate_constraint_against_table(
        &self,
        table: &TableMeta,
        constraint: &ConstraintDef,
        self_table: Option<&TableMeta>,
    ) -> Result<()> {
        for col in &constraint.columns {
            if table.column(col).is_none() {
                return Err(DbError::new(
                    ErrorKind::UndefinedColumn,
                    format!(
                        "column '{col}' referenced by constraint '{}' does not exist in '{}'",
                        constraint.name,
                        table.qualified_name()
                    ),
                ));
            }
        }

        match &constraint.kind {
            ConstraintKind::PrimaryKey | ConstraintKind::Unique | ConstraintKind::NotNull => {
                if constraint.columns.is_empty() {
                    return Err(DbError::new(
                        ErrorKind::InvalidInput,
                        format!(
                            "constraint '{}' must specify at least one column",
                            constraint.name
                        ),
                    ));
                }
            }
            ConstraintKind::Check { expr } => {
                if expr.trim().is_empty() {
                    return Err(DbError::new(
                        ErrorKind::CheckViolation,
                        format!(
                            "check constraint '{}' has empty expression",
                            constraint.name
                        ),
                    )
                    .with_sql_state(SqlState::CHECK_VIOLATION));
                }
            }
            ConstraintKind::ForeignKey {
                ref_table,
                ref_cols,
                ..
            } => {
                if constraint.columns.len() != ref_cols.len() || ref_cols.is_empty() {
                    return Err(DbError::new(
                        ErrorKind::FkViolation,
                        format!(
                            "foreign key '{}' column count mismatch ({} vs {})",
                            constraint.name,
                            constraint.columns.len(),
                            ref_cols.len()
                        ),
                    ));
                }
                let (ref_schema, ref_name) = Self::parse_ref_table(&table.schema, ref_table);
                let target = if let Some(st) = self_table
                    && st.schema.eq_ignore_ascii_case(&ref_schema)
                    && st.name.eq_ignore_ascii_case(&ref_name)
                {
                    st
                } else {
                    self.catalog
                        .get_table(Some(&ref_schema), &ref_name)
                        .ok_or_else(|| {
                            DbError::new(
                                ErrorKind::UndefinedTable,
                                format!("referenced table '{ref_table}' does not exist"),
                            )
                        })?
                };
                for rcol in ref_cols {
                    if target.column(rcol).is_none() {
                        return Err(DbError::new(
                            ErrorKind::UndefinedColumn,
                            format!(
                                "referenced column '{rcol}' does not exist in table '{ref_table}'"
                            ),
                        ));
                    }
                }
            }
        }
        Ok(())
    }

    /// Applies an [`AlterTableOp`] to `table`, advancing [`SchemaVersion`] on success.
    pub fn apply_alter_table(
        &mut self,
        schema: Option<&str>,
        table: &str,
        op: AlterTableOp,
    ) -> Result<SchemaVersion> {
        let mut meta = self
            .catalog
            .get_table(schema, table)
            .cloned()
            .ok_or_else(|| {
                DbError::new(
                    ErrorKind::UndefinedTable,
                    format!("table '{table}' does not exist"),
                )
            })?;
        let schema_name = meta.schema.clone();
        let table_name = meta.name.clone();
        let key = Self::table_key(Some(&schema_name), &table_name);

        let summary = match op {
            AlterTableOp::AddColumn {
                mut column,
                default,
                constraints,
            } => {
                if meta.column(&column.name).is_some() {
                    return Err(DbError::new(
                        ErrorKind::InvalidInput,
                        format!(
                            "column '{}' already exists in table '{}'",
                            column.name,
                            meta.qualified_name()
                        ),
                    ));
                }
                column.ordinal = meta.columns.len();
                column.has_default = default.is_some();
                let added_name = column.name.clone();
                meta.columns.push(column);

                let existing = self.constraints.get(&key).cloned().unwrap_or_default();
                let mut updated_constraints = existing;
                for c in constraints {
                    if updated_constraints
                        .iter()
                        .any(|ec| ec.name.eq_ignore_ascii_case(&c.name))
                    {
                        return Err(DbError::new(
                            ErrorKind::InvalidInput,
                            format!("constraint '{}' already exists", c.name),
                        ));
                    }
                    self.validate_constraint_against_table(&meta, &c, Some(&meta))?;
                    apply_constraint_flags(&mut meta, &c);
                    updated_constraints.push(c);
                }

                self.catalog.register_table(meta);
                if let Some(def) = default {
                    self.defaults.insert(
                        Self::default_key(Some(&schema_name), &table_name, &added_name),
                        def,
                    );
                }
                if !updated_constraints.is_empty() {
                    self.constraints.insert(key, updated_constraints);
                }
                format!("ALTER TABLE {schema_name}.{table_name} ADD COLUMN {added_name}")
            }

            AlterTableOp::DropColumn { name, if_exists } => {
                let Some(idx) = meta
                    .columns
                    .iter()
                    .position(|c| c.name.eq_ignore_ascii_case(&name))
                else {
                    if if_exists {
                        return Ok(self.version);
                    }
                    return Err(DbError::new(
                        ErrorKind::UndefinedColumn,
                        format!(
                            "column '{name}' does not exist in table '{}'",
                            meta.qualified_name()
                        ),
                    ));
                };
                meta.columns.remove(idx);
                for (i, col) in meta.columns.iter_mut().enumerate() {
                    col.ordinal = i;
                }
                self.defaults
                    .remove(&Self::default_key(Some(&schema_name), &table_name, &name));
                if let Some(list) = self.constraints.get_mut(&key) {
                    list.retain(|c| !c.columns.iter().any(|cn| cn.eq_ignore_ascii_case(&name)));
                }
                self.catalog.register_table(meta);
                format!("ALTER TABLE {schema_name}.{table_name} DROP COLUMN {name}")
            }

            AlterTableOp::RenameColumn { old_name, new_name } => {
                let Some(idx) = meta
                    .columns
                    .iter()
                    .position(|c| c.name.eq_ignore_ascii_case(&old_name))
                else {
                    return Err(DbError::new(
                        ErrorKind::UndefinedColumn,
                        format!(
                            "column '{old_name}' does not exist in table '{}'",
                            meta.qualified_name()
                        ),
                    ));
                };
                if meta.column(&new_name).is_some() {
                    return Err(DbError::new(
                        ErrorKind::InvalidInput,
                        format!(
                            "column '{new_name}' already exists in table '{}'",
                            meta.qualified_name()
                        ),
                    ));
                }
                meta.columns[idx].name = new_name.clone();
                for index in &mut meta.indexes {
                    for col in &mut index.columns {
                        if col.eq_ignore_ascii_case(&old_name) {
                            *col = new_name.clone();
                        }
                    }
                    for col in &mut index.include_cols {
                        if col.eq_ignore_ascii_case(&old_name) {
                            *col = new_name.clone();
                        }
                    }
                }
                if let Some(list) = self.constraints.get_mut(&key) {
                    for c in list {
                        for col in &mut c.columns {
                            if col.eq_ignore_ascii_case(&old_name) {
                                *col = new_name.clone();
                            }
                        }
                    }
                }
                let old_def_key = Self::default_key(Some(&schema_name), &table_name, &old_name);
                if let Some(def) = self.defaults.remove(&old_def_key) {
                    self.defaults.insert(
                        Self::default_key(Some(&schema_name), &table_name, &new_name),
                        def,
                    );
                }
                self.catalog.register_table(meta);
                format!(
                    "ALTER TABLE {schema_name}.{table_name} RENAME COLUMN {old_name} TO {new_name}"
                )
            }

            AlterTableOp::RenameTable { new_name } => {
                if self
                    .catalog
                    .get_table(Some(&schema_name), &new_name)
                    .is_some()
                {
                    return Err(DbError::new(
                        ErrorKind::DuplicateTable,
                        format!("table '{schema_name}.{new_name}' already exists"),
                    ));
                }
                let new_key = Self::table_key(Some(&schema_name), &new_name);
                self.catalog.remove_table(Some(&schema_name), &table_name);
                meta.name = new_name.clone();
                for index in &mut meta.indexes {
                    index.table = new_name.clone();
                }
                self.catalog.register_table(meta);

                if let Some(list) = self.constraints.remove(&key) {
                    self.constraints.insert(new_key, list);
                }
                let moved_defaults: Vec<((String, String, String), DefaultExpr)> = self
                    .defaults
                    .iter()
                    .filter(|((s, t, _), _)| {
                        s.eq_ignore_ascii_case(&schema_name) && t.eq_ignore_ascii_case(&table_name)
                    })
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect();
                for (old_dk, expr) in moved_defaults {
                    self.defaults.remove(&old_dk);
                    self.defaults.insert(
                        Self::default_key(Some(&schema_name), &new_name, &old_dk.2),
                        expr,
                    );
                }
                format!("ALTER TABLE {schema_name}.{table_name} RENAME TO {new_name}")
            }

            AlterTableOp::AddConstraint { constraint } => {
                let existing = self.constraints.get(&key).cloned().unwrap_or_default();
                if existing
                    .iter()
                    .any(|c| c.name.eq_ignore_ascii_case(&constraint.name))
                {
                    return Err(DbError::new(
                        ErrorKind::InvalidInput,
                        format!(
                            "constraint '{}' already exists on table '{}'",
                            constraint.name,
                            meta.qualified_name()
                        ),
                    ));
                }
                self.validate_constraint_against_table(&meta, &constraint, Some(&meta))?;
                apply_constraint_flags(&mut meta, &constraint);
                let cname = constraint.name.clone();
                let mut updated = existing;
                updated.push(constraint);
                self.catalog.register_table(meta);
                self.constraints.insert(key, updated);
                format!("ALTER TABLE {schema_name}.{table_name} ADD CONSTRAINT {cname}")
            }

            AlterTableOp::DropConstraint { name, if_exists } => {
                let mut existing = self.constraints.get(&key).cloned().unwrap_or_default();
                let before = existing.len();
                existing.retain(|c| !c.name.eq_ignore_ascii_case(&name));
                if existing.len() == before {
                    if if_exists {
                        return Ok(self.version);
                    }
                    return Err(DbError::new(
                        ErrorKind::InvalidInput,
                        format!(
                            "constraint '{name}' does not exist on table '{}'",
                            meta.qualified_name()
                        ),
                    ));
                }
                recompute_constraint_flags(&mut meta, &existing);
                self.catalog.register_table(meta);
                self.constraints.insert(key, existing);
                format!("ALTER TABLE {schema_name}.{table_name} DROP CONSTRAINT {name}")
            }
        };

        Ok(self.bump_version(summary))
    }
}

fn apply_constraint_flags(table: &mut TableMeta, constraint: &ConstraintDef) {
    match &constraint.kind {
        ConstraintKind::NotNull => {
            for name in &constraint.columns {
                if let Some(col) = table
                    .columns
                    .iter_mut()
                    .find(|c| c.name.eq_ignore_ascii_case(name))
                {
                    col.nullable = false;
                }
            }
        }
        ConstraintKind::Unique => {
            if constraint.columns.len() == 1
                && let Some(col) = table
                    .columns
                    .iter_mut()
                    .find(|c| c.name.eq_ignore_ascii_case(&constraint.columns[0]))
            {
                col.unique = true;
            }
        }
        ConstraintKind::PrimaryKey => {
            for name in &constraint.columns {
                if let Some(col) = table
                    .columns
                    .iter_mut()
                    .find(|c| c.name.eq_ignore_ascii_case(name))
                {
                    col.primary_key = true;
                    col.nullable = false;
                    if constraint.columns.len() == 1 {
                        col.unique = true;
                    }
                }
            }
        }
        ConstraintKind::Check { .. } | ConstraintKind::ForeignKey { .. } => {}
    }
}

fn recompute_constraint_flags(table: &mut TableMeta, constraints: &[ConstraintDef]) {
    for col in &mut table.columns {
        col.primary_key = false;
        col.unique = false;
        col.nullable = true;
    }
    for c in constraints {
        apply_constraint_flags(table, c);
    }
}

impl Catalog for CatalogSnapshot {
    fn get_table(&self, schema: Option<&str>, name: &str) -> Option<&TableMeta> {
        self.catalog.get_table(schema, name)
    }

    fn get_view(&self, schema: Option<&str>, name: &str) -> Option<&ViewDef> {
        self.catalog.get_view(schema, name)
    }
}
