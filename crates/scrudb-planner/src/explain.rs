//! `EXPLAIN` formatters rendering [`LogicalPlan`] trees in `TEXT`, `TREE`, and `JSON` formats.

use std::fmt::Write as _;

use crate::logical::LogicalPlan;

/// Supported `EXPLAIN` output formats.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ExplainFormat {
    /// PostgreSQL-style indented text plan.
    #[default]
    Text,
    /// Unicode box-drawing tree plan.
    Tree,
    /// Structured JSON document (zero external dependencies).
    Json,
}

impl ExplainFormat {
    /// Parses a format name case-insensitively (`"text"`, `"tree"`, `"json"`).
    pub fn from_str_name(name: &str) -> Option<Self> {
        match name.to_ascii_lowercase().as_str() {
            "text" => Some(Self::Text),
            "tree" => Some(Self::Tree),
            "json" => Some(Self::Json),
            _ => None,
        }
    }
}

/// Renders `plan` in the requested [`ExplainFormat`].
pub fn explain_plan(plan: &LogicalPlan, format: ExplainFormat) -> String {
    match format {
        ExplainFormat::Text => {
            let mut out = String::new();
            render_text(plan, 0, &mut out);
            out
        }
        ExplainFormat::Tree => {
            let mut out = String::new();
            render_tree(plan, "", true, true, &mut out);
            out
        }
        ExplainFormat::Json => {
            let mut out = String::new();
            render_json(plan, 0, &mut out);
            out.push('\n');
            out
        }
    }
}

fn node_headline(plan: &LogicalPlan) -> String {
    match plan {
        LogicalPlan::Scan {
            table,
            alias,
            index_choice,
            ..
        } => {
            let target = match alias {
                Some(a) if a != table => format!("{table} {a}"),
                _ => table.clone(),
            };
            match index_choice {
                Some(ic) if ic.covering => {
                    format!(
                        "Index Only Scan ({}) using {} on {target}",
                        ic.kind, ic.index_name
                    )
                }
                Some(ic) => {
                    format!(
                        "Index Scan ({}) using {} on {target}",
                        ic.kind, ic.index_name
                    )
                }
                None => format!("Seq Scan on {target}"),
            }
        }
        LogicalPlan::Filter { .. } => "Filter".to_string(),
        LogicalPlan::Project { distinct, .. } => {
            if *distinct {
                "Project (DISTINCT)".to_string()
            } else {
                "Project".to_string()
            }
        }
        LogicalPlan::Join { join_type, .. } => format!("Hash Join ({join_type})"),
        LogicalPlan::Aggregate { group_by, .. } => {
            if group_by.is_empty() {
                "Aggregate".to_string()
            } else {
                "HashAggregate".to_string()
            }
        }
        LogicalPlan::Sort { limit, .. } => match limit {
            Some(k) => format!("Sort (Top-N: {k})"),
            None => "Sort".to_string(),
        },
        LogicalPlan::Limit { limit, offset, .. } => match (limit, offset) {
            (Some(l), 0) => format!("Limit ({l})"),
            (Some(l), off) => format!("Limit ({l} OFFSET {off})"),
            (None, off) => format!("Offset ({off})"),
        },
        LogicalPlan::Window { .. } => "WindowAgg".to_string(),
        LogicalPlan::SetOp { op, all, .. } => {
            if *all {
                format!("{} ALL", op.as_str())
            } else {
                op.as_str().to_string()
            }
        }
        LogicalPlan::Values { rows, .. } => format!("Values ({} rows)", rows.len()),
        LogicalPlan::Empty { reason, .. } => match reason {
            Some(r) => format!("Empty ({r})"),
            None => "Empty".to_string(),
        },
        LogicalPlan::Insert { table, .. } => format!("Insert on {table}"),
        LogicalPlan::Update { table, .. } => format!("Update on {table}"),
        LogicalPlan::Delete { table, .. } => format!("Delete on {table}"),
        LogicalPlan::Explain { analyze, .. } => {
            if *analyze {
                "Explain Analyze".to_string()
            } else {
                "Explain".to_string()
            }
        }
    }
}

fn node_details(plan: &LogicalPlan) -> Vec<String> {
    let mut details = Vec::new();
    match plan {
        LogicalPlan::Scan {
            filter,
            projected_columns,
            index_choice,
            pruned_partitions,
            total_partitions,
            ..
        } => {
            if let Some(cols) = projected_columns {
                details.push(format!("Columns: [{}]", cols.join(", ")));
            }
            if let Some(ic) = index_choice {
                if let Some(pred) = &ic.index_predicate {
                    details.push(format!("Index Cond: {}", pred.to_sql_like()));
                }
                if let Some(res) = &ic.residual_filter {
                    details.push(format!("Filter: {}", res.to_sql_like()));
                }
            } else if let Some(pred) = filter {
                details.push(format!("Filter: {}", pred.to_sql_like()));
            }
            if *total_partitions > 0 {
                details.push(format!(
                    "Partitions Pruned: {}/{total_partitions} [{}]",
                    pruned_partitions.len(),
                    pruned_partitions.join(", ")
                ));
            }
        }
        LogicalPlan::Filter { predicate, .. } => {
            details.push(format!("Predicate: {}", predicate.to_sql_like()));
        }
        LogicalPlan::Project { exprs, .. } => {
            let names: Vec<String> = exprs.iter().map(|(_, c)| c.name.clone()).collect();
            details.push(format!("Output: {}", names.join(", ")));
        }
        LogicalPlan::Join { on: Some(pred), .. } => {
            details.push(format!("On: {}", pred.to_sql_like()));
        }
        LogicalPlan::Sort { order_by, .. } => {
            let keys: Vec<String> = order_by
                .iter()
                .map(|k| {
                    format!(
                        "{} {}",
                        k.expr.to_sql_like(),
                        if k.asc { "ASC" } else { "DESC" }
                    )
                })
                .collect();
            details.push(format!("Keys: {}", keys.join(", ")));
        }
        LogicalPlan::Aggregate {
            group_by,
            aggregates,
            ..
        } => {
            if !group_by.is_empty() {
                let g: Vec<String> = group_by.iter().map(|e| e.to_sql_like()).collect();
                details.push(format!("Group Key: {}", g.join(", ")));
            }
            if !aggregates.is_empty() {
                let a: Vec<String> = aggregates.iter().map(|(e, _)| e.to_sql_like()).collect();
                details.push(format!("Aggregates: {}", a.join(", ")));
            }
        }
        _ => {}
    }
    details
}

fn render_text(plan: &LogicalPlan, indent: usize, out: &mut String) {
    let pad = "  ".repeat(indent);
    let prefix = if indent == 0 { "" } else { "->  " };
    let _ = writeln!(
        out,
        "{pad}{prefix}{}  (cost=0.00..{:.2} rows={:.0})",
        node_headline(plan),
        plan.cost(),
        plan.estimated_rows()
    );
    let detail_pad = "  ".repeat(indent + usize::from(indent > 0));
    for detail in node_details(plan) {
        let _ = writeln!(out, "{detail_pad}    {detail}");
    }
    for child in plan.children() {
        render_text(child, indent + 1, out);
    }
}

fn render_tree(plan: &LogicalPlan, prefix: &str, is_last: bool, is_root: bool, out: &mut String) {
    let branch = if is_root {
        ""
    } else if is_last {
        "└── "
    } else {
        "├── "
    };
    let _ = writeln!(
        out,
        "{prefix}{branch}{} [cost={:.2}, rows={:.0}]",
        node_headline(plan),
        plan.cost(),
        plan.estimated_rows()
    );
    let child_prefix = if is_root {
        String::new()
    } else if is_last {
        format!("{prefix}    ")
    } else {
        format!("{prefix}│   ")
    };
    for detail in node_details(plan) {
        let _ = writeln!(out, "{child_prefix}  {detail}");
    }
    let children = plan.children();
    let count = children.len();
    for (idx, child) in children.into_iter().enumerate() {
        render_tree(child, &child_prefix, idx + 1 == count, false, out);
    }
}

fn render_json(plan: &LogicalPlan, indent: usize, out: &mut String) {
    let pad = "  ".repeat(indent);
    let inner = "  ".repeat(indent + 1);
    let _ = writeln!(out, "{pad}{{");
    let _ = writeln!(
        out,
        "{inner}\"node\": \"{}\",",
        escape_json(&node_headline(plan))
    );
    let _ = writeln!(
        out,
        "{inner}\"estimated_rows\": {:.2},",
        plan.estimated_rows()
    );
    let _ = writeln!(out, "{inner}\"cost\": {:.2},", plan.cost());

    if let LogicalPlan::Scan {
        schema,
        table,
        alias,
        filter,
        index_choice,
        pruned_partitions,
        total_partitions,
        ..
    } = plan
    {
        let _ = writeln!(out, "{inner}\"schema\": \"{}\",", escape_json(schema));
        let _ = writeln!(out, "{inner}\"table\": \"{}\",", escape_json(table));
        if let Some(a) = alias {
            let _ = writeln!(out, "{inner}\"alias\": \"{}\",", escape_json(a));
        }
        if let Some(ic) = index_choice {
            let _ = writeln!(
                out,
                "{inner}\"index\": \"{}\",",
                escape_json(&ic.index_name)
            );
            let _ = writeln!(out, "{inner}\"index_kind\": \"{}\",", ic.kind);
            let _ = writeln!(out, "{inner}\"covering\": {},", ic.covering);
        }
        if let Some(pred) = filter {
            let _ = writeln!(
                out,
                "{inner}\"filter\": \"{}\",",
                escape_json(&pred.to_sql_like())
            );
        }
        if *total_partitions > 0 {
            let pruned_json: Vec<String> = pruned_partitions
                .iter()
                .map(|p| format!("\"{}\"", escape_json(p)))
                .collect();
            let _ = writeln!(
                out,
                "{inner}\"pruned_partitions\": [{}],",
                pruned_json.join(", ")
            );
            let _ = writeln!(out, "{inner}\"total_partitions\": {total_partitions},");
        }
    }

    let children = plan.children();
    if children.is_empty() {
        let _ = writeln!(out, "{inner}\"children\": []");
    } else {
        let _ = writeln!(out, "{inner}\"children\": [");
        for (idx, child) in children.iter().enumerate() {
            render_json(child, indent + 2, out);
            if idx + 1 < children.len() {
                let _ = writeln!(out, ",");
            } else {
                out.push('\n');
            }
        }
        let _ = writeln!(out, "{inner}]");
    }
    let _ = write!(out, "{pad}}}");
}

fn escape_json(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out
}
