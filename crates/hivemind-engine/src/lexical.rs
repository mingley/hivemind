//! Lexical retrieval: a code-aware tokenizer and an in-memory BM25 index.
//!
//! Coding memories are dominated by exact strings: error messages, identifiers,
//! versions, and paths. The tokenizer keeps each compound token whole
//! (`openssl-sys`, `ssl_ctx_new`, `0.9.103`) and also emits its parts
//! (`openssl`, `sys`, `ssl`, `ctx`) and camelCase pieces. Exact and partial
//! queries both match, and exact matches score higher because they hit more
//! tokens.
//!
//! Distinct token types are capped ([`LexicalIndex::max_terms`]). Once the
//! dictionary is full, rare new tokens are dropped so vocabulary growth from
//! code-like text cannot unbounded-grow RSS.

use smallvec::SmallVec;
use std::collections::HashMap;

/// Most identifier terms occur in one document; keep that posting inline.
pub type PostingList = SmallVec<[(u32, u32); 1]>;

/// BM25 term-frequency saturation.
pub const K1: f32 = 1.2;
/// BM25 document-length normalization.
pub const B: f32 = 0.75;
/// Default dictionary cap: high enough for small and medium stores; the 100k
/// synthetic bench peaked around 207k terms, so 250k leaves headroom without
/// letting adversarial code text grow RSS without bound.
pub const DEFAULT_MAX_TERMS: usize = 250_000;
const MAX_TOKEN_CHARS: usize = 64;
/// Prefer probing a long posting list when the scope selects very few docs.
/// Below this ratio, a sequential pass is more cache-friendly.
const POSTINGS_PER_PROBE: usize = 32;
/// Characters that join words into one identifier, path, or version.
const GLUE: &[char] = &['_', '-', '.', '/', ':', '@', '+', '#', '$', '\\'];
const STOPWORDS: &[&str] = &[
    "an", "and", "are", "as", "at", "be", "by", "for", "from", "has", "have", "in", "is", "it",
    "its", "of", "on", "or", "that", "the", "this", "to", "was", "were", "will", "with",
];

pub fn tokenize(text: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    for raw in text.split(|c: char| !(c.is_alphanumeric() || GLUE.contains(&c))) {
        let chunk = raw.trim_matches(|c: char| !c.is_alphanumeric());
        if chunk.is_empty() {
            continue;
        }
        push(&mut tokens, chunk);
        let parts: Vec<&str> = chunk
            .split(|c: char| !c.is_alphanumeric())
            .filter(|p| !p.is_empty())
            .collect();
        if parts.len() > 1 {
            for part in &parts {
                push(&mut tokens, part);
            }
        }
        for part in &parts {
            let pieces = split_camel(part);
            if pieces.len() > 1 {
                for piece in pieces {
                    push(&mut tokens, piece);
                }
            }
        }
    }
    tokens
}

fn push(tokens: &mut Vec<String>, token: &str) {
    let lower = token.to_lowercase();
    if lower.chars().count() < 2 || STOPWORDS.contains(&lower.as_str()) {
        return;
    }
    tokens.push(lower.chars().take(MAX_TOKEN_CHARS).collect());
}

/// Splits `fooBar` into `foo`, `Bar` and `SSLCtx` into `SSL`, `Ctx`. Digits stay
/// attached (`arm64`, `utf8`).
fn split_camel(word: &str) -> Vec<&str> {
    let chars: Vec<(usize, char)> = word.char_indices().collect();
    let mut cuts = vec![0];
    for i in 1..chars.len() {
        let prev = chars[i - 1].1;
        let cur = chars[i].1;
        let next_is_lower = chars.get(i + 1).is_some_and(|(_, c)| c.is_lowercase());
        let lower_to_upper = (prev.is_lowercase() || prev.is_ascii_digit()) && cur.is_uppercase();
        let acronym_end = prev.is_uppercase() && cur.is_uppercase() && next_is_lower;
        if lower_to_upper || acronym_end {
            cuts.push(chars[i].0);
        }
    }
    cuts.push(word.len());
    cuts.windows(2).map(|w| &word[w[0]..w[1]]).collect()
}

/// Postings per term, document lengths, and corpus statistics. Documents are
/// dense, increasing IDs added once and never edited, because claims are
/// immutable. Excluding inactive documents is the caller's job.
#[derive(Debug)]
pub struct LexicalIndex {
    dict: HashMap<Box<str>, u32>,
    /// Term ID to `(doc, term frequency)` pairs, in increasing doc order.
    postings: Vec<PostingList>,
    doc_len: Vec<u32>,
    total_len: u64,
    max_terms: usize,
    /// Times a new token was skipped because the dictionary was at capacity.
    dropped_new_terms: u64,
}

impl Default for LexicalIndex {
    fn default() -> Self {
        Self::with_max_terms(DEFAULT_MAX_TERMS)
    }
}

impl LexicalIndex {
    pub fn with_max_terms(max_terms: usize) -> Self {
        Self {
            dict: HashMap::new(),
            postings: Vec::new(),
            doc_len: Vec::new(),
            total_len: 0,
            max_terms: max_terms.max(1),
            dropped_new_terms: 0,
        }
    }

    pub fn max_terms(&self) -> usize {
        self.max_terms
    }

    pub fn dropped_new_terms(&self) -> u64 {
        self.dropped_new_terms
    }

    pub fn add(&mut self, doc: u32, text: &str) {
        debug_assert_eq!(
            doc as usize,
            self.doc_len.len(),
            "documents are dense and in order"
        );
        let mut tokens = tokenize(text);
        let len = tokens.len() as u32;
        // Sorting avoids a fresh hash table on every insert and makes token
        // admission deterministic when the dictionary cap is reached.
        tokens.sort_unstable();
        let mut at = 0;
        while at < tokens.len() {
            let term = &tokens[at];
            let mut end = at + 1;
            while end < tokens.len() && tokens[end] == *term {
                end += 1;
            }
            let tf = (end - at) as u32;
            at = end;
            let id = match self.dict.get(term.as_str()) {
                Some(&id) => id,
                None if self.dict.len() >= self.max_terms => {
                    self.dropped_new_terms += 1;
                    continue;
                }
                None => {
                    let id = self.postings.len() as u32;
                    self.dict.insert(term.clone().into_boxed_str(), id);
                    self.postings.push(PostingList::new());
                    id
                }
            };
            self.postings[id as usize].push((doc, tf));
        }
        self.doc_len.push(len);
        self.total_len += u64::from(len);
    }

    /// Remove a document from every posting list and zero its length.
    /// Document ids stay dense; the slot is left empty so later docs keep their ids.
    pub fn clear_doc(&mut self, doc: u32) {
        let Some(len) = self.doc_len.get_mut(doc as usize) else {
            return;
        };
        self.total_len = self.total_len.saturating_sub(u64::from(*len));
        *len = 0;
        for list in &mut self.postings {
            list.retain(|(d, _)| *d != doc);
        }
    }

    pub fn docs(&self) -> usize {
        self.doc_len.len()
    }

    pub fn terms(&self) -> usize {
        self.dict.len()
    }

    pub fn total_token_length(&self) -> u64 {
        self.total_len
    }

    pub fn doc_lengths(&self) -> &[u32] {
        &self.doc_len
    }

    pub fn posting_lists(&self) -> &[PostingList] {
        &self.postings
    }

    /// Dictionary entries in term-id order (`0..posting_lists().len()`).
    pub fn terms_ordered(&self) -> Vec<&str> {
        let n = self.postings.len();
        let mut out: Vec<Option<&str>> = vec![None; n];
        for (term, &id) in &self.dict {
            out[id as usize] = Some(term.as_ref());
        }
        out.into_iter()
            .map(|slot| slot.unwrap_or_default())
            .collect()
    }

    /// BM25 score of every document matching at least one query term, in
    /// increasing document order. Scores accumulate in a dense array, which is
    /// much faster than a hash map when common terms touch many documents.
    pub fn search(&self, query: &str) -> Vec<(u32, f32)> {
        self.search_where(query, |_| true)
    }

    /// Preserve global BM25 statistics while excluding irrelevant documents
    /// before scoring. The predicate is evaluated once per matching document.
    pub fn search_where(&self, query: &str, accept: impl FnMut(u32) -> bool) -> Vec<(u32, f32)> {
        self.search_in_docs(query, &[], accept)
    }

    /// Search only the given sorted, disjoint document lists. An empty slice
    /// searches all documents. BM25 still uses the full corpus statistics.
    pub(crate) fn search_in_docs(
        &self,
        query: &str,
        doc_lists: &[&[u32]],
        mut accept: impl FnMut(u32) -> bool,
    ) -> Vec<(u32, f32)> {
        let n = self.doc_len.len();
        if n == 0 {
            return Vec::new();
        }
        let avg_len = (self.total_len as f32 / n as f32).max(1.0);
        let mut terms = tokenize(query);
        terms.sort_unstable();
        terms.dedup();
        let postings: Vec<&PostingList> = terms
            .iter()
            .filter_map(|term| self.dict.get(term.as_str()))
            .map(|id| &self.postings[*id as usize])
            .collect();
        if postings.is_empty() {
            return Vec::new();
        }
        let selected = doc_lists.iter().map(|docs| docs.len()).sum::<usize>();
        // For one selective filter, store scores by position in its posting
        // list. A lookup for one file or package then uses space proportional
        // to that subject, even when a query term occurs across the corpus.
        let subset = match doc_lists {
            [docs] if selected <= n / POSTINGS_PER_PROBE => Some(*docs),
            _ => None,
        };
        // A rare query can touch fewer documents than the scope contains. In
        // that case look up membership only for hits instead of marking a
        // score slot for each member of the scope.
        let mark_scope = subset.is_none()
            && !doc_lists.is_empty()
            && postings.iter().map(|list| list.len()).sum::<usize>() >= selected;
        let check_scope = subset.is_none() && !doc_lists.is_empty() && !mark_scope;
        let mut scores = if mark_scope {
            let mut scores = vec![-1.0; n];
            for &doc in doc_lists.iter().flat_map(|docs| docs.iter()) {
                scores[doc as usize] = 0.0;
            }
            scores
        } else {
            vec![0.0; subset.map_or(n, <[u32]>::len)]
        };
        let mut touched = Vec::new();
        for list in postings {
            let df = list.len() as f32;
            let idf = (1.0 + (n as f32 - df + 0.5) / (df + 0.5)).ln();
            let mut score_posting = |&(doc, tf): &(u32, u32), position: Option<usize>| {
                let index = if let Some(docs) = subset {
                    let Some(index) = position.or_else(|| docs.binary_search(&doc).ok()) else {
                        return;
                    };
                    index as u32
                } else {
                    doc
                };
                let slot = &mut scores[index as usize];
                if *slot < 0.0 {
                    return;
                }
                if *slot == 0.0 {
                    let in_scope = !check_scope
                        || doc_lists
                            .iter()
                            .any(|docs| docs.binary_search(&doc).is_ok());
                    if !in_scope || !accept(doc) {
                        *slot = -1.0;
                        return;
                    }
                    touched.push(index);
                }
                let tf = tf as f32;
                let len = self.doc_len[doc as usize] as f32;
                let score = idf * tf * (K1 + 1.0) / (tf + K1 * (1.0 - B + B * len / avg_len));
                *slot += score;
            };
            if selected != 0 && selected <= list.len() / POSTINGS_PER_PROBE {
                for (i, &doc) in doc_lists.iter().flat_map(|docs| docs.iter()).enumerate() {
                    if let Ok(at) = list.binary_search_by_key(&doc, |&(doc, _)| doc) {
                        score_posting(&list[at], Some(i));
                    }
                }
            } else {
                list.iter().for_each(|posting| score_posting(posting, None));
            }
        }
        touched.sort_unstable();
        touched
            .into_iter()
            .map(|i| {
                (
                    subset.map_or(i, |docs| docs[i as usize]),
                    scores[i as usize],
                )
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filtered_search_preserves_scores_and_checks_each_doc_once() {
        let mut index = LexicalIndex::default();
        for i in 0..50 {
            index.add(i, &format!("shared common token code{i} shared"));
        }
        let expected: Vec<_> = index
            .search("shared common code12")
            .into_iter()
            .filter(|(doc, _)| doc % 3 == 0)
            .collect();
        let mut checked = std::collections::BTreeSet::new();
        let actual = index.search_where("shared common code12", |doc| {
            assert!(checked.insert(doc));
            doc % 3 == 0
        });
        assert_eq!(actual, expected);
        index.clear_doc(12);
        assert!(!index.search("code12").iter().any(|(doc, _)| *doc == 12));
    }

    #[test]
    fn scoped_search_preserves_global_scores_for_common_and_rare_terms() {
        let mut index = LexicalIndex::default();
        for i in 0..256 {
            index.add(i, &format!("common linker failure code{i}"));
        }
        let docs: &[&[u32]] = &[&[3, 81], &[25, 200]];
        let expected = index.search_where("linker code200", |doc| {
            doc != 25 && docs.iter().any(|list| list.contains(&doc))
        });
        let mut checked = std::collections::BTreeSet::new();
        let actual = index.search_in_docs("linker code200", docs, |doc| {
            assert!(docs.iter().any(|list| list.contains(&doc)));
            assert!(checked.insert(doc));
            doc != 25
        });
        assert_eq!(actual, expected);

        // A rare posting also takes the membership check path on its own.
        assert_eq!(
            index.search_in_docs("code200", docs, |_| true),
            index.search("code200"),
        );
        assert!(
            index
                .search_in_docs("code199", docs, |_| unreachable!())
                .is_empty()
        );

        let narrow: &[u32] = &[7, 91, 200];
        let mixed = "linker code200 code199";
        assert_eq!(
            index.search_in_docs(mixed, &[narrow], |doc| doc != 91),
            index.search_where(mixed, |doc| narrow.contains(&doc) && doc != 91)
        );
    }

    #[test]
    fn capped_dictionary_admission_is_replay_deterministic() {
        let mut first = LexicalIndex::with_max_terms(3);
        let mut second = LexicalIndex::with_max_terms(3);
        first.add(0, "zebra alpha omega beta");
        second.add(0, "zebra alpha omega beta");
        assert_eq!(first.terms_ordered(), second.terms_ordered());
        assert_eq!(
            first.search("zebra alpha omega beta"),
            second.search("zebra alpha omega beta")
        );
    }

    #[test]
    fn keeps_compounds_and_emits_parts() {
        let tokens = tokenize(r#"ld: symbol(s) not found for architecture arm64 (_SSL_CTX_new)"#);
        for expected in [
            "ld",
            "symbol",
            "not",
            "found",
            "architecture",
            "arm64",
            "ssl_ctx_new",
            "ssl",
            "ctx",
            "new",
        ] {
            assert!(
                tokens.contains(&expected.to_owned()),
                "missing {expected} in {tokens:?}"
            );
        }
        assert!(!tokens.contains(&"for".to_owned()));
        assert!(!tokens.contains(&"s".to_owned()));
    }

    #[test]
    fn splits_paths_versions_and_camel_case() {
        let tokens = tokenize("openssl-sys 0.9.103 src/main.rs parseHTTPResponse std::io::Error");
        for expected in [
            "openssl-sys",
            "openssl",
            "sys",
            "0.9.103",
            "103",
            "src/main.rs",
            "main",
            "rs",
            "parsehttpresponse",
            "parse",
            "http",
            "response",
            "std::io::error",
            "io",
            "error",
        ] {
            assert!(
                tokens.contains(&expected.to_owned()),
                "missing {expected} in {tokens:?}"
            );
        }
    }

    #[test]
    fn handles_unicode_and_empty_input() {
        assert!(tokenize("").is_empty());
        assert!(tokenize("  --  ").is_empty());
        let tokens = tokenize("Fehler: Datei nicht gefunden über café");
        assert!(tokens.contains(&"über".to_owned()));
        assert!(tokens.contains(&"café".to_owned()));
    }

    #[test]
    fn bm25_prefers_exact_rare_terms() {
        let mut index = LexicalIndex::default();
        index.add(0, "cargo build fails on linux with a linker error");
        index.add(1, "ld: symbol not found _SSL_CTX_new on macOS arm64");
        index.add(2, "cargo test is flaky when TZ is not UTC");
        let mut hits = index.search("_SSL_CTX_new not found");
        hits.sort_by(|a, b| b.1.total_cmp(&a.1));
        assert_eq!(hits[0].0, 1);
        assert!(index.search("kubernetes").is_empty());
    }

    #[test]
    fn caps_distinct_token_types_and_drops_rare_new_terms() {
        let mut index = LexicalIndex::with_max_terms(3);
        index.add(0, "alpha beta gamma");
        assert_eq!(index.terms(), 3);
        assert_eq!(index.dropped_new_terms(), 0);
        index.add(1, "alpha delta epsilon");
        assert_eq!(index.terms(), 3, "new tokens past the cap are not admitted");
        assert!(index.dropped_new_terms() >= 2);
        let hits = index.search("alpha");
        assert_eq!(hits.len(), 2, "known terms still post for later docs");
        assert!(
            index.search("delta").is_empty(),
            "dropped new tokens are not searchable"
        );
        assert!(index.search("gamma").iter().any(|(doc, _)| *doc == 0));
    }
}
