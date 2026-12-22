//! Keyword search inside one document: cut it into short passages and rank
//! them. A query used to return every whole page or paragraph sharing one word
//! with it, up to 80 KB, and the top of the document when nothing did.

use regex::Regex;
use std::collections::HashSet;
use std::sync::OnceLock;

/// About how long one passage is, in characters: a paragraph, or eight or
/// nine lines of a PDF page.
const PASSAGE_CHARS: usize = 700;

/// A hit scoring under this share of the best one is noise: it has only the
/// words nearly every passage has.
const NOISE: f64 = 0.25;

fn words(lowered: &str) -> HashSet<&str> {
    // `\w` is Unicode-aware by default in the `regex` crate.
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\w+").unwrap())
        .find_iter(lowered)
        .map(|m| m.as_str())
        .collect()
}

/// The items that answer `query`, best first; ties keep document order.
///
/// Each query word counts by how rare it is among the items, so "the" adds
/// next to nothing and a name found once decides. An item holding the query as
/// a phrase ranks above one holding its words apart. When no whole word
/// matches, items containing every query word as part of a longer one do.
pub fn rank<S: AsRef<str>>(items: &[S], query: &str) -> Vec<usize> {
    let phrase = query.trim().to_lowercase();
    if phrase.is_empty() {
        return Vec::new();
    }
    let query_words: Vec<&str> = {
        let mut w: Vec<&str> = words(&phrase).into_iter().collect();
        w.sort_unstable();
        w
    };
    // Item, which query words it has, whether it has the phrase.
    let mut hits: Vec<(usize, Vec<bool>, bool)> = Vec::new();
    let mut inside: Vec<usize> = Vec::new();
    for (idx, item) in items.iter().enumerate() {
        let lowered = item.as_ref().to_lowercase();
        // Sharing a word implies containing it, so most items are ruled out
        // here without being split into words.
        let contained = query_words.iter().filter(|w| lowered.contains(**w)).count();
        if query_words.is_empty() {
            if lowered.contains(&phrase) {
                inside.push(idx);
            }
            continue;
        }
        if contained == 0 {
            continue;
        }
        if contained == query_words.len() {
            inside.push(idx);
        }
        let have = words(&lowered);
        let found: Vec<bool> = query_words.iter().map(|w| have.contains(w)).collect();
        if found.contains(&true) {
            hits.push((
                idx,
                found,
                query_words.len() > 1 && lowered.contains(&phrase),
            ));
        }
    }
    if hits.is_empty() {
        return inside;
    }
    let weights: Vec<f64> = (0..query_words.len())
        .map(|w| {
            let with = hits.iter().filter(|(_, found, _)| found[w]).count();
            (1.0 + items.len() as f64 / with.max(1) as f64).ln()
        })
        .collect();
    let mut scored: Vec<(f64, bool, usize)> = hits
        .into_iter()
        .map(|(idx, found, phrase)| {
            let score = found
                .iter()
                .zip(&weights)
                .filter(|(f, _)| **f)
                .map(|(_, w)| w)
                .sum();
            (score, phrase, idx)
        })
        .collect();
    let best = scored.iter().map(|s| s.0).fold(0.0, f64::max);
    scored.retain(|s| s.0 >= best * NOISE);
    // Stable, so ties keep document order.
    scored.sort_by(|a, b| b.1.cmp(&a.1).then(b.0.total_cmp(&a.0)));
    scored.into_iter().map(|(_, _, idx)| idx).collect()
}

/// A piece of a document short enough to answer a search with.
#[derive(Debug, Clone, PartialEq)]
pub struct Passage {
    /// Index of the page, paragraph or line it comes from.
    pub unit: usize,
    pub text: String,
}

/// Cut each unit into passages: a short one stays whole, a page is divided at
/// line ends, and a line too long for one passage at spaces.
pub fn passages<S: AsRef<str>>(units: &[S]) -> Vec<Passage> {
    let mut out = Vec::with_capacity(units.len());
    for (unit, text) in units.iter().enumerate() {
        let mut text = text.as_ref();
        // A page's own header says no more than the position given with it.
        if text.starts_with("--- Page ") {
            text = text.split_once('\n').map_or("", |(_, rest)| rest);
        }
        let mut push = |piece: &str| {
            if !piece.trim().is_empty() {
                out.push(Passage {
                    unit,
                    text: piece.trim_end().to_string(),
                });
            }
        };
        if text.chars().count() <= PASSAGE_CHARS + PASSAGE_CHARS / 2 {
            push(text);
            continue;
        }
        let mut current = String::new();
        let mut length = 0;
        for line in text.split_inclusive('\n') {
            for piece in line.split_inclusive(' ') {
                // Only a very long line is broken before its end.
                if length > PASSAGE_CHARS * 3 / 2 {
                    push(&current);
                    current.clear();
                    length = 0;
                }
                current.push_str(piece);
                length += piece.chars().count();
            }
            if length >= PASSAGE_CHARS {
                push(&current);
                current.clear();
                length = 0;
            }
        }
        push(&current);
    }
    out
}

/// One page of matching rows, for a caller whose haystacks are not the payload
/// (Excel rows: plain text to score, JSON objects to return). The indices, how
/// many matched in all, and where the next page starts. A query of only
/// punctuation that nothing contains is a miss like any other.
pub fn matching_rows(
    haystacks: &[String],
    query: &str,
    max_results: usize,
    offset: usize,
) -> (Vec<usize>, usize, Option<usize>) {
    let ranked = rank(haystacks, query);
    let total = ranked.len();
    let page: Vec<usize> = ranked.into_iter().skip(offset).take(max_results).collect();
    let next = offset + page.len();
    (page, total, (next < total).then_some(next))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_rare_word_outranks_common_ones_and_noise_is_left_out() {
        let mut items = vec!["the cost of the plan and the budget"; 40];
        items[30] = "the tariff schedule";
        let got = rank(&items, "what is the tariff in the plan");
        assert_eq!(got[0], 30);
        let got = rank(
            &["the end", "a zebra crossing", "the start", "the rest"],
            "the zebra",
        );
        assert_eq!(got[0], 1);
    }

    #[test]
    fn ties_keep_document_order_and_a_phrase_goes_first() {
        assert_eq!(
            rank(&["dog cat", "cat dog", "dog only"], "cat dog"),
            [1, 0, 2]
        );
        assert_eq!(rank(&["cat x", "cat y", "cat z"], "cat"), [0, 1, 2]);
    }

    #[test]
    fn a_miss_is_empty_and_part_of_a_word_is_a_last_resort() {
        assert!(rank(&["apple", "banana"], "zzz").is_empty());
        assert!(rank(&["apple"], "  ").is_empty());
        assert_eq!(rank(&["apple", "configuration file"], "config"), [1]);
        assert_eq!(rank(&["a -> b", "a b"], "->"), [0]);
    }

    #[test]
    fn a_page_is_cut_at_line_ends_and_a_paragraph_stays_whole() {
        let page = format!(
            "--- Page 3 ---\n{}",
            "a line of about forty characters, more\n".repeat(60)
        );
        let got = passages(&["short", &page, "", &"word ".repeat(1000)]);
        assert_eq!(
            got[0],
            Passage {
                unit: 0,
                text: "short".into()
            }
        );
        let from_page: Vec<_> = got.iter().filter(|p| p.unit == 1).collect();
        assert!((3..=5).contains(&from_page.len()));
        assert!(from_page
            .iter()
            .all(|p| p.text.ends_with("more") && !p.text.contains("---")));
        assert!(!got.iter().any(|p| p.unit == 2));
        assert!(got.iter().all(|p| p.text.chars().count() < 1200));
        let words = got
            .iter()
            .filter(|p| p.unit == 3)
            .map(|p| p.text.matches("word").count());
        assert_eq!(words.sum::<usize>(), 1000);
    }

    #[test]
    fn rows_page_through_every_match() {
        let rows: Vec<String> = (0..10).map(|i| format!("apple {i}")).collect();
        assert_eq!(
            matching_rows(&rows, "apple", 4, 0),
            (vec![0, 1, 2, 3], 10, Some(4))
        );
        assert_eq!(matching_rows(&rows, "apple", 4, 8), (vec![8, 9], 10, None));
        assert_eq!(matching_rows(&rows, "pear", 4, 0), (vec![], 0, None));
    }
}
