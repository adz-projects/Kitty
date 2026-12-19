//! What the three tools say: plain text written for the model, not JSON.

use std::collections::HashSet;

use crate::document::{Document, Section};
use crate::index::{snippet, Entry, KINDS};
use crate::text::{clip, content_words, tokens_label};

/// The map is cut to fit this many characters (~1,500 tokens).
pub const MAP_BUDGET: usize = 6000;

pub const READ_DEFAULT: usize = 3000;
pub const READ_MIN: usize = 300;
pub const READ_MAX: usize = 8000;

fn ranges(pages: &[u32]) -> String {
    let mut out: Vec<String> = Vec::new();
    let mut i = 0;
    while i < pages.len() {
        let mut j = i;
        while j + 1 < pages.len() && pages[j + 1] == pages[j] + 1 {
            j += 1;
        }
        out.push(if i == j {
            pages[i].to_string()
        } else {
            format!("{}–{}", pages[i], pages[j])
        });
        i = j + 1;
    }
    out.join(", ")
}

fn plural(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

// ---------------------------------------------------------------- open

pub fn open(doc: &Document, section: Option<&str>, budget: usize) -> String {
    let mut out = String::new();
    let fmt = match doc.format {
        "pdf" => "PDF",
        "word" => "Word",
        "opendocument" => "OpenDocument",
        "slides" => "PowerPoint",
        "markdown" => "Markdown",
        _ => "text",
    };
    let size = if doc.format == "slides" {
        format!(", {}", plural(doc.page_count, "slide", "slides"))
    } else if doc.paged {
        format!(", {}", plural(doc.page_count, "page", "pages"))
    } else {
        String::new()
    };
    out.push_str(&format!(
        "Document {} · \"{}\" · {fmt}{size}, ~{} tokens in {}\n",
        doc.id,
        doc.title,
        tokens_label(doc.tokens),
        plural(doc.passages.len(), "passage", "passages"),
    ));
    let generated = doc.sections.iter().filter(|s| s.generated).count();
    let author = doc.sections.len() - generated;
    let mut sec_line = format!(
        "Sections: {} by the author",
        if author == 0 {
            "none".to_string()
        } else {
            author.to_string()
        }
    );
    if generated > 0 {
        sec_line.push_str(&format!(
            ", {generated} generated from changes of topic (in [brackets]: their key terms, not the author's headings)"
        ));
    }
    out.push_str(&sec_line);
    out.push('\n');
    if doc.has_labels {
        out.push_str("Page numbers are as printed on the pages.\n");
    }
    if !doc.paged {
        out.push_str("It has no pages: p1, p2… are passage ids. Cite its sections.\n");
    }
    if !doc.scanned.is_empty() {
        out.push_str(&format!(
            "Scanned pages with no text (not indexed): {}\n",
            ranges(&doc.scanned)
        ));
    }
    if !doc.failed.is_empty() {
        out.push_str(&format!(
            "Pages whose text could not be extracted (not indexed): {}\n",
            ranges(&doc.failed)
        ));
    }
    let i = &doc.index;
    let counts: Vec<String> = [
        (i.tables.len(), "table", "tables"),
        (i.figures.len(), "figure", "figures"),
        (
            i.glossary.len(),
            "defined term or acronym",
            "defined terms and acronyms",
        ),
        (i.numbers.len(), "number with a unit", "numbers with units"),
        (i.dates.len(), "date", "dates"),
        (i.names.len(), "name", "names"),
        (i.footnotes.len(), "footnote", "footnotes"),
        (i.references.len(), "reference", "references"),
        (i.xrefs.len(), "cross-reference", "cross-references"),
    ]
    .into_iter()
    .filter(|(n, _, _)| *n > 0)
    .map(|(n, a, b)| plural(n, a, b))
    .collect();
    if !counts.is_empty() {
        out.push_str(&format!("Indexed: {}\n", counts.join(", ")));
    }
    out.push('\n');

    let roots: Vec<usize> = match section {
        Some(id) => match doc.section_by_id(id) {
            Some(s) => {
                let sec = &doc.sections[s];
                out.push_str(&format!(
                    "§{} {} · {} · ~{} tokens\n",
                    &sec.id[1..],
                    doc.display_title(sec),
                    doc.section_pages(sec),
                    tokens_label(sec.tokens)
                ));
                if !sec.terms.is_empty() && !sec.generated {
                    out.push_str(&format!("Key terms: {}\n", sec.terms.join(", ")));
                }
                if let Some(c) = &sec.central {
                    out.push_str(&format!("Central sentence: \"{c}\"\n"));
                }
                if sec.children.is_empty() {
                    out.push_str("(no subsections)\n");
                }
                sec.children.clone()
            }
            None => {
                out.push_str(&format!("There is no section {id}. The whole map:\n"));
                doc.roots.clone()
            }
        },
        None => doc.roots.clone(),
    };
    let max_depth = doc.sections.iter().map(|s| s.depth).max().unwrap_or(1);
    let base = roots.first().map(|r| doc.sections[*r].depth).unwrap_or(1);
    let mut chosen: Option<String> = None;
    'fit: for depth in (1..=max_depth.max(base) - base + 1).rev() {
        for (terms, central) in [(true, true), (true, false), (false, false)] {
            let m = map(doc, &roots, base + depth - 1, terms, central);
            if m.len() + out.len() <= budget {
                chosen = Some(m);
                break 'fit;
            }
        }
    }
    let m = chosen.unwrap_or_else(|| {
        // Even the top level is too long: list as many as fit.
        let full = map(doc, &roots, base, false, false);
        let mut cut = String::new();
        let mut shown = 0;
        for line in full.lines() {
            if cut.len() + line.len() + out.len() > budget.saturating_sub(120) {
                break;
            }
            cut.push_str(line);
            cut.push('\n');
            shown += 1;
        }
        cut.push_str(&format!(
            "… and {} more sections. doc_open with section: \"s{}\" (or any id) shows one in detail.\n",
            full.lines().count() - shown,
            shown + 1
        ));
        cut
    });
    out.push_str(&m);
    out.push_str(&format!(
        "\nNext: doc_find with document \"{}\" to locate something, or doc_read target \"{}\" to read (then target \"next\" to go on).",
        doc.id,
        roots
            .first()
            .map(|r| doc.sections[*r].id.clone())
            .unwrap_or_else(|| "s1".into())
    ));
    if matches!(doc.format, "markdown" | "text") {
        out.push_str(&format!(
            "\nTo edit it: doc_write with document \"{}\" (this id, not the file name).",
            doc.id
        ));
    }
    out
}

fn map(doc: &Document, roots: &[usize], max_depth: usize, terms: bool, central: bool) -> String {
    let mut out = String::new();
    let base = roots.first().map(|r| doc.sections[*r].depth).unwrap_or(1);
    let mut stack: Vec<usize> = roots.iter().rev().copied().collect();
    while let Some(i) = stack.pop() {
        let s = &doc.sections[i];
        out.push_str(&map_line(doc, s, base, max_depth, terms));
        if central && s.generated {
            if let Some(c) = &s.central {
                out.push_str(&format!(
                    "{}    \"{}\"\n",
                    "  ".repeat(s.depth - base),
                    clip(c, 120)
                ));
            }
        }
        if s.depth < max_depth {
            stack.extend(s.children.iter().rev());
        }
    }
    out
}

fn map_line(doc: &Document, s: &Section, base: usize, max_depth: usize, terms: bool) -> String {
    let indent = "  ".repeat(s.depth - base);
    let title = clip(&doc.display_title(s), 70);
    let pages = doc.section_pages(s);
    let mut line = format!("{indent}{}  {title}", s.id);
    if !pages.is_empty() {
        line.push_str(&format!("  {pages}"));
    }
    line.push_str(&format!("  ~{}", tokens_label(s.tokens)));
    if terms && !s.generated && !s.terms.is_empty() {
        line.push_str(&format!("  · {}", s.terms.join(", ")));
    }
    if s.depth >= max_depth && !s.children.is_empty() {
        line.push_str(&format!(
            "  (+{})",
            plural(count_below(doc, s), "subsection", "subsections")
        ));
    }
    line.push('\n');
    line
}

fn count_below(doc: &Document, s: &Section) -> usize {
    s.children
        .iter()
        .map(|c| 1 + count_below(doc, &doc.sections[*c]))
        .sum()
}

// ---------------------------------------------------------------- find

pub fn find(doc: &Document, query: Option<&str>, kind: Option<&str>, limit: usize) -> String {
    let kind = kind
        .map(str::trim)
        .filter(|k| !k.is_empty())
        .unwrap_or("text");
    let query = query.map(str::trim).filter(|q| !q.is_empty());
    if kind == "text" {
        let Some(q) = query else {
            return format!(
                "Give a query, or a kind to list: {}.",
                KINDS
                    .iter()
                    .map(|(k, d)| format!("{k} ({d})"))
                    .collect::<Vec<_>>()
                    .join("; ")
            );
        };
        return find_text(doc, q, limit);
    }
    let Some(entries) = doc.index.entries(kind) else {
        return format!(
            "Unknown kind \"{kind}\". Kinds: {}.",
            KINDS.iter().map(|(k, _)| *k).collect::<Vec<_>>().join(", ")
        );
    };
    find_entries(doc, kind, entries, query, limit)
}

fn find_text(doc: &Document, q: &str, limit: usize) -> String {
    let mut hits = doc.index.search.query(q);
    let words: Vec<_> = content_words(q);
    // A section the author titled with every query word: its opening
    // passage goes first.
    let stems: HashSet<String> = words.iter().map(|w| w.stem.clone()).collect();
    if !stems.is_empty() {
        for h in hits.iter_mut() {
            let sec = &doc.sections[doc.passages[h.passage].section];
            let titled = !sec.generated && sec.passages.start == h.passage && {
                let t: HashSet<String> = content_words(&sec.title)
                    .into_iter()
                    .map(|w| w.stem)
                    .collect();
                stems.iter().all(|s| t.contains(s))
            };
            if titled {
                h.score *= 3.0;
            }
        }
        hits.sort_by(|a, b| b.score.total_cmp(&a.score).then(a.passage.cmp(&b.passage)));
    }
    let missing: Vec<String> = words
        .iter()
        .filter(|w| !doc.index.search.knows(&w.stem))
        .map(|w| w.surface.clone())
        .collect();
    let mut out = String::new();
    if hits.is_empty() {
        out.push_str(&format!("No passage matches \"{q}\".\n"));
    } else {
        let full = hits.iter().filter(|h| h.matched == h.of).count();
        out.push_str(&format!(
            "{} for \"{q}\"{}, best first:\n",
            plural(hits.len(), "passage matches", "passages match"),
            if words.len() > 1 {
                format!(" ({full} use every word)")
            } else {
                String::new()
            }
        ));
    }
    let mut last_section = usize::MAX;
    for h in hits.iter().take(limit) {
        let p = &doc.passages[h.passage];
        let place = if p.section != last_section {
            doc.place(h.passage)
        } else {
            "same section".to_string()
        };
        last_section = p.section;
        let partial = if h.of > 1 && h.matched < h.of {
            format!(" ({}/{} words)", h.matched, h.of)
        } else {
            String::new()
        };
        out.push_str(&format!(
            "p{}  {}  {}{partial}\n    \"{}\"\n",
            h.passage + 1,
            doc.passage_ref(h.passage),
            clip(&place, 60),
            snippet(p, q, 200)
        ));
    }
    if hits.len() > limit {
        out.push_str(&format!(
            "… {} more; narrow the query or raise limit.\n",
            hits.len() - limit
        ));
    }
    if !missing.is_empty() {
        for m in &missing {
            let near = doc.index.search.near(m);
            if near.is_empty() {
                out.push_str(&format!("\"{m}\" does not occur in the document.\n"));
            } else {
                out.push_str(&format!(
                    "\"{m}\" does not occur; similar words that do: {}.\n",
                    near.join(", ")
                ));
            }
        }
        out.push_str(
            "The index matches words, not meanings: try the document's own words (the map's key terms show them).\n",
        );
    }
    if !hits.is_empty() {
        let ids: Vec<String> = hits
            .iter()
            .take(3.min(limit))
            .map(|h| format!("p{}", h.passage + 1))
            .collect();
        out.push_str(&format!(
            "Read with doc_read target \"{}\" (each comes with the passage either side).",
            ids.join(",")
        ));
    }
    out
}

fn entry_matches(e: &Entry, stems: &HashSet<String>, text_hits: &HashSet<usize>) -> (usize, bool) {
    let mut n = 0;
    for w in content_words(&format!("{} {}", e.key, e.detail)) {
        if stems.contains(&w.stem) {
            n += 1;
        }
    }
    let in_hit = e.passages.iter().any(|p| text_hits.contains(p));
    (n, in_hit)
}

fn find_entries(
    doc: &Document,
    kind: &str,
    entries: &[Entry],
    query: Option<&str>,
    limit: usize,
) -> String {
    let mut out = String::new();
    let mut list: Vec<(usize, &Entry)> = Vec::new();
    match query {
        Some(q) => {
            let stems: HashSet<String> = content_words(q).into_iter().map(|w| w.stem).collect();
            let text_hits: HashSet<usize> = doc
                .index
                .search
                .query(q)
                .into_iter()
                .take(30)
                .map(|h| h.passage)
                .collect();
            let lower_q = q.to_lowercase();
            for e in entries {
                let key = e.key.to_lowercase();
                let exact = key.contains(&lower_q);
                let equal = key.trim() == lower_q.trim();
                let (n, in_hit) = entry_matches(e, &stems, &text_hits);
                if exact || n > 0 {
                    list.push((
                        if equal { 200 } else { 0 }
                            + if exact { 100 } else { 0 }
                            + n * 10
                            + usize::from(in_hit),
                        e,
                    ));
                }
            }
            // Nothing names the query: the entries in passages about it.
            let mut fallback = false;
            if list.is_empty() {
                for e in entries {
                    if entry_matches(e, &stems, &text_hits).1 {
                        list.push((1, e));
                    }
                }
                fallback = !list.is_empty();
            }
            list.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.passages[0].cmp(&b.1.passages[0])));
            out.push_str(&if fallback {
                format!(
                    "No {kind} entry is \"{q}\"; the {} {kind} entries in passages that mention it:\n",
                    list.len()
                )
            } else {
                format!(
                    "{} {kind} entries match \"{q}\"{}:\n",
                    list.len(),
                    if list.is_empty() { "" } else { ", best first" }
                )
            });
        }
        None => {
            list = entries.iter().map(|e| (0, e)).collect();
            out.push_str(&format!(
                "{} {kind} entries{}:\n",
                list.len(),
                if kind == "names" {
                    ", most mentioned first"
                } else {
                    ", in document order"
                }
            ));
        }
    }
    if entries.is_empty() {
        return format!(
            "The document has no {kind} the index could find. Try kind \"text\" with words you expect."
        );
    }
    for (_, e) in list.iter().take(limit) {
        let first = e.passages[0];
        let at = format!("p{} {}", first + 1, doc.passage_ref(first));
        let more = if e.passages.len() > 1 {
            let rest: Vec<String> = e.passages[1..]
                .iter()
                .take(4)
                .map(|p| format!("p{}", p + 1))
                .collect();
            let extra = e.passages.len() - 1 - rest.len();
            format!(
                "; also {}{}",
                rest.join(", "),
                if extra > 0 {
                    format!(" +{extra}")
                } else {
                    String::new()
                }
            )
        } else {
            String::new()
        };
        let line = match kind {
            "xrefs" => match e.target {
                Some(t) => format!(
                    "{} → p{} {} ({}); mentioned at {at}{more}\n    \"{}\"\n",
                    e.key,
                    t + 1,
                    doc.passage_ref(t),
                    clip(&doc.place(t), 50),
                    e.detail
                ),
                None => format!(
                    "{} → not found in this document; mentioned at {at}{more}\n    \"{}\"\n",
                    e.key, e.detail
                ),
            },
            "names" => format!("{} ({}) → {at}{more}\n", e.key, e.detail),
            "references" => format!("{at}  {}\n", e.key),
            _ => format!("{} → {at}{more}\n    {}\n", e.key, e.detail),
        };
        out.push_str(&line);
    }
    if list.len() > limit {
        out.push_str(&format!(
            "… {} more; add a query to narrow, or raise limit.\n",
            list.len() - limit
        ));
    }
    if let Some((_, e)) = list.first() {
        out.push_str(&format!(
            "Read with doc_read target \"p{}\".",
            e.target.unwrap_or(e.passages[0]) + 1
        ));
    }
    out
}

// ---------------------------------------------------------------- read

pub enum Target {
    Next,
    Items(Vec<Item>),
}

pub enum Item {
    Section(usize),
    /// Sections from one to another ("s2-s5"): every passage between.
    Sections(usize, usize),
    Passages(usize, usize),
}

pub fn parse_target(doc: &Document, target: &str) -> Result<Target, String> {
    let t = target.trim();
    if t.eq_ignore_ascii_case("next") {
        return Ok(Target::Next);
    }
    // Normalize spaces around hyphens/en-dashes so `"p12 - p15"` and
    // `"s2 - s5"` parse cleanly instead of splitting into invalid token `"-"`.
    let t = t
        .replace(" - ", "-")
        .replace(" – ", "-")
        .replace(" -", "-")
        .replace("- ", "-")
        .replace(" –", "-")
        .replace("– ", "-");
    let mut items = Vec::new();
    for part in t.split([',', ' ']).map(str::trim).filter(|p| !p.is_empty()) {
        let lower = part.to_lowercase();
        if lower.starts_with('p')
            || lower.chars().next().is_some_and(|c| c.is_ascii_digit())
                && !lower.contains('.')
                && lower.contains('-')
        {
            let num = |s: &str| -> Result<usize, String> {
                s.trim()
                    .trim_start_matches(['p', 'P'])
                    .parse::<usize>()
                    .ok()
                    .filter(|n| *n >= 1 && *n <= doc.passages.len())
                    .map(|n| n - 1)
                    .ok_or_else(|| {
                        format!(
                            "\"{part}\" is not a passage; passages are p1 to p{}.",
                            doc.passages.len()
                        )
                    })
            };
            match lower.split_once(['-', '–']) {
                Some((a, b)) => {
                    let (a, b) = (num(a)?, num(b)?);
                    items.push(Item::Passages(a.min(b), a.max(b)));
                }
                None => {
                    let a = num(&lower)?;
                    items.push(Item::Passages(a, a));
                }
            }
        } else if let Some((a, b)) = part
            .split_once(['-', '–'])
            .and_then(|(a, b)| Some((doc.section_by_id(a.trim())?, doc.section_by_id(b.trim())?)))
        {
            let (ra, rb) = (&doc.sections[a].passages, &doc.sections[b].passages);
            let start = ra.start.min(rb.start);
            let end = ra.end.max(rb.end);
            if start < end {
                items.push(Item::Sections(start, end - 1));
            }
        } else {
            match doc.section_by_id(part) {
                Some(s) => items.push(Item::Section(s)),
                None => {
                    return Err(format!(
                        "There is no section \"{part}\". Section ids look like s2 or s2.1 (see doc_open); passages like p12."
                    ))
                }
            }
        }
    }
    if items.is_empty() {
        return Err("Give a target: a section (\"s2.1\") or sections (\"s2-s5\"), passages (\"p12,p40\" or \"p12-p15\"), or \"next\".".into());
    }
    Ok(Target::Items(items))
}

/// Read `target`. `cursor` is the last passage read in this document, which
/// `next` continues from; it is updated.
pub fn read(
    doc: &Document,
    target: &str,
    context: usize,
    max_tokens: usize,
    cursor: &mut Option<usize>,
) -> String {
    let budget = max_tokens.clamp(READ_MIN, READ_MAX);
    let parsed = match parse_target(doc, target) {
        Ok(t) => t,
        Err(e) => return e,
    };
    // Each run is (first, last, scope_end): passages to read, and where the
    // unit being read ends (for "continues").
    let mut runs: Vec<(usize, usize)> = Vec::new();
    let mut scope_end: Option<usize> = None;
    match parsed {
        Target::Next => {
            let start = cursor.map(|c| c + 1).unwrap_or(0);
            if start >= doc.passages.len() {
                return "That was the end of the document. Read any section or passage by id."
                    .to_string();
            }
            let sec = &doc.sections[doc.passages[start].section];
            let mut end = own_end(doc, sec, start);
            // Whole sections that follow, while they fit: reading a document
            // through takes as few calls as the budget allows.
            let mut total: usize = doc.passages[start..=end].iter().map(|p| p.tokens).sum();
            while end + 1 < doc.passages.len() {
                let ns = &doc.sections[doc.passages[end + 1].section];
                let nend = own_end(doc, ns, end + 1);
                let more: usize = doc.passages[end + 1..=nend].iter().map(|p| p.tokens).sum();
                if total + more > budget {
                    break;
                }
                total += more;
                end = nend;
            }
            runs.push((start, end));
            scope_end = Some(end);
        }
        Target::Items(items) => {
            for it in items {
                match it {
                    Item::Section(s) => {
                        let r = doc.sections[s].passages.clone();
                        if r.is_empty() {
                            continue;
                        }
                        runs.push((r.start, r.end - 1));
                        if scope_end.is_none() {
                            scope_end = Some(r.end - 1);
                        }
                    }
                    Item::Sections(a, b) => {
                        runs.push((a, b));
                        if scope_end.is_none() {
                            scope_end = Some(b);
                        }
                    }
                    Item::Passages(a, b) => {
                        let a = a.saturating_sub(context);
                        let b = (b + context).min(doc.passages.len() - 1);
                        runs.push((a, b));
                    }
                }
            }
            runs.sort();
            let mut merged: Vec<(usize, usize)> = Vec::new();
            for (a, b) in runs {
                match merged.last_mut() {
                    Some(last) if a <= last.1 + 1 => last.1 = last.1.max(b),
                    _ => merged.push((a, b)),
                }
            }
            runs = merged;
        }
    }
    if runs.is_empty() {
        return "That section has no text.".to_string();
    }

    let mut out = String::new();
    let mut used = 0usize;
    let mut last_read: Option<usize> = None;
    let mut first_read: Option<usize> = None;
    let mut stopped_early = false;
    let mut last_section = usize::MAX;
    'runs: for (ri, (a, b)) in runs.iter().enumerate() {
        if ri > 0 {
            out.push_str("\n[…]\n\n");
        }
        for i in *a..=*b {
            let p = &doc.passages[i];
            if used > 0 && used + p.tokens > budget {
                stopped_early = true;
                break 'runs;
            }
            used += p.tokens;
            let mut label = format!("p{}", i + 1);
            let pr = doc.passage_ref(i);
            if !pr.is_empty() {
                label.push_str(&format!(" · {pr}"));
            }
            if p.section != last_section {
                label.push_str(&format!(" · {}", clip(&doc.place(i), 70)));
                last_section = p.section;
            }
            out.push_str(&format!("[{label}]\n{}\n\n", p.md.trim()));
            first_read.get_or_insert(i);
            last_read = Some(i);
        }
    }
    let last = last_read.expect("at least one passage is always read");
    *cursor = Some(last);

    // Where the reader is now, and what comes next.
    let units: Vec<usize> = reading_units(doc);
    let sec_idx = doc.passages[last].section;
    let k = units.iter().position(|u| *u == sec_idx).map(|k| k + 1);
    let sec = &doc.sections[sec_idx];
    let first = first_read.unwrap_or(last);
    let span = if first == last {
        format!("p{}", last + 1)
    } else {
        format!("p{}–p{}", first + 1, last + 1)
    };
    let mut tail = format!("— Read {span} (~{} tokens)", tokens_label(used));
    if let Some(k) = k {
        tail.push_str(&format!(
            "; now in §{} ({} of {} sections with text)",
            &sec.id[1..],
            k,
            units.len()
        ));
    }
    tail.push('.');
    let next = last + 1;
    if next >= doc.passages.len() {
        tail.push_str(" That is the end of the document.");
    } else if stopped_early || scope_end.is_some_and(|e| last < e) {
        let rest_end = scope_end.unwrap_or(own_end(doc, sec, next));
        let rest: usize = doc.passages[next..=rest_end.max(next)]
            .iter()
            .map(|p| p.tokens)
            .sum();
        tail.push_str(&format!(
            " The budget ran out: ~{} tokens of what you asked for remain (p{}–p{}); doc_read target \"next\" continues.",
            tokens_label(rest),
            next + 1,
            rest_end + 1
        ));
    } else {
        let ns_idx = doc.passages[next].section;
        let ns = &doc.sections[ns_idx];
        let nend = own_end(doc, ns, next);
        let ntok: usize = doc.passages[next..=nend].iter().map(|p| p.tokens).sum();
        if ns_idx == sec_idx {
            tail.push_str(&format!(
                " Next: the rest of §{} (~{} tokens): doc_read target \"next\".",
                &ns.id[1..],
                tokens_label(ntok)
            ));
        } else {
            tail.push_str(&format!(
                " Next: §{} {} (~{} tokens): doc_read target \"next\".",
                &ns.id[1..],
                clip(&doc.display_title(ns), 60),
                tokens_label(ntok)
            ));
        }
    }
    out.push_str(&tail);
    out
}

/// The last passage of the run that `next` reads from `start`: the rest of
/// the section's own text (not its subsections).
fn own_end(doc: &Document, sec: &Section, start: usize) -> usize {
    let mut end = start;
    while end + 1 < sec.passages.end && doc.passages[end + 1].section == doc.passages[start].section
    {
        end += 1;
    }
    end
}

/// Sections that hold passages of their own, in reading order.
fn reading_units(doc: &Document) -> Vec<usize> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for p in &doc.passages {
        if seen.insert(p.section) {
            out.push(p.section);
        }
    }
    out
}
