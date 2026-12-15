//! Words, stems and sentences: the units every index is built from.

use std::sync::OnceLock;

use rust_stemmers::{Algorithm, Stemmer};

/// A word as written and its index key (lower-cased, stemmed).
#[derive(Debug, Clone)]
pub struct Word {
    pub surface: String,
    pub stem: String,
    /// Byte offset in the text it came from.
    pub start: usize,
}

fn stemmer() -> &'static Stemmer {
    static S: OnceLock<Stemmer> = OnceLock::new();
    S.get_or_init(|| Stemmer::create(Algorithm::English))
}

pub fn stem(word: &str) -> String {
    let lower = word.to_lowercase();
    stemmer().stem(&lower).into_owned()
}

/// Common English words that say nothing about a topic.
pub const STOP: &[&str] = &[
    "a",
    "about",
    "above",
    "after",
    "again",
    "against",
    "all",
    "also",
    "am",
    "an",
    "and",
    "any",
    "are",
    "as",
    "at",
    "be",
    "because",
    "been",
    "before",
    "being",
    "below",
    "between",
    "both",
    "but",
    "by",
    "can",
    "could",
    "did",
    "do",
    "does",
    "doing",
    "down",
    "during",
    "each",
    "either",
    "else",
    "etc",
    "even",
    "ever",
    "every",
    "few",
    "for",
    "from",
    "further",
    "had",
    "has",
    "have",
    "having",
    "he",
    "her",
    "here",
    "hers",
    "herself",
    "him",
    "himself",
    "his",
    "how",
    "however",
    "i",
    "if",
    "in",
    "into",
    "is",
    "it",
    "its",
    "itself",
    "just",
    "may",
    "me",
    "might",
    "more",
    "most",
    "much",
    "must",
    "my",
    "myself",
    "neither",
    "no",
    "nor",
    "not",
    "now",
    "of",
    "off",
    "often",
    "on",
    "once",
    "one",
    "only",
    "or",
    "other",
    "our",
    "ours",
    "ourselves",
    "out",
    "over",
    "own",
    "per",
    "perhaps",
    "rather",
    "same",
    "shall",
    "she",
    "should",
    "since",
    "so",
    "some",
    "such",
    "than",
    "that",
    "the",
    "their",
    "theirs",
    "them",
    "themselves",
    "then",
    "there",
    "these",
    "they",
    "this",
    "those",
    "though",
    "through",
    "thus",
    "to",
    "too",
    "under",
    "until",
    "up",
    "upon",
    "us",
    "very",
    "via",
    "was",
    "we",
    "were",
    "what",
    "when",
    "where",
    "whether",
    "which",
    "while",
    "who",
    "whom",
    "whose",
    "why",
    "will",
    "with",
    "within",
    "without",
    "would",
    "yet",
    "you",
    "your",
    "yours",
    "yourself",
    "two",
    "three",
    "first",
    "second",
    "new",
    "many",
    "make",
    "made",
    "use",
    "used",
    "using",
    "well",
    "like",
    "get",
    "got",
    "say",
    "said",
    "see",
    "seen",
    "way",
    "ways",
    "let",
    "take",
    "taken",
    "give",
    "given",
    "et",
    "al",
    "eg",
    "ie",
    "cf",
    "fig",
    "figure",
    "table",
    "page",
    "pp",
    "p",
    "s",
    "t",
    "d",
    "ll",
    "re",
    "ve",
    "m",
    "o",
    "x",
    "e",
    "g",
    "n",
    "b",
    "c",
    "r",
    "u",
    "v",
    "w",
    "y",
    "z",
    "f",
    "h",
    "j",
    "k",
    "l",
    "q",
];

pub fn is_stop(lower: &str) -> bool {
    static SET: OnceLock<std::collections::HashSet<&'static str>> = OnceLock::new();
    SET.get_or_init(|| STOP.iter().copied().collect())
        .contains(lower)
}

/// The words of `text`: runs of letters and digits, with inner apostrophes,
/// hyphens and periods kept (`don't`, `long-term`, `U.S.`). Markdown escapes
/// and markup are skipped.
pub fn words(text: &str) -> Vec<Word> {
    let mut out = Vec::new();
    let bytes: Vec<(usize, char)> = text.char_indices().collect();
    let mut i = 0;
    while i < bytes.len() {
        let (start, c) = bytes[i];
        if !c.is_alphanumeric() {
            i += 1;
            continue;
        }
        let mut j = i + 1;
        while j < bytes.len() {
            let ch = bytes[j].1;
            if ch.is_alphanumeric() {
                j += 1;
                continue;
            }
            // Joiners count only between two word characters.
            if matches!(ch, '\'' | '’' | '-' | '.')
                && j + 1 < bytes.len()
                && bytes[j + 1].1.is_alphanumeric()
            {
                j += 1;
                continue;
            }
            break;
        }
        let end = if j < bytes.len() {
            bytes[j].0
        } else {
            text.len()
        };
        let surface = text[start..end].to_string();
        let lower = surface.to_lowercase();
        let stem = stem(lower.trim_end_matches(['\'', '’']));
        out.push(Word {
            surface,
            stem,
            start,
        });
        i = j;
    }
    out
}

/// Content words only: no stop words, no bare numbers, nothing of one letter.
pub fn content_words(text: &str) -> Vec<Word> {
    words(text)
        .into_iter()
        .filter(|w| {
            let lower = w.surface.to_lowercase();
            lower.chars().count() > 1
                && !is_stop(&lower)
                && lower.chars().any(|c| c.is_alphabetic())
        })
        .collect()
}

/// Abbreviations a sentence does not end after.
const ABBREV: &[&str] = &[
    "mr", "mrs", "ms", "dr", "prof", "sr", "jr", "st", "vs", "etc", "e.g", "i.e", "cf", "al",
    "fig", "figs", "no", "nos", "vol", "pp", "p", "inc", "ltd", "co", "corp", "u.s", "u.k", "jan",
    "feb", "mar", "apr", "jun", "jul", "aug", "sep", "sept", "oct", "nov", "dec", "sec", "art",
    "ch", "ed", "eds", "approx", "est",
];

/// Split text into sentences: `(start, end)` byte ranges, trimmed.
pub fn sentences(text: &str) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    let mut start = 0usize;
    let mut i = 0;
    while i < chars.len() {
        let (pos, c) = chars[i];
        let end_mark = matches!(c, '.' | '?' | '!');
        let newline_break = c == '\n' && i + 1 < chars.len() && chars[i + 1].1 == '\n';
        if end_mark || newline_break {
            // Swallow closing quotes and brackets.
            let mut j = i + 1;
            while j < chars.len() && matches!(chars[j].1, '"' | '\'' | '”' | '’' | ')' | ']') {
                j += 1;
            }
            let next_is_space = j >= chars.len() || chars[j].1.is_whitespace();
            let after = chars[j..]
                .iter()
                .find(|(_, ch)| !ch.is_whitespace())
                .map(|(_, ch)| *ch);
            let mut boundary = newline_break
                || (next_is_space
                    && after.is_none_or(|ch| {
                        ch.is_uppercase() || ch.is_numeric() || matches!(ch, '"' | '“' | '(' | '[')
                    }));
            if boundary && c == '.' {
                // The word before the period.
                let before = &text[start..pos];
                let last = before
                    .rsplit(|ch: char| ch.is_whitespace() || ch == '(')
                    .next()
                    .unwrap_or("")
                    .to_lowercase();
                let last = last.trim_start_matches(['"', '“', '(']);
                if ABBREV.contains(&last)
                    || (last.chars().count() == 1 && last.chars().all(|ch| ch.is_alphabetic()))
                {
                    boundary = false;
                }
            }
            if boundary {
                let end = if j < chars.len() {
                    chars[j].0
                } else {
                    text.len()
                };
                push_trimmed(text, start, end, &mut out);
                start = end;
                i = j;
                continue;
            }
        }
        i += 1;
    }
    push_trimmed(text, start, text.len(), &mut out);
    out
}

fn push_trimmed(text: &str, start: usize, end: usize, out: &mut Vec<(usize, usize)>) {
    let s = &text[start..end];
    let lead = s.len() - s.trim_start().len();
    let trail = s.len() - s.trim_end().len();
    if s.trim().is_empty() {
        return;
    }
    out.push((start + lead, end - trail));
}

/// Plain text from a line of Markdown: escapes, emphasis, link targets and
/// heading or list markers removed. For snippets and labels, not for reading.
pub fn plain(md: &str) -> String {
    let mut s = String::with_capacity(md.len());
    let mut chars = md.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' => {
                if let Some(n) = chars.next() {
                    s.push(n);
                }
            }
            '*' | '_' if chars.peek().is_some_and(|n| *n == c) => {
                chars.next();
            }
            '*' => {}
            _ => s.push(c),
        }
    }
    // [label](url) → label
    let link = regex_link();
    let s = link.replace_all(&s, "$1");
    let s = s
        .lines()
        .map(|l| {
            l.trim_start_matches('#')
                .trim_start_matches("- ")
                .trim_start_matches("> ")
                .trim()
        })
        .collect::<Vec<_>>()
        .join(" ");
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn regex_link() -> &'static regex::Regex {
    static R: OnceLock<regex::Regex> = OnceLock::new();
    R.get_or_init(|| regex::Regex::new(r"\[([^\]]*)\]\([^)]*\)").expect("static regex"))
}

/// Plain text made safe to read as Markdown: characters that would start
/// markup at a line's start or inside it are escaped.
pub fn escape_plain(s: &str) -> String {
    kitty_doc::markdown::escape_line_start(&kitty_doc::markdown::escape_inline(s))
}

/// Rough token count: four characters a token.
pub fn tokens(chars: usize) -> usize {
    chars.div_ceil(4)
}

/// `2.3k`, `850`.
pub fn tokens_label(t: usize) -> String {
    if t >= 10_000 {
        format!("{}k", (t + 500) / 1000)
    } else if t >= 1000 {
        format!("{:.1}k", t as f64 / 1000.0)
    } else {
        format!("{t}")
    }
}

/// Cut `s` to about `max` characters at a word boundary, with an ellipsis.
pub fn clip(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let cut: String = s.chars().take(max).collect();
    let cut = match cut.rfind(' ') {
        Some(i) if i > max / 2 => &cut[..i],
        _ => &cut[..],
    };
    format!("{}…", cut.trim_end_matches([',', ';', ':', ' ']))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words_keep_inner_joiners() {
        let w: Vec<String> = words("The long-term U.S. plan isn't done.")
            .into_iter()
            .map(|w| w.surface)
            .collect();
        assert_eq!(w, ["The", "long-term", "U.S", "plan", "isn't", "done"]);
    }

    #[test]
    fn sentences_skip_abbreviations() {
        let t = "Dr. Smith arrived. See Fig. 3 for details. It rose 3.5 percent! Then fell.";
        let s: Vec<&str> = sentences(t).into_iter().map(|(a, b)| &t[a..b]).collect();
        assert_eq!(
            s,
            [
                "Dr. Smith arrived.",
                "See Fig. 3 for details.",
                "It rose 3.5 percent!",
                "Then fell."
            ]
        );
    }

    #[test]
    fn plain_strips_markdown() {
        assert_eq!(
            plain("## A **bold** \\*claim\\* with [a link](http://x)"),
            "A bold *claim* with a link"
        );
    }
}
