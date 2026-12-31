//! Generalized Inverted Index (GIN) for JSON documents and arrays.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::RwLock;

use scrudb_storage::RowId;

/// Lightweight JSON value model used by [`GinIndex`] without external dependencies.
#[derive(Clone, Debug, PartialEq)]
pub enum JsonValue {
    /// JSON `null`.
    Null,
    /// JSON boolean.
    Bool(bool),
    /// JSON number.
    Number(f64),
    /// JSON string.
    String(String),
    /// JSON array.
    Array(Vec<JsonValue>),
    /// JSON object with sorted keys.
    Object(BTreeMap<String, JsonValue>),
}

impl JsonValue {
    /// Constructs a [`JsonValue::Object`] from an iterator of `(key, value)` pairs.
    pub fn object<I, K>(entries: I) -> Self
    where
        I: IntoIterator<Item = (K, JsonValue)>,
        K: Into<String>,
    {
        let map = entries.into_iter().map(|(k, v)| (k.into(), v)).collect();
        Self::Object(map)
    }

    /// Constructs a [`JsonValue::Array`] from an iterator of values.
    pub fn array<I>(items: I) -> Self
    where
        I: IntoIterator<Item = JsonValue>,
    {
        Self::Array(items.into_iter().collect())
    }
}

struct GinInner {
    postings: HashMap<String, BTreeSet<RowId>>,
    doc_tokens: HashMap<RowId, Vec<String>>,
}

impl GinInner {
    fn new() -> Self {
        Self {
            postings: HashMap::new(),
            doc_tokens: HashMap::new(),
        }
    }

    fn remove_doc(&mut self, row_id: RowId) -> bool {
        let Some(tokens) = self.doc_tokens.remove(&row_id) else {
            return false;
        };
        for tok in tokens {
            if let Some(set) = self.postings.get_mut(&tok) {
                set.remove(&row_id);
                if set.is_empty() {
                    self.postings.remove(&tok);
                }
            }
        }
        true
    }

    fn insert_tokens(&mut self, row_id: RowId, tokens: Vec<String>) {
        self.remove_doc(row_id);
        let unique: BTreeSet<String> = tokens.into_iter().collect();
        for tok in &unique {
            self.postings.entry(tok.clone()).or_default().insert(row_id);
        }
        self.doc_tokens.insert(row_id, unique.into_iter().collect());
    }

    fn intersect(&self, tokens: &[String]) -> Vec<RowId> {
        if tokens.is_empty() {
            return self.doc_tokens.keys().copied().collect();
        }
        let mut lists: Vec<&BTreeSet<RowId>> = Vec::with_capacity(tokens.len());
        for tok in tokens {
            match self.postings.get(tok) {
                Some(set) => lists.push(set),
                None => return Vec::new(),
            }
        }
        lists.sort_by_key(|s| s.len());
        let first = lists[0];
        first
            .iter()
            .copied()
            .filter(|id| lists[1..].iter().all(|s| s.contains(id)))
            .collect()
    }

    fn union(&self, tokens: &[String]) -> Vec<RowId> {
        let mut out = BTreeSet::new();
        for tok in tokens {
            if let Some(set) = self.postings.get(tok) {
                out.extend(set.iter().copied());
            }
        }
        out.into_iter().collect()
    }
}

/// Thread-safe inverted index supporting JSON containment (`@>`), key existence
/// (`?`, `?|`, `?&`), and array containment/overlap (`@>`, `&&`) queries.
pub struct GinIndex {
    inner: RwLock<GinInner>,
}

impl Default for GinIndex {
    fn default() -> Self {
        Self::new()
    }
}

impl GinIndex {
    /// Creates an empty [`GinIndex`].
    pub fn new() -> Self {
        Self {
            inner: RwLock::new(GinInner::new()),
        }
    }

    /// Indexes a JSON document associated with `row_id`, replacing any prior entry.
    pub fn insert_json(&self, row_id: RowId, value: &JsonValue) {
        let mut tokens = Vec::new();
        extract_json_tokens("", value, &mut tokens);
        if let Ok(mut inner) = self.inner.write() {
            inner.insert_tokens(row_id, tokens);
        }
    }

    /// Indexes a string array associated with `row_id`, replacing any prior entry.
    pub fn insert_array(&self, row_id: RowId, elements: &[&str]) {
        let tokens: Vec<String> = elements.iter().map(|e| format!("arr:{e}")).collect();
        if let Ok(mut inner) = self.inner.write() {
            inner.insert_tokens(row_id, tokens);
        }
    }

    /// Indexes arbitrary pre-extracted tokens associated with `row_id`.
    pub fn insert_tokens(&self, row_id: RowId, tokens: Vec<String>) {
        if let Ok(mut inner) = self.inner.write() {
            inner.insert_tokens(row_id, tokens);
        }
    }

    /// Removes `row_id` and all of its postings from the index.
    pub fn delete(&self, row_id: RowId) -> bool {
        self.inner
            .write()
            .map(|mut inner| inner.remove_doc(row_id))
            .unwrap_or(false)
    }

    /// Returns all [`RowId`]s whose JSON document contains `needle` (`@>`).
    pub fn contains_json(&self, needle: &JsonValue) -> Vec<RowId> {
        let mut tokens = Vec::new();
        extract_json_tokens("", needle, &mut tokens);
        self.inner
            .read()
            .map(|inner| inner.intersect(&tokens))
            .unwrap_or_default()
    }

    /// Returns all [`RowId`]s containing the given JSON key (`?`).
    pub fn has_key(&self, key: &str) -> Vec<RowId> {
        let tok = format!("k:{key}");
        self.inner
            .read()
            .map(|inner| inner.intersect(&[tok]))
            .unwrap_or_default()
    }

    /// Returns all [`RowId`]s containing at least one of the given JSON keys (`?|`).
    pub fn has_any_keys(&self, keys: &[&str]) -> Vec<RowId> {
        let toks: Vec<String> = keys.iter().map(|k| format!("k:{k}")).collect();
        self.inner
            .read()
            .map(|inner| inner.union(&toks))
            .unwrap_or_default()
    }

    /// Returns all [`RowId`]s containing every given JSON key (`?&`).
    pub fn has_all_keys(&self, keys: &[&str]) -> Vec<RowId> {
        let toks: Vec<String> = keys.iter().map(|k| format!("k:{k}")).collect();
        self.inner
            .read()
            .map(|inner| inner.intersect(&toks))
            .unwrap_or_default()
    }

    /// Returns all [`RowId`]s whose indexed array contains all `elements` (`@>`).
    pub fn array_contains(&self, elements: &[&str]) -> Vec<RowId> {
        let toks: Vec<String> = elements.iter().map(|e| format!("arr:{e}")).collect();
        self.inner
            .read()
            .map(|inner| inner.intersect(&toks))
            .unwrap_or_default()
    }

    /// Returns all [`RowId`]s whose indexed array overlaps with `elements` (`&&`).
    pub fn array_overlaps(&self, elements: &[&str]) -> Vec<RowId> {
        let toks: Vec<String> = elements.iter().map(|e| format!("arr:{e}")).collect();
        self.inner
            .read()
            .map(|inner| inner.union(&toks))
            .unwrap_or_default()
    }

    /// Returns the number of indexed documents.
    pub fn len(&self) -> usize {
        self.inner.read().map(|i| i.doc_tokens.len()).unwrap_or(0)
    }

    /// Returns `true` if the index contains no documents.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

fn scalar_repr(value: &JsonValue) -> Option<String> {
    match value {
        JsonValue::Null => Some("null".to_string()),
        JsonValue::Bool(b) => Some(format!("b:{b}")),
        JsonValue::Number(n) => {
            let normalized = if *n == 0.0 { 0.0 } else { *n };
            Some(format!("n:{normalized}"))
        }
        JsonValue::String(s) => Some(format!("s:{s}")),
        JsonValue::Array(_) | JsonValue::Object(_) => None,
    }
}

fn extract_json_tokens(path: &str, value: &JsonValue, out: &mut Vec<String>) {
    match value {
        JsonValue::Object(map) => {
            for (k, v) in map {
                out.push(format!("k:{k}"));
                let child_path = if path.is_empty() {
                    k.clone()
                } else {
                    format!("{path}.{k}")
                };
                out.push(format!("p:{child_path}"));
                extract_json_tokens(&child_path, v, out);
            }
        }
        JsonValue::Array(items) => {
            for item in items {
                if let Some(s) = scalar_repr(item) {
                    if path.is_empty() {
                        out.push(format!("elem:{s}"));
                    } else {
                        out.push(format!("pe:{path}={s}"));
                    }
                } else {
                    extract_json_tokens(path, item, out);
                }
            }
        }
        other => {
            if let Some(s) = scalar_repr(other) {
                if path.is_empty() {
                    out.push(format!("v:{s}"));
                } else {
                    out.push(format!("kv:{path}={s}"));
                }
            }
        }
    }
}
