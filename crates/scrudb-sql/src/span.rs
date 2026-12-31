//! Source byte spans, line/column lookup, and friendly SQL syntax diagnostics.

use std::error::Error as StdError;
use std::fmt;

use scrudb_common::{DbError, ErrorKind};

/// A half-open byte range `[start, end)` within a SQL source string.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Span {
    /// Inclusive starting byte offset.
    pub start: usize,
    /// Exclusive ending byte offset.
    pub end: usize,
}

impl Span {
    /// Creates a new [`Span`] covering `[start, end)`.
    pub const fn new(start: usize, end: usize) -> Self {
        Self { start, end }
    }

    /// Creates a zero-width [`Span`] at `offset`.
    pub const fn empty(offset: usize) -> Self {
        Self {
            start: offset,
            end: offset,
        }
    }

    /// Returns the byte length of this span.
    pub const fn len(self) -> usize {
        self.end.saturating_sub(self.start)
    }

    /// Returns `true` if this span covers zero bytes.
    pub const fn is_empty(self) -> bool {
        self.end <= self.start
    }

    /// Returns the smallest span covering both `self` and `other`.
    pub const fn merge(self, other: Self) -> Self {
        let start = if self.start < other.start {
            self.start
        } else {
            other.start
        };
        let end = if self.end > other.end {
            self.end
        } else {
            other.end
        };
        Self { start, end }
    }

    /// Safely slices `source` for this span, returning an empty string if out of bounds.
    pub fn slice(self, source: &str) -> &str {
        let start = clamp_char_boundary(source, self.start);
        let end = clamp_char_boundary(source, self.end).max(start);
        &source[start..end]
    }
}

/// 1-based line and column coordinates within a source string.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct LineCol {
    /// 1-based line number.
    pub line: usize,
    /// 1-based column number measured in Unicode scalar values.
    pub column: usize,
}

/// Computes the 1-based [`LineCol`] corresponding to a byte `offset` in `source`.
///
/// Offsets past the end of `source` are clamped to the end, and offsets inside a
/// multi-byte UTF-8 sequence are snapped backward to the nearest char boundary.
pub fn line_col(source: &str, offset: usize) -> LineCol {
    let clamped = clamp_char_boundary(source, offset);
    let prefix = &source[..clamped];
    let mut line = 1usize;
    let mut last_newline = 0usize;
    for (idx, b) in prefix.bytes().enumerate() {
        if b == b'\n' {
            line += 1;
            last_newline = idx + 1;
        }
    }
    let column = prefix[last_newline..].chars().count() + 1;
    LineCol { line, column }
}

/// Clamps `offset` to `source.len()` and backs up to a valid UTF-8 char boundary.
fn clamp_char_boundary(source: &str, offset: usize) -> usize {
    let mut idx = offset.min(source.len());
    while idx > 0 && !source.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

/// Computes the Levenshtein edit distance between `a` and `b`.
pub fn edit_distance(a: &str, b: &str) -> usize {
    let a_chars: Vec<char> = a.chars().collect();
    let b_chars: Vec<char> = b.chars().collect();
    let m = a_chars.len();
    let n = b_chars.len();

    if m == 0 {
        return n;
    }
    if n == 0 {
        return m;
    }

    let mut prev: Vec<usize> = (0..=n).collect();
    let mut curr: Vec<usize> = vec![0; n + 1];

    for i in 1..=m {
        curr[0] = i;
        for j in 1..=n {
            let cost = usize::from(a_chars[i - 1] != b_chars[j - 1]);
            let delete = prev[j] + 1;
            let insert = curr[j - 1] + 1;
            let replace = prev[j - 1] + cost;
            curr[j] = delete.min(insert).min(replace);
        }
        std::mem::swap(&mut prev, &mut curr);
    }

    prev[n]
}

/// Suggests the closest keyword to `word` using case-insensitive edit distance.
///
/// Returns `None` if no keyword is sufficiently close (distance <= 1 for short words
/// of length <= 2, or distance <= 2 for longer words).
pub fn suggest_keyword<'a>(word: &str, keywords: &[&'a str]) -> Option<&'a str> {
    if word.is_empty() {
        return None;
    }
    let needle = word.to_ascii_uppercase();
    let max_dist = if needle.len() <= 2 { 1 } else { 2 };

    let mut best: Option<(&'a str, usize)> = None;
    for &kw in keywords {
        let dist = edit_distance(&needle, kw);
        if dist == 0 || dist > max_dist {
            continue;
        }
        match best {
            None => best = Some((kw, dist)),
            Some((_, best_dist)) if dist < best_dist => best = Some((kw, dist)),
            _ => {}
        }
    }
    best.map(|(kw, _)| kw)
}

/// A SQL lexing or parsing error with source location and diagnostic metadata.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SqlSyntaxError {
    /// Human-readable error message.
    pub message: String,
    /// Byte span in the input SQL where the error occurred.
    pub span: Span,
    /// Optional list of expected tokens or constructs.
    pub expected: Vec<String>,
    /// Optional `"did you mean?"` suggestion (e.g. closest keyword).
    pub suggestion: Option<String>,
    /// Optional copy of the SQL source for rich snippet formatting.
    pub source: Option<String>,
}

impl SqlSyntaxError {
    /// Creates a new syntax error at `span`.
    pub fn new(message: impl Into<String>, span: Span) -> Self {
        Self {
            message: message.into(),
            span,
            expected: Vec::new(),
            suggestion: None,
            source: None,
        }
    }

    /// Attaches a list of expected tokens or constructs.
    pub fn with_expected<I, S>(mut self, expected: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.expected = expected.into_iter().map(Into::into).collect();
        self
    }

    /// Attaches a `"did you mean?"` suggestion.
    pub fn with_suggestion(mut self, suggestion: impl Into<String>) -> Self {
        self.suggestion = Some(suggestion.into());
        self
    }

    /// Attaches the original SQL source string for `rustc`-style rendering.
    pub fn with_source(mut self, source: impl Into<String>) -> Self {
        self.source = Some(source.into());
        self
    }

    /// Renders a friendly `rustc`-style diagnostic snippet pointing at `self.span`.
    pub fn format_snippet(&self, source: &str) -> String {
        let lc = line_col(source, self.span.start);
        let lines: Vec<&str> = source.split('\n').collect();
        let line_idx = lc.line.saturating_sub(1);
        let raw_line = lines.get(line_idx).copied().unwrap_or("");
        let display_line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        let line_num = lc.line.to_string();
        let gutter = " ".repeat(line_num.len());

        let caret_offset = lc.column.saturating_sub(1);
        let line_start = source
            .split('\n')
            .take(line_idx)
            .map(|l| l.len() + 1)
            .sum::<usize>();
        let line_end = line_start + display_line.len();
        let clamped_start = self.span.start.max(line_start).min(line_end);
        let clamped_end = self.span.end.max(clamped_start).min(line_end);
        let caret_len = if clamped_end > clamped_start {
            source[clamp_char_boundary(source, clamped_start)
                ..clamp_char_boundary(source, clamped_end)]
                .chars()
                .count()
                .max(1)
        } else {
            1
        };

        let mut out = String::new();
        out.push_str(&format!("error: {}\n", self.message));
        out.push_str(&format!(" {}--> input:{}:{}\n", gutter, lc.line, lc.column));
        out.push_str(&format!(" {} |\n", gutter));
        out.push_str(&format!(" {} | {}\n", line_num, display_line));
        out.push_str(&format!(
            " {} | {}{}",
            gutter,
            " ".repeat(caret_offset),
            "^".repeat(caret_len)
        ));

        if !self.expected.is_empty() {
            out.push_str(&format!(" expected {}", self.expected.join(", ")));
        }
        out.push('\n');

        if let Some(suggestion) = &self.suggestion {
            out.push_str(&format!(
                " {} = help: did you mean `{}`?\n",
                gutter, suggestion
            ));
        }

        out
    }
}

impl fmt::Display for SqlSyntaxError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(source) = &self.source {
            f.write_str(&self.format_snippet(source))
        } else {
            write!(
                f,
                "{} (at bytes {}..{})",
                self.message, self.span.start, self.span.end
            )?;
            if !self.expected.is_empty() {
                write!(f, "; expected {}", self.expected.join(", "))?;
            }
            if let Some(suggestion) = &self.suggestion {
                write!(f, "; did you mean `{}`?", suggestion)?;
            }
            Ok(())
        }
    }
}

impl StdError for SqlSyntaxError {}

impl From<SqlSyntaxError> for DbError {
    fn from(err: SqlSyntaxError) -> Self {
        let msg = err.to_string();
        DbError::new(ErrorKind::Syntax, msg).with_source(err)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_col_ascii_and_utf8() {
        let src = "SELECT 'äöü'\nFROM t";
        assert_eq!(line_col(src, 0), LineCol { line: 1, column: 1 });
        assert_eq!(
            line_col(src, src.find("FROM").unwrap()),
            LineCol { line: 2, column: 1 }
        );
        // After 'ä' (2 bytes), column increments by 1 char.
        let quote = src.find('ä').unwrap();
        assert_eq!(
            line_col(src, quote + 2),
            LineCol {
                line: 1,
                column: 10
            }
        );
    }

    #[test]
    fn snippet_includes_caret_expected_and_suggestion() {
        let src = "SELCT * FROM users";
        let err = SqlSyntaxError::new("unexpected identifier `SELCT`", Span::new(0, 5))
            .with_expected(["SELECT", "INSERT", "UPDATE"])
            .with_suggestion("SELECT")
            .with_source(src);
        let rendered = err.to_string();
        assert!(rendered.contains("input:1:1"));
        assert!(rendered.contains("^^^^^"));
        assert!(rendered.contains("expected SELECT, INSERT, UPDATE"));
        assert!(rendered.contains("did you mean `SELECT`?"));
    }

    #[test]
    fn edit_distance_and_suggestion() {
        assert_eq!(edit_distance("SELECT", "SELCT"), 1);
        assert_eq!(
            suggest_keyword("whre", &["WHERE", "WHEN", "WITH"]),
            Some("WHERE")
        );
        assert_eq!(suggest_keyword("zzzzzzz", &["SELECT", "FROM"]), None);
    }
}
