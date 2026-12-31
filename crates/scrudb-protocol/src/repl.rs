//! Interactive REPL meta-command parser and table formatter.

use scrudb_common::{DbError, Result};

/// Supported psql-style REPL meta-commands.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum MetaCommand {
    /// List tables (`\dt`).
    ListTables,
    /// Describe a table schema (`\d <table>`).
    DescribeTable(String),
    /// List indexes (`\di`).
    ListIndexes,
    /// List databases (`\l`).
    ListDatabases,
    /// Toggle query execution timing (`\timing`).
    ToggleTiming,
    /// Exit the REPL (`\q`).
    Quit,
    /// Print help (`\?`).
    Help,
}

/// Border style used by [`format_table_with_style`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TableStyle {
    /// Unicode box-drawing borders (`┌─┬─┐`).
    Unicode,
    /// Plain ASCII borders (`+-+`).
    Ascii,
}

/// Parses a REPL input line into a [`MetaCommand`] if it begins with `\`.
///
/// Returns `None` for regular SQL statements.
pub fn parse_meta_command(input: &str) -> Option<Result<MetaCommand>> {
    let trimmed = input.trim();
    if !trimmed.starts_with('\\') {
        return None;
    }

    let mut parts = trimmed.split_whitespace();
    let cmd = parts.next()?;
    let result = match cmd {
        "\\dt" => Ok(MetaCommand::ListTables),
        "\\d" => match parts.next() {
            Some(table) => Ok(MetaCommand::DescribeTable(table.to_string())),
            None => Err(DbError::syntax("meta-command \\d requires a table name")),
        },
        "\\di" => Ok(MetaCommand::ListIndexes),
        "\\l" => Ok(MetaCommand::ListDatabases),
        "\\timing" => Ok(MetaCommand::ToggleTiming),
        "\\q" => Ok(MetaCommand::Quit),
        "\\?" => Ok(MetaCommand::Help),
        other => Err(DbError::syntax(format!("unknown meta-command: {other}"))),
    };
    Some(result)
}

/// Formats query results as a Unicode box-drawing table.
pub fn format_table(columns: &[&str], rows: &[Vec<String>]) -> String {
    format_table_with_style(columns, rows, TableStyle::Unicode)
}

/// Formats query results using the selected [`TableStyle`].
pub fn format_table_with_style(
    columns: &[&str],
    rows: &[Vec<String>],
    style: TableStyle,
) -> String {
    if columns.is_empty() {
        return String::from("(0 rows)\n");
    }

    let mut widths: Vec<usize> = columns.iter().map(|c| c.chars().count()).collect();
    for row in rows {
        for (i, w) in widths.iter_mut().enumerate() {
            if let Some(cell) = row.get(i) {
                *w = (*w).max(cell.chars().count());
            }
        }
    }

    let (tl, tr, bl, br, h, v, tm, bm, lm, rm, cross) = match style {
        TableStyle::Unicode => ('┌', '┐', '└', '┘', '─', '│', '┬', '┴', '├', '┤', '┼'),
        TableStyle::Ascii => ('+', '+', '+', '+', '-', '|', '+', '+', '+', '+', '+'),
    };

    let border = |out: &mut String, left: char, mid: char, right: char| {
        out.push(left);
        for (i, &w) in widths.iter().enumerate() {
            if i > 0 {
                out.push(mid);
            }
            for _ in 0..(w + 2) {
                out.push(h);
            }
        }
        out.push(right);
        out.push('\n');
    };

    let mut out = String::new();
    border(&mut out, tl, tm, tr);

    // Header row
    out.push(v);
    for (i, col) in columns.iter().enumerate() {
        let w = widths[i];
        let pad = w.saturating_sub(col.chars().count());
        out.push(' ');
        out.push_str(col);
        for _ in 0..pad {
            out.push(' ');
        }
        out.push(' ');
        out.push(v);
    }
    out.push('\n');

    border(&mut out, lm, cross, rm);

    // Data rows
    for row in rows {
        out.push(v);
        for (i, &w) in widths.iter().enumerate() {
            let cell = row.get(i).map(String::as_str).unwrap_or("");
            let pad = w.saturating_sub(cell.chars().count());
            out.push(' ');
            out.push_str(cell);
            for _ in 0..pad {
                out.push(' ');
            }
            out.push(' ');
            out.push(v);
        }
        out.push('\n');
    }

    border(&mut out, bl, bm, br);
    let label = if rows.len() == 1 { "row" } else { "rows" };
    out.push_str(&format!("({} {label})\n", rows.len()));
    out
}
