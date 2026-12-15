# Document index: one way to read any long document

Status: **design, with a prototype** (`plugins/kitty-docindex/`, a standalone
MCP server not yet bundled or registered). Written 2026-12-14 for BigTinyV3.
Replaces the "quick and deep modes" idea in `tools-todo.md` ("Reading budgets").

## The problem

Knowledge workers hand the model long PDFs, Word files and decks, and today it
reads them the way a person reads a book with no contents page or index:

- `lean_pdf_read_text` returns pages from the top: 15 pages of a paper is about
  43k characters (~10.7k tokens), in the shattered line-per-line form the PDF
  draws, with running heads and page numbers repeated on every page.
- `lean_doc_search` and the query filters match keywords and return **whole
  pages** (~6k tokens a hit), so finding one fact costs as much as reading.
- A PDF without bookmarks has no outline at all, so the model cannot see where
  anything is before it starts reading.

A ~35B model does best when it is handed exactly the right material. Paging
from the top spends its context on the wrong pages and its attention on
furniture. A frontier model copes; a small one answers from whatever it
happened to read first.

## The idea

Build, deterministically and once per document, what a good reference book
has: a **contents page** (the map), an **index** (terms, names, numbers, tables
and figures, pointing at passages), and **numbered passages** small enough to
quote. Then every kind of reading is the same three moves:

1. **Look at the map** (`doc_open`).
2. **Find** where something is (`doc_find`), which returns pointers, not text.
3. **Read** the passages, sections or the next part (`doc_read`), with some
   context and always labelled with page and section.

There is no quick/deep split for anyone to choose. A lookup is map → find →
read one passage. Thorough reading is map → read section after section, which
works because every section is sized to fit one read. Anything in between is
the model deciding how far to go.

No model runs anywhere in the build. The same file always gives the same index,
which makes it cacheable, testable and explainable.

## Pipeline

### 1. Convert to labelled Markdown

Every format becomes Markdown in **pages** (a PDF page, a slide, or one page for
a flowing document), so passages can carry a location:

| Format | Converter | Location |
|---|---|---|
| PDF | Bacon's layout-aware converter, ported (below) | page, and the printed page label when readable |
| Word `.docx` | `kitty_doc::docx::markdown` | heading path (no pages in the file) |
| OpenDocument `.odt` | `kitty_doc::office::odt` | heading path |
| PowerPoint `.pptx` | `kitty_doc::office::pptx` | slide |
| Markdown, text | as is | heading path, line |

**The PDF converter** is Bacon's `import/pdf.rs` and `import/pdf_layout.rs`,
which use `kitty_doc::tools::pdf_layout`'s line geometry to rebuild paragraphs
(spacing, indent, size change, sentence-final short line), headings (type size,
verified bookmarks, standalone capitals), remove running heads, footers and page
numbers (same text at the same place on three nearby pages), read two columns in
order only when the gutter is clear, rejoin hyphenated words against the
document's own vocabulary and an en-US dictionary, and mark scanned pages and
pages whose font has no character map. Its one Bacon dependency, the
spellchecker, becomes the same bundled SCOWL dictionary (MIT/BSD) read by
`spellbook`. In the prototype it is a copy; when this ships it moves into
`kitty-doc` and Bacon switches to it (after BigTinyV3 is final).

Spreadsheets and web pages come later: a sheet is a table to query rather than
prose to read, and kitty-web can reuse the same index for long scraped pages.

### 2. Blocks

The Markdown is split into blocks: a heading, a paragraph, a list, a table, a
code block. Each keeps its page. Blocks are what everything else is built from;
nothing ever splits inside one except a paragraph far over the passage size.

### 3. Sections

**Author headings first.** Markdown headings (from Word styles, PDF type sizes
and verified bookmarks, slide titles) form the section tree.

**Generated sections where there are none.** A document with no headings, or a
section far longer than one read, is divided by **TextTiling** (Hearst, 1994–97):

1. Words are lower-cased, stop words dropped, the rest stemmed (Snowball).
2. At every paragraph boundary, the vocabulary of a window of text before it is
   compared with a window after it (cosine of term counts).
3. The similarity curve is smoothed. A topic change shows as a valley; each
   valley is scored by its **depth** (how far it falls below the nearest peaks on
   both sides).
4. Boundaries are the valleys deeper than `mean − σ/2`, then adjusted to the
   size rules below.

Run with a wide window it finds the large parts of a long document; run again
inside each part with a narrow window it finds the topics, giving a two-level
outline. When the embedding model is on disk, the same valley-finding can later
use passage embeddings instead of word counts, which catches paraphrased topic
changes; the word version never needs it.

**Size rules**, so section-by-section reading always works:

- A **readable section** is at most `SECTION_MAX` (~2,500 tokens). A longer one is
  split at its deepest valley, recursively; author sections that are too long get
  generated subsections.
- A generated section is at least `SECTION_MIN` (~300 tokens); a boundary that
  would make a smaller one is dropped.
- Tiny author sections stay in the map, but a read of their parent returns them
  together.

**Labels.** Each section gets, deterministically:

- its **distinctive terms**: frequent in the section, rare in the rest of the
  document (TF-IDF with sections as the documents), shown in their commonest
  written form, single words and two-word phrases;
- its **central sentence**: the sentence whose terms best represent the section
  (the scoring Word's AutoSummarize used), cut to about 160 characters.

A generated section's title is its terms, and it is marked `generated`, so the
model never quotes it as the author's heading.

### 4. Passages

Blocks are packed into passages of about 1,200 characters (at most 2,000), on
block boundaries, **never across a section boundary**. Each has a stable id
(`p17`), its page or page range, and its section. Ids are positional, so the
same file always gives the same ids, and a citation like "p. 34, §3.2" is exact.

### 5. Indexes

All built from the passages:

| Index | What it holds | Built from |
|---|---|---|
| Text | every term (stemmed words and adjacent pairs) → passages | BM25 over passages |
| Glossary | defined terms (`"X" means`, `(the "X")`, `hereinafter`), acronyms with their expansions | patterns; an acronym matched against the initials of the words before it |
| Numbers | money, percentages, quantities with units, each with a few words of context | patterns |
| Dates | full dates, month-year, quarters, fiscal years | patterns |
| Names | capitalised multi-word names used at least twice, not at a sentence start | heuristic |
| Objects | tables, figures (captions), footnotes, the reference list | Markdown tables, caption lines, headings |
| Cross-references | "see Section 4.2", "Table 3", "Figure 2" | patterns, linked to the object or section they name |

Paraphrase is the known gap: "risks" will not find "exposures". The map's
distinctive terms show the model the document's own vocabulary, and a semantic
layer (passage embeddings, when present) is the later fix. The index works
without it.

## Tools

Three tools. Results are **plain text written for the model**, not JSON: the
tools review found JSON-escaped Markdown costs tokens and reads badly.

### `doc_open { path, section?, depth? }`

The document card and the map, within ~1,500 tokens:

```
Document d7f3a2 · "Annual Report 2025" · PDF, 142 pages, ~96k tokens
Sections: 9 by the author, 31 generated inside long ones · Scanned pages: 118–120 (no text)
Index: 14 tables, 6 figures, 38 defined terms, 212 figures with units, 77 dates

s1   Chairman's letter                     pp. 2–4     2.1k
s2   Strategic report                      pp. 5–40   24k
  s2.1  Market overview                    pp. 5–11    5.2k   demand, tariffs, steel prices
  s2.2  [generated] pricing, contracts…   pp. 11–14   2.3k   "Long-term contracts now cover…"
...
Next: doc_find for something specific, or doc_read s1 to start reading.
```

A long map shows the top levels and how many sections each hides;
`section: "s2"` expands one.

### `doc_find { document_id, query?, kind? }`

Pointers, never passages:

```
6 hits for "termination fee" (text):
p88  p. 41  §7.3 Termination          "…a termination fee of $12.5 million payable if…"
p90  p. 42  §7.3 Termination          "…the Termination Fee shall not exceed…"
...
Read them with doc_read p88,p90 (add context: 1 for the paragraphs around them).
```

`kind` is `text` (default), `terms` (glossary and acronyms), `numbers`, `dates`,
`names`, `tables`, `figures`, `footnotes`, `references` or `xrefs`. With a
`kind` and a query, the kind is filtered by the query; with a `kind` alone it
lists them.

### `doc_read { document_id, target, context?, max_tokens? }`

`target` is a section (`s2.1`), passages (`p88,p90` or `p88-p92`) or `next`
(continue after the last read). Returns the text with a label before each
passage, `context` passages either side of a passage target, up to `max_tokens`
(default 3,000, ceiling 8,000), and always ends with where it is:

```
[p88 · p. 41 · §7.3 Termination]
…
— Section 7.3 of 12 (part 2 of 2). Next: s7.4 "Remedies" (~1.9k tokens): doc_read next
```

Reading a whole document is `doc_read s1`, then `doc_read next` until the end.
The cursor is stored per document in the server and also printed in every
result, so a model that wanders off can always return by id.

## What stays the engine's job

Walking a 96k-token document section by section fills any context. Clearing old
tool results and keeping the model's notes in their place is the engine's job
(BigTinyV3 suggestion 3), not the reader's. The index makes the walk orderly
and every step small; it does not make a long document short.

## Caching

The index is keyed by the file's `(path, length, mtime)`, like `doc_store`, so
an unchanged file keeps its `document_id` and an edited one is rebuilt. The
prototype holds indexes in memory for the server's life; the shipped version
writes them beside `doc_store`'s extractions.

## Prototype and how it is judged

`plugins/kitty-docindex/` builds the three tools above as a standalone MCP
server, plus a CLI (`kitty-docindex inspect <file>`) that prints the card, the
map and index statistics, and writes the full index as JSON, for checking the
build without a model.

Judged on 3–4 real documents (a scholarly paper, a long report, a two-column
document, one with tables, one Word file with no headings):

1. **Map quality**: generated sections against the author's real headings where
   they exist (boundary agreement), and whether labels name the topic.
2. **Index noise**: what fraction of glossary, name and number entries are junk.
3. **Lookups**: a dozen known-answer questions, counting tool calls and tokens to
   the passage that answers each.
4. **A walk**: one whole-document task done by reading section by section.
5. **Build cost**: time and memory for a 150-page PDF.

### First results (2026-12-14)

Only on documents already on this machine: one scholarly PDF (a 21-page
humanities book chapter from a repository, no bookmarks) and the repo's own
long Markdown docs. Public test PDFs (two-column, a long report with tables, a
contract) are still to come.

- **Generated sections follow the argument.** In the chapter, which has no
  internal headings, the 13 generated sections track its movement (Winterson,
  Carter's Evelyn and Leilah, then *House of Leaves*' Navidson, Truant and
  Pelafina), each 400–900 tokens, plus the recovered "Conclusion" and
  "Bibliography".
- **Boundary accuracy, headings stripped.** Four Markdown docs had their
  headings removed and the generated boundaries compared with where the
  headings were (`tiling_eval.py`, kept outside the repo). 56–64% of the
  generated boundaries fall exactly on a real heading, against 35–41% for the
  same number of evenly spaced cuts; on `ANDROID.md`, 83% of the top-level
  headings are found exactly (17% for even spacing).
- **Cover sheets and unstyled headings needed rules.** A repository cover page
  came out as seven headings, the last swallowing the article; a page that is
  nearly all headings is now read as text, and a heading with a URL is not a
  heading. Plain lines such as "Bibliography:" and "Conclusion" are promoted to
  headings.
- **Lookups.** `doc_find` puts the right passages first for names and for
  topic words ("keyring mock", "abject mother"), with snippets good enough to
  choose from. Pattern indexes needed tightening: quotations in brackets were
  read as defined terms, and names broke at initials ("Mark Z. Danielewski")
  and possessives.
- **Cost.** The three tool definitions are ~740 tokens; a map is under ~1,500;
  building the index for the 21-page PDF takes 0.3 s.
- **Known gaps.** PDF footnote markers come through as bare numbers between
  paragraphs; a wrapped reference-list entry counts as two references; the
  generated title of an opening section repeats the document's title words.

## Later, if it holds up

- Move the converter and index into `kitty-doc`; Bacon switches to it.
- Replace `lean_pdf_read_text`, `lean_word_read_text`, `lean_file_read` (for long
  files), `lean_doc_read_chunk` and `lean_doc_search` with the three tools in
  `kitty-tools`, and have kitty-web's scrape hand back a `document_id` for a
  downloaded document or a long page.
- A semantic layer from passage embeddings, when the embedding model is present.
- Folder scope: `doc_find` across several open documents.
- Spreadsheets as their own shape: sheets, header rows, named ranges.
