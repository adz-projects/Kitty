//! A lexical relevance check for results from engines that can quietly
//! answer with junk.
//!
//! Bing, scraped without a key, often serves a degraded page instead of a
//! block: every result matches one word of the query ("does", "best",
//! "Hearst") and nothing about it says it was throttled. Measured on
//! 2026-12-15, half of ten ordinary queries came back that way. Wikipedia's
//! search API is honest but literal, and returns tangential articles for a
//! query it has no page about. Neither should reach the model as if it were
//! an answer.
//!
//! A result passes when its title, snippet and address together contain
//! enough of the query's content words: all of them when the query has one
//! or two, at least half otherwise. A word counts when a word of the result
//! starts with its first five letters, so plurals and inflections match
//! ("cameras" for "camera", "segmenting" for "segment"). Stopwords and words
//! of one or two letters are not content words.
//!
//! On the 50 results of the measurement run this dropped all 20 junk results
//! of the four bad queries and kept 14 of 15 on three technical ones. It is
//! applied only to the scraped engines and Wikipedia: Brave and Firecrawl
//! rank by meaning, and a lexical check would only cost them good results
//! that paraphrase the query.
//!
//! Scripts written without spaces between words (Chinese, Japanese, Thai)
//! have no words to count, so a query in one passes everything.

use std::collections::HashSet;

use crate::search::SearchItem;

/// Words that carry no topic of their own, on top of the stopwords the
/// keyword index uses: "best" alone matched Best Buy's home page, and "work"
/// matched every page about jobs.
const EXTRA_STOPWORDS: [&str; 8] = [
    "best", "work", "works", "top", "good", "vs", "versus", "guide",
];

/// How many leading letters of a query word must begin a result word.
const PREFIX_CHARS: usize = 5;

/// The query's content words, lowercased and deduplicated in order.
pub fn query_terms(query: &str) -> Vec<String> {
    // Only filter with English stopwords when the query looks primarily ASCII/English
    // (avoids dropping valid non-English queries like French/German/Spanish).
    let letters = query.chars().filter(|c| c.is_alphabetic()).count();
    let ascii_letters = query.chars().filter(|c| c.is_ascii_alphabetic()).count();
    let ascii_words = letters > 0 && ascii_letters * 2 >= letters;
    let mut seen = HashSet::new();
    words(query)
        .into_iter()
        .filter(|w| w.chars().count() >= 2)
        .filter(|w| {
            !ascii_words
                || (!crate::search::is_stopword(w)
                    && !EXTRA_STOPWORDS.contains(&w.as_str())
                    && !CONTRACTION_STEMS.contains(&w.as_str()))
        })
        .filter(|w| seen.insert(w.clone()))
        .collect()
}

/// Contraction stems left after splitting on apostrophes (`doesn't` -> `doesn`).
const CONTRACTION_STEMS: &[&str] = &[
    "doesn", "don", "didn", "isn", "aren", "wasn", "weren", "haven", "hasn", "hadn", "won",
    "wouldn", "shouldn", "couldn", "mustn", "ain", "ll", "ve", "re",
];

/// Whether the query is in a script written without spaces between words.
fn unspaced_script(query: &str) -> bool {
    query.chars().any(|c| {
        matches!(c as u32,
            0x0E00..=0x0EFF   // Thai, Lao
            | 0x1000..=0x109F // Myanmar
            | 0x1780..=0x17FF // Khmer
            | 0x3040..=0x30FF // Hiragana, Katakana
            | 0x3400..=0x4DBF // CJK extension A
            | 0x4E00..=0x9FFF // CJK unified ideographs
            | 0xF900..=0xFAFF // CJK compatibility ideographs
        )
    })
}

fn words(text: &str) -> Vec<String> {
    text.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_string)
        .collect()
}

/// How many of `terms` must appear for a result to pass.
fn required(terms: usize) -> usize {
    if terms <= 2 {
        terms
    } else {
        terms.div_ceil(2)
    }
}

/// Whether `item` is about the query. Always true when the query has no
/// content words to check, or is in an unspaced script.
pub fn is_relevant(query: &str, terms: &[String], item: &SearchItem) -> bool {
    if terms.is_empty() || unspaced_script(query) {
        return true;
    }
    let text = format!(
        "{} {} {} {}",
        item.title, item.snippet, item.snippet_full, item.url
    );
    let have: HashSet<String> = words(&text).into_iter().collect();
    let found = terms
        .iter()
        .filter(|term| {
            let prefix: String = term.chars().take(PREFIX_CHARS).collect();
            have.iter().any(|w| w.starts_with(&prefix))
        })
        .count();
    found >= required(terms.len())
}

/// Keeps the relevant results and returns how many were dropped.
pub fn filter(query: &str, items: Vec<SearchItem>) -> (Vec<SearchItem>, usize) {
    let terms = query_terms(query);
    let before = items.len();
    let kept: Vec<SearchItem> = items
        .into_iter()
        .filter(|item| is_relevant(query, &terms, item))
        .collect();
    let dropped = before - kept.len();
    (kept, dropped)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(title: &str, snippet: &str, url: &str) -> SearchItem {
        SearchItem {
            id: 0,
            title: title.to_string(),
            domain: String::new(),
            url: url.to_string(),
            date: None,
            snippet: snippet.to_string(),
            snippet_full: String::new(),
            engine: "bing".to_string(),
        }
    }

    fn passes(query: &str, it: &SearchItem) -> bool {
        is_relevant(query, &query_terms(query), it)
    }

    #[test]
    fn content_words_skip_stopwords_and_short_words() {
        assert_eq!(
            query_terms("how does a sourdough starter work"),
            vec!["sourdough", "starter"]
        );
        assert_eq!(
            query_terms("best budget mirrorless camera 2026"),
            vec!["budget", "mirrorless", "camera", "2026"]
        );
    }

    /// The junk Bing served on 2026-12-15, one word of the query each.
    #[test]
    fn single_word_matches_are_dropped() {
        let q = "how does a sourdough starter work";
        assert!(!passes(
            q,
            &item(
                "DOES Definition & Meaning",
                "does: present tense of do",
                "https://www.merriam-webster.com/dictionary/does"
            )
        ));
        let q = "best budget mirrorless camera 2026";
        assert!(!passes(
            q,
            &item(
                "Best Buy | Official Online Store",
                "Shop Best Buy for electronics",
                "https://www.bestbuy.com/"
            )
        ));
        let q = "Hearst TextTiling algorithm";
        assert!(!passes(
            q,
            &item(
                "Hearst Communications - Wikipedia",
                "Hearst is an American multinational mass media",
                "https://en.wikipedia.org/wiki/Hearst_Communications"
            )
        ));
    }

    #[test]
    fn on_topic_results_pass_with_inflections() {
        let q = "how does a sourdough starter work";
        assert!(passes(
            q,
            &item(
                "The Science of Sourdough Starters",
                "What happens inside a starter",
                "https://example.com/science"
            )
        ));
        let q = "best budget mirrorless camera 2026";
        assert!(passes(
            q,
            &item(
                "The best cheap mirrorless cameras",
                "Budget picks for every photographer",
                "https://example.com/cams"
            )
        ));
        let q = "Hearst TextTiling algorithm";
        assert!(passes(
            q,
            &item(
                "TextTiling: Segmenting Text into Multi-paragraph Subtopic Passages",
                "Marti A. Hearst. 1997.",
                "https://aclanthology.org/J97-1003/"
            )
        ));
    }

    /// Two content words means both: "Lagrange" alone is a mathematician,
    /// three towns and a college.
    #[test]
    fn a_two_word_query_needs_both_words() {
        let q = "a Lagrange point";
        assert!(!passes(
            q,
            &item(
                "Joseph-Louis Lagrange - Wikipedia",
                "Italian mathematician and astronomer",
                "https://en.wikipedia.org/wiki/Joseph-Louis_Lagrange"
            )
        ));
        assert!(passes(
            q,
            &item(
                "Lagrange point - Wikipedia",
                "A Lagrange point is an equilibrium point",
                "https://en.wikipedia.org/wiki/Lagrange_point"
            )
        ));
    }

    #[test]
    fn the_address_counts_as_text() {
        let q = "tokio select macro";
        assert!(passes(
            q,
            &item(
                "select in tokio",
                "",
                "https://docs.rs/tokio/latest/tokio/macro.select.html"
            )
        ));
    }

    #[test]
    fn unspaced_scripts_and_empty_queries_pass_everything() {
        let junk = item("Unrelated", "nothing here", "https://example.com/");
        assert!(passes("寿司の作り方", &junk));
        assert!(passes("what is it", &junk));
    }

    #[test]
    fn filter_reports_what_it_dropped() {
        let (kept, dropped) = filter(
            "Hearst TextTiling algorithm",
            vec![
                item(
                    "Hearst Castle",
                    "Visit the castle",
                    "https://hearstcastle.org/",
                ),
                item(
                    "TextTiling algorithm explained",
                    "Hearst's method",
                    "https://example.com/tt",
                ),
            ],
        );
        assert_eq!(kept.len(), 1);
        assert_eq!(dropped, 1);
    }
}
