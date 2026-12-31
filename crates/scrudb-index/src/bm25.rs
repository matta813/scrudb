//! BM25 full-text search index with Unicode tokenization and stopword filtering.

use std::collections::{HashMap, HashSet};
use std::sync::RwLock;

use scrudb_storage::RowId;

/// Default English stopwords filtered out during tokenization.
const DEFAULT_STOPWORDS: &[&str] = &[
    "a", "an", "and", "are", "as", "at", "be", "but", "by", "for", "if", "in", "into", "is", "it",
    "no", "not", "of", "on", "or", "such", "that", "the", "their", "then", "there", "these",
    "they", "this", "to", "was", "will", "with",
];

/// Tuning parameters for Okapi BM25 scoring.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Bm25Params {
    /// Term-frequency saturation parameter (typically `1.2`–`2.0`).
    pub k1: f64,
    /// Document-length normalization parameter in `[0.0, 1.0]` (typically `0.75`).
    pub b: f64,
}

impl Default for Bm25Params {
    fn default() -> Self {
        Self { k1: 1.2, b: 0.75 }
    }
}

struct Bm25Inner {
    /// Inverted posting list: `term -> (row_id -> term_frequency)`.
    postings: HashMap<String, HashMap<RowId, u32>>,
    /// Per-document token counts (after stopword removal).
    doc_lengths: HashMap<RowId, usize>,
    /// Per-document unique terms for clean deletion/re-indexing.
    doc_terms: HashMap<RowId, Vec<String>>,
    /// Sum of all document lengths.
    total_tokens: usize,
}

impl Bm25Inner {
    fn new() -> Self {
        Self {
            postings: HashMap::new(),
            doc_lengths: HashMap::new(),
            doc_terms: HashMap::new(),
            total_tokens: 0,
        }
    }

    fn remove_doc(&mut self, row_id: RowId) -> bool {
        let Some(terms) = self.doc_terms.remove(&row_id) else {
            return false;
        };
        if let Some(len) = self.doc_lengths.remove(&row_id) {
            self.total_tokens = self.total_tokens.saturating_sub(len);
        }
        for term in terms {
            if let Some(docs) = self.postings.get_mut(&term) {
                docs.remove(&row_id);
                if docs.is_empty() {
                    self.postings.remove(&term);
                }
            }
        }
        true
    }

    fn index_tokens(&mut self, row_id: RowId, tokens: Vec<String>) {
        self.remove_doc(row_id);
        let doc_len = tokens.len();
        let mut counts: HashMap<String, u32> = HashMap::new();
        for tok in tokens {
            *counts.entry(tok).or_insert(0) += 1;
        }
        let mut unique_terms = Vec::with_capacity(counts.len());
        for (term, tf) in counts {
            unique_terms.push(term.clone());
            self.postings.entry(term).or_default().insert(row_id, tf);
        }
        self.doc_lengths.insert(row_id, doc_len);
        self.doc_terms.insert(row_id, unique_terms);
        self.total_tokens += doc_len;
    }

    fn avg_doc_len(&self) -> f64 {
        if self.doc_lengths.is_empty() {
            0.0
        } else {
            self.total_tokens as f64 / self.doc_lengths.len() as f64
        }
    }

    fn search(&self, query_tokens: &[String], k: usize, params: Bm25Params) -> Vec<(RowId, f64)> {
        if k == 0 || query_tokens.is_empty() || self.doc_lengths.is_empty() {
            return Vec::new();
        }
        let n = self.doc_lengths.len() as f64;
        let avgdl = self.avg_doc_len().max(1e-9);
        let mut scores: HashMap<RowId, f64> = HashMap::new();

        // Deduplicate query terms so each term contributes once per document.
        let mut seen = HashSet::with_capacity(query_tokens.len());
        for term in query_tokens {
            if !seen.insert(term.as_str()) {
                continue;
            }
            let Some(docs) = self.postings.get(term) else {
                continue;
            };
            let df = docs.len() as f64;
            let idf = (((n - df + 0.5) / (df + 0.5)) + 1.0).ln();

            for (&row_id, &tf_u32) in docs {
                let tf = f64::from(tf_u32);
                let dl = *self.doc_lengths.get(&row_id).unwrap_or(&0) as f64;
                let denom = tf + params.k1 * (1.0 - params.b + params.b * (dl / avgdl));
                let contribution = idf * (tf * (params.k1 + 1.0)) / denom;
                *scores.entry(row_id).or_insert(0.0) += contribution;
            }
        }

        let mut ranked: Vec<(RowId, f64)> = scores.into_iter().collect();
        ranked.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        ranked.truncate(k);
        ranked
    }
}

/// Thread-safe Okapi BM25 full-text search index.
pub struct Bm25Index {
    params: Bm25Params,
    stopwords: HashSet<String>,
    inner: RwLock<Bm25Inner>,
}

impl Default for Bm25Index {
    fn default() -> Self {
        Self::new()
    }
}

impl Bm25Index {
    /// Creates a new [`Bm25Index`] with default parameters and English stopwords.
    pub fn new() -> Self {
        Self::with_params(Bm25Params::default())
    }

    /// Creates a new [`Bm25Index`] with custom BM25 parameters and default stopwords.
    pub fn with_params(params: Bm25Params) -> Self {
        let stopwords = DEFAULT_STOPWORDS.iter().map(|s| (*s).to_string()).collect();
        Self::with_stopwords(params, stopwords)
    }

    /// Creates a new [`Bm25Index`] with custom BM25 parameters and stopwords.
    pub fn with_stopwords(params: Bm25Params, stopwords: HashSet<String>) -> Self {
        Self {
            params,
            stopwords,
            inner: RwLock::new(Bm25Inner::new()),
        }
    }

    /// Tokenizes `text` into lowercased Unicode alphanumeric terms excluding stopwords.
    pub fn tokenize(&self, text: &str) -> Vec<String> {
        let mut tokens = Vec::new();
        let mut current = String::new();
        for ch in text.chars() {
            if ch.is_alphanumeric() {
                for lower in ch.to_lowercase() {
                    current.push(lower);
                }
            } else if !current.is_empty() {
                if !self.stopwords.contains(&current) {
                    tokens.push(std::mem::take(&mut current));
                } else {
                    current.clear();
                }
            }
        }
        if !current.is_empty() && !self.stopwords.contains(&current) {
            tokens.push(current);
        }
        tokens
    }

    /// Indexes a document for `row_id`, replacing any previously indexed text.
    pub fn index_document(&self, row_id: RowId, text: &str) {
        let tokens = self.tokenize(text);
        if let Ok(mut inner) = self.inner.write() {
            inner.index_tokens(row_id, tokens);
        }
    }

    /// Removes `row_id` from the index.
    pub fn remove_document(&self, row_id: RowId) -> bool {
        self.inner
            .write()
            .map(|mut inner| inner.remove_doc(row_id))
            .unwrap_or(false)
    }

    /// Returns the top-`k` documents matching `query` ordered by descending BM25 score.
    pub fn search(&self, query: &str, k: usize) -> Vec<(RowId, f64)> {
        let tokens = self.tokenize(query);
        self.inner
            .read()
            .map(|inner| inner.search(&tokens, k, self.params))
            .unwrap_or_default()
    }

    /// Returns the number of indexed documents.
    pub fn doc_count(&self) -> usize {
        self.inner.read().map(|i| i.doc_lengths.len()).unwrap_or(0)
    }

    /// Returns `true` if no documents are indexed.
    pub fn is_empty(&self) -> bool {
        self.doc_count() == 0
    }

    /// Returns the average indexed document length in tokens.
    pub fn avg_doc_len(&self) -> f64 {
        self.inner.read().map(|i| i.avg_doc_len()).unwrap_or(0.0)
    }

    /// Returns the configured [`Bm25Params`].
    pub fn params(&self) -> Bm25Params {
        self.params
    }
}
