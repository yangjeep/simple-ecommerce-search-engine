//! Text search for the serving stack, on an embedded Tantivy index.
//!
//! Matching and ranking are Tantivy's (BM25); this crate owns the analysis
//! (`analysis`), the shape of a query, and a vocabulary-based spelling
//! suggestion. The index is a directory of Tantivy's own files, opened
//! memory-mapped. Documents carry the dense doc number of the columnar
//! index in a fast field, so both indexes speak of the same products.

pub mod analysis;
mod html;
mod porter;

use std::collections::HashMap;
use std::path::Path;

use roaring::RoaringBitmap;
use serving_index::{deadline, Error};
use tantivy::query::{BooleanQuery, EnableScoring, Query, TermQuery};
use tantivy::schema::{Field, IndexRecordOption, Schema, TextFieldIndexing, TextOptions, FAST};
use tantivy::tokenizer::{PreTokenizedString, Token};
use tantivy::{DocSet, TantivyDocument, Term, TERMINATED};

pub use html::strip_html;

const DOC: &str = "doc";
/// Every word of every searched field, unstemmed: the spelling vocabulary.
const SPELL: &str = "spell";

fn failed(e: impl std::fmt::Display) -> Error {
    Error::Corrupt(format!("lexical index: {e}"))
}

fn pre_tokenized(terms: Vec<String>) -> PreTokenizedString {
    PreTokenizedString {
        text: String::new(),
        tokens: terms
            .into_iter()
            .enumerate()
            .map(|(position, text)| Token {
                offset_from: 0,
                offset_to: 0,
                position,
                text,
                position_length: 1,
            })
            .collect(),
    }
}

/// Writes the lexical index of one catalogue into a new directory.
pub struct LexicalBuilder {
    writer: tantivy::IndexWriter,
    doc: Field,
    spell: Field,
    fields: Vec<Field>,
}

impl LexicalBuilder {
    /// `fields` are the searched fields; `dir` must exist and be empty.
    pub fn create(dir: &Path, fields: &[&str]) -> Result<Self, Error> {
        let mut sb = Schema::builder();
        let doc = sb.add_u64_field(DOC, FAST);
        let with_freqs = TextOptions::default().set_indexing_options(
            TextFieldIndexing::default().set_index_option(IndexRecordOption::WithFreqs),
        );
        let basic = TextOptions::default().set_indexing_options(
            TextFieldIndexing::default()
                .set_index_option(IndexRecordOption::Basic)
                .set_fieldnorms(false),
        );
        let spell = sb.add_text_field(SPELL, basic);
        let fields = fields
            .iter()
            .map(|name| sb.add_text_field(&format!("t_{name}"), with_freqs.clone()))
            .collect();
        let index = tantivy::Index::create_in_dir(dir, sb.build()).map_err(failed)?;
        let writer: tantivy::IndexWriter =
            index.writer_with_num_threads(1, 64 << 20).map_err(failed)?;
        // no background merge may still rewrite files when the directory is
        // checksummed and published
        writer.set_merge_policy(Box::new(tantivy::merge_policy::NoMergePolicy));
        Ok(LexicalBuilder {
            writer,
            doc,
            spell,
            fields,
        })
    }

    /// Add product `doc` with its `(field number, text)` pairs.
    pub fn add(&mut self, doc: u32, texts: &[(usize, &str)]) -> Result<(), Error> {
        let mut d = TantivyDocument::default();
        d.add_u64(self.doc, u64::from(doc));
        let mut vocabulary: Vec<String> = Vec::new();
        for (field, text) in texts {
            let terms = analysis::terms(text);
            if !terms.is_empty() {
                d.add_pre_tokenized_text(self.fields[*field], pre_tokenized(terms));
            }
            vocabulary.extend(analysis::words(text));
        }
        vocabulary.sort_unstable();
        vocabulary.dedup();
        if !vocabulary.is_empty() {
            d.add_pre_tokenized_text(self.spell, pre_tokenized(vocabulary));
        }
        self.writer.add_document(d).map_err(failed)?;
        Ok(())
    }

    pub fn finish(mut self) -> Result<(), Error> {
        self.writer.commit().map_err(failed)?;
        self.writer.wait_merging_threads().map_err(failed)
    }
}

/// A text query: every group must match, and a group matches when any of
/// its alternatives does. An alternative is a text whose terms must all
/// occur, each in any searched field. A plain query is one group per word
/// with the word as its only alternative; synonyms add alternatives.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TextQuery {
    pub groups: Vec<Vec<String>>,
}

impl TextQuery {
    /// One group per word of `text`.
    pub fn words(text: &str) -> Self {
        TextQuery {
            groups: analysis::words(text).into_iter().map(|w| vec![w]).collect(),
        }
    }
}

pub struct Lexical {
    searcher: tantivy::Searcher,
    fields: Vec<Field>,
    spell: Field,
    n_docs: u32,
}

impl Lexical {
    /// Open the index in `dir`, which must hold `n_docs` documents with the
    /// searched `fields`.
    pub fn open(dir: &Path, fields: &[&str], n_docs: u32) -> Result<Self, Error> {
        let index = tantivy::Index::open_in_dir(dir).map_err(failed)?;
        let schema = index.schema();
        let get = |name: &str| schema.get_field(name).map_err(failed);
        let spell = get(SPELL)?;
        let fields: Vec<Field> = fields
            .iter()
            .map(|name| get(&format!("t_{name}")))
            .collect::<Result<_, _>>()?;
        // the files never change: no watcher thread per tenant
        let reader: tantivy::IndexReader = index
            .reader_builder()
            .reload_policy(tantivy::ReloadPolicy::Manual)
            .try_into()
            .map_err(failed)?;
        let searcher = reader.searcher();
        let total: u64 = searcher
            .segment_readers()
            .iter()
            .map(|s| u64::from(s.max_doc()))
            .sum();
        if total != u64::from(n_docs) {
            return Err(failed(format!("{total} documents, {n_docs} expected")));
        }
        for segment in searcher.segment_readers() {
            segment.fast_fields().u64(DOC).map_err(failed)?;
        }
        Ok(Lexical {
            searcher,
            fields,
            spell,
            n_docs,
        })
    }

    /// The Tantivy query of `q`; `None` when nothing is left to search for
    /// (no words, or stop words only).
    fn query(&self, q: &TextQuery) -> Option<Box<dyn Query>> {
        let term = |t: &str| -> Box<dyn Query> {
            let in_fields = self
                .fields
                .iter()
                .map(|f| -> Box<dyn Query> {
                    Box::new(TermQuery::new(
                        Term::from_field_text(*f, t),
                        IndexRecordOption::WithFreqs,
                    ))
                })
                .collect();
            Box::new(BooleanQuery::union(in_fields))
        };
        let mut groups: Vec<Box<dyn Query>> = Vec::new();
        for group in &q.groups {
            let alternatives: Vec<Box<dyn Query>> = group
                .iter()
                .map(|text| analysis::terms(text))
                .filter(|terms| !terms.is_empty())
                .map(|terms| -> Box<dyn Query> {
                    Box::new(BooleanQuery::intersection(
                        terms.iter().map(|t| term(t)).collect(),
                    ))
                })
                .collect();
            if !alternatives.is_empty() {
                groups.push(Box::new(BooleanQuery::union(alternatives)));
            }
        }
        (!groups.is_empty()).then(|| Box::new(BooleanQuery::intersection(groups)) as Box<dyn Query>)
    }

    /// `f(doc, score)` for every match of `q`; the score is 0 without `scored`.
    fn each_match(
        &self,
        q: &TextQuery,
        scored: bool,
        mut f: impl FnMut(u32, f32),
    ) -> Result<(), Error> {
        let Some(query) = self.query(q) else {
            return Ok(());
        };
        let scoring = if scored {
            EnableScoring::enabled_from_searcher(&self.searcher)
        } else {
            EnableScoring::disabled_from_searcher(&self.searcher)
        };
        let weight = query.weight(scoring).map_err(failed)?;
        let mut seen = 0u64;
        for segment in self.searcher.segment_readers() {
            let docs = segment.fast_fields().u64(DOC).map_err(failed)?;
            let mut scorer = weight.scorer(segment, 1.0).map_err(failed)?;
            let mut local = scorer.doc();
            while local != TERMINATED {
                deadline::check_every(seen)?;
                seen += 1;
                match docs.first(local) {
                    Some(doc) if doc < u64::from(self.n_docs) => {
                        f(doc as u32, if scored { scorer.score() } else { 0.0 })
                    }
                    _ => return Err(failed("a document without a valid number")),
                }
                local = scorer.advance();
            }
        }
        Ok(())
    }

    /// Every product that matches `q`.
    pub fn matches(&self, q: &TextQuery) -> Result<RoaringBitmap, Error> {
        let mut out = RoaringBitmap::new();
        self.each_match(q, false, |doc, _| {
            out.insert(doc);
        })?;
        Ok(out)
    }

    /// The first `k` matches of `q` among `within`, best score first, equal
    /// scores by ascending doc number.
    pub fn ranked(
        &self,
        q: &TextQuery,
        within: &RoaringBitmap,
        k: usize,
    ) -> Result<Vec<u32>, Error> {
        let mut scored: Vec<(f32, u32)> = Vec::new();
        self.each_match(q, true, |doc, score| {
            if within.contains(doc) {
                scored.push((score, doc));
            }
        })?;
        let order = |a: &(f32, u32), b: &(f32, u32)| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1));
        if k == 0 {
            return Ok(Vec::new());
        }
        if k < scored.len() {
            scored.select_nth_unstable_by(k - 1, order);
            scored.truncate(k);
        }
        scored.sort_unstable_by(order);
        Ok(scored.into_iter().map(|s| s.1).collect())
    }

    /// The closest known word for `word`, or `None` when the catalogue
    /// knows the word itself or nothing close.
    fn closest(&self, word: &str) -> Result<Option<String>, Error> {
        let chars: Vec<char> = word.chars().collect();
        let max = if chars.len() < 6 { 1 } else { 2 };
        // candidate -> (distance, products)
        let mut found: HashMap<String, (usize, u64)> = HashMap::new();
        let mut seen = 0u64;
        for segment in self.searcher.segment_readers() {
            let inverted = segment.inverted_index(self.spell).map_err(failed)?;
            let mut stream = inverted.terms().stream().map_err(failed)?;
            while let Some((key, info)) = stream.next() {
                deadline::check_every(seen)?;
                seen += 1;
                let Ok(candidate) = std::str::from_utf8(key) else {
                    continue;
                };
                if candidate == word {
                    return Ok(None);
                }
                // a character has at most four bytes
                if candidate.len().abs_diff(word.len()) > 4 * max {
                    continue;
                }
                let other: Vec<char> = candidate.chars().collect();
                let d = distance(&chars, &other);
                if d <= max {
                    let e = found.entry(candidate.to_string()).or_insert((d, 0));
                    e.1 += u64::from(info.doc_freq);
                }
            }
        }
        // closest first, then the word found in most products
        Ok(found
            .into_iter()
            .map(|(word, (d, products))| (d, std::cmp::Reverse(products), word))
            .min()
            .map(|best| best.2))
    }

    /// `text` with each word the catalogue does not know replaced by the
    /// closest word it does know; `None` when nothing would change. The
    /// caller decides whether the suggestion is any better.
    ///
    /// A word is looked at when it has at least four characters and is no
    /// stop word. Candidates are within edit distance 1, or 2 for words of
    /// six characters and more (a transposition counts 1).
    pub fn suggest(&self, text: &str) -> Result<Option<String>, Error> {
        let mut words = analysis::words(text);
        let mut changed = false;
        for word in &mut words {
            if word.chars().count() < 4 || analysis::is_stop_word(word) {
                continue;
            }
            if let Some(known) = self.closest(word)? {
                *word = known;
                changed = true;
            }
        }
        Ok(changed.then(|| words.join(" ")))
    }
}

/// Edit distance where swapping two neighbours counts 1 (optimal string
/// alignment).
fn distance(a: &[char], b: &[char]) -> usize {
    let mut before: Vec<usize> = Vec::new();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    for i in 1..=a.len() {
        let mut row = vec![i; b.len() + 1];
        for j in 1..=b.len() {
            let cost = usize::from(a[i - 1] != b[j - 1]);
            row[j] = (prev[j] + 1).min(row[j - 1] + 1).min(prev[j - 1] + cost);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                row[j] = row[j].min(before[j - 2] + 1);
            }
        }
        before = std::mem::replace(&mut prev, row);
    }
    prev[b.len()]
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIELDS: [&str; 2] = ["title", "brand"];

    /// A directory of its own under the system's temporary directory, gone
    /// when dropped.
    struct TempDir(std::path::PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let dir =
                std::env::temp_dir().join(format!("serving-lexical-{}-{name}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            TempDir(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// A lexical index of `(title, brand)` rows.
    fn index(name: &str, rows: &[(&str, &str)]) -> (TempDir, Lexical) {
        let dir = TempDir::new(name);
        let mut b = LexicalBuilder::create(&dir.0, &FIELDS).unwrap();
        // added in reverse: doc numbers come from the field, not the order
        for (doc, (title, brand)) in rows.iter().enumerate().rev() {
            b.add(doc as u32, &[(0, title), (1, brand)]).unwrap();
        }
        b.finish().unwrap();
        let lex = Lexical::open(&dir.0, &FIELDS, rows.len() as u32).unwrap();
        (dir, lex)
    }

    const ROWS: [(&str, &str); 5] = [
        ("Trail running shoes", "Acme"),
        ("Road shoe for the runner", "Bolt"),
        ("<b>Leather</b> sofa, three seats", "Acme"),
        ("Corner couch", "Cedar"),
        ("Shoe shoe shoe care kit", "Acme"),
    ];

    fn q(groups: &[&[&str]]) -> TextQuery {
        TextQuery {
            groups: groups
                .iter()
                .map(|g| g.iter().map(|s| s.to_string()).collect())
                .collect(),
        }
    }

    fn ids(b: &RoaringBitmap) -> Vec<u32> {
        b.iter().collect()
    }

    #[test]
    fn words_must_all_match_in_any_field() {
        let (_dir, lex) = index("match", &ROWS);
        let m = |text: &str| ids(&lex.matches(&TextQuery::words(text)).unwrap());
        assert_eq!(m("shoes"), [0, 1, 4]);
        assert_eq!(m("Running SHOE"), [0]);
        // one word in the title, the other in the brand
        assert_eq!(m("acme shoe"), [0, 4]);
        assert_eq!(m("leather"), [2]);
        assert!(m("b").is_empty());
        // stop words ask for nothing; a query of only stop words matches nothing
        assert_eq!(m("the shoes"), [0, 1, 4]);
        assert!(m("the").is_empty());
        assert!(m("").is_empty());
        assert!(m("shoe piano").is_empty());
    }

    #[test]
    fn alternatives_widen_a_group() {
        let (_dir, lex) = index("alt", &ROWS);
        let m = |groups: &[&[&str]]| ids(&lex.matches(&q(groups)).unwrap());
        assert_eq!(m(&[&["sofa", "couch"]]), [2, 3]);
        assert_eq!(m(&[&["sofa", "couch"], &["corner"]]), [3]);
        // an alternative of several words needs all of them
        assert_eq!(m(&[&["couch", "three seats"]]), [2, 3]);
        assert!(m(&[&["piano", "three shoes"]]).is_empty());
    }

    #[test]
    fn ranking_is_by_score_then_doc_and_stays_within_the_set() {
        let (_dir, lex) = index("rank", &ROWS);
        let query = TextQuery::words("shoe");
        let all = lex.matches(&query).unwrap();
        let ranked = lex.ranked(&query, &all, 10).unwrap();
        // the title that says it three times first
        assert_eq!(ranked[0], 4);
        assert_eq!(ranked.len(), 3);
        assert_eq!(lex.ranked(&query, &all, 2).unwrap(), ranked[..2]);
        assert!(lex.ranked(&query, &all, 0).unwrap().is_empty());
        let within: RoaringBitmap = [0u32, 1, 2].into_iter().collect();
        let mut some = lex.ranked(&query, &within, 10).unwrap();
        some.sort_unstable();
        assert_eq!(some, [0, 1]);

        // equal scores: ascending doc number
        let same = [("red sock", "x"), ("red sock", "x"), ("red sock", "x")];
        let (_dir2, lex2) = index("tie", &same);
        let query = TextQuery::words("sock");
        let all = lex2.matches(&query).unwrap();
        assert_eq!(lex2.ranked(&query, &all, 3).unwrap(), [0, 1, 2]);
    }

    #[test]
    fn spelling_suggests_known_words() {
        let (_dir, lex) = index("spell", &ROWS);
        let s = |text: &str| lex.suggest(text).unwrap();
        assert_eq!(s("lether sofa"), Some("leather sofa".to_string()));
        assert_eq!(s("Trial runing"), Some("trail running".to_string()));
        // known words, short words and stop words are left alone
        assert_eq!(s("leather sofa"), None);
        assert_eq!(s("sfa"), None);
        assert_eq!(s("the with"), None);
        // nothing close enough
        assert_eq!(s("xylophone"), None);
        // "shoe" is in more products than "shoes"
        assert_eq!(s("shoee"), Some("shoe".to_string()));
    }

    #[test]
    fn distance_counts_edits_and_swaps() {
        let d = |a: &str, b: &str| {
            distance(
                &a.chars().collect::<Vec<_>>(),
                &b.chars().collect::<Vec<_>>(),
            )
        };
        assert_eq!(d("", ""), 0);
        assert_eq!(d("abc", ""), 3);
        assert_eq!(d("kitten", "sitting"), 3);
        assert_eq!(d("trial", "trail"), 1);
        assert_eq!(d("ca", "abc"), 3);
        assert_eq!(d("shoe", "shoes"), 1);
    }

    #[test]
    fn a_wrong_or_damaged_directory_is_refused() {
        let (dir, lex) = index("open", &ROWS);
        drop(lex);
        assert!(Lexical::open(&dir.0, &FIELDS, 4).is_err());
        assert!(Lexical::open(&dir.0, &["title", "nope"], 5).is_err());
        std::fs::write(dir.0.join("meta.json"), b"{").unwrap();
        assert!(Lexical::open(&dir.0, &FIELDS, 5).is_err());
    }
}
