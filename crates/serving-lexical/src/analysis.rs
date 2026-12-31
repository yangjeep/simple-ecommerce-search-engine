//! Text analysis: the chain of Lucene's `EnglishAnalyzer` behind an HTML
//! strip. Markup is removed, the text is cut into words (UAX#29, as the
//! standard tokenizer does), a trailing possessive `'s` is dropped, words
//! are lowercased, English stop words removed and the rest stemmed (Porter).

use unicode_segmentation::UnicodeSegmentation;

use crate::html::strip_html;
use crate::porter;

/// Lucene's default English stop words.
const STOP: &[&str] = &[
    "a", "an", "and", "are", "as", "at", "be", "but", "by", "for", "if", "in", "into", "is", "it",
    "no", "not", "of", "on", "or", "such", "that", "the", "their", "then", "there", "these",
    "they", "this", "to", "was", "will", "with",
];

/// Longest word kept, in characters (the standard tokenizer's default).
const MAX_WORD: usize = 255;

pub fn is_stop_word(word: &str) -> bool {
    STOP.contains(&word)
}

/// The lowercased words of `text`, without markup and possessives. Stop
/// words are still in.
pub fn words(text: &str) -> Vec<String> {
    strip_html(text)
        .unicode_words()
        .filter(|w| w.chars().count() <= MAX_WORD)
        .map(|w| {
            let w = w.to_lowercase();
            match w.strip_suffix("'s").or_else(|| w.strip_suffix("\u{2019}s")) {
                Some(owner) if !owner.is_empty() => owner.to_string(),
                _ => w,
            }
        })
        .collect()
}

/// The index terms of `text`.
pub fn terms(text: &str) -> Vec<String> {
    words(text)
        .into_iter()
        .filter(|w| !is_stop_word(w))
        .map(|w| porter::stem(&w))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words_are_cut_lowercased_and_unmarked() {
        assert_eq!(
            words("The <b>Wi-Fi</b> Router&nbsp;3.5"),
            ["the", "wi", "fi", "router", "3.5"]
        );
        assert_eq!(
            words("Anna's caf\u{e9}, the Jones\u{2019}s"),
            ["anna", "caf\u{e9}", "the", "jones"]
        );
        assert_eq!(words("'s"), ["s"]);
        assert!(words(" - \u{2014} ").is_empty());
        assert!(words(&"x".repeat(256)).is_empty());
    }

    #[test]
    fn terms_drop_stop_words_and_are_stemmed() {
        assert_eq!(
            terms("The running shoes of Anna's"),
            ["run", "shoe", "anna"]
        );
        assert_eq!(terms("<p>Batteries</p> included"), ["batteri", "includ"]);
        assert!(terms("the and of").is_empty());
    }
}
