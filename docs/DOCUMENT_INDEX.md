# Document index: one way to read any long document

Status: **design, with a prototype** (`plugins/kitty-docindex/`), also built into
kitty-tools behind a switch that is off (see "Fourth round"). Written 2026-12-14 for BigTinyV3.
Replaces the "quick and deep modes" idea in `tools-todo.md` ("Reading budgets").
Writing (drafts by section, Word export, Office files in place) is
`docs/DOCUMENT_WRITING.md`, on the same map and ids.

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
Plain text is split at blank lines only, with no Markdown read into it.

Then a structure pass (`structure.rs`) decides which blocks are headings, from
the document's own evidence. It adapts the PDF remediator's heading model
(`remediator/stages/heading_model.py`, `repair_headings.py`,
`front_matter.py`) without the parts that need a model, a page image or the
type itself:

- **Not headings:** a line with a URL or an e-mail address, a field or caption
  label ("Figure 3", "Definition:"), a sentence of prose, and a figure's own
  labels (no real words, the same text three times, or a stack of mostly
  one- and two-word "headings" with nothing between them). A running head is a
  line that, digits aside, opens or closes two pages or more.
- **A printed table of contents** (everything under a "Contents" heading up to
  the first paragraph of prose, and any dense run of numbered entries) is kept
  as text, out of the tree.
- **The numbering scheme:** "2.3", "IV.", "A.1", "Appendix B", "Part 2",
  "Chapter 3", "Schedule 4", "Section 5". A numbered line, or a numbered
  lead-in at the head of a paragraph ("2.1 Unsupervised Feature-based
  Approaches Learning widely…", "2. Grant of Copyright License. Subject to…"),
  becomes a heading only when its number **continues** the numbers the
  document's headings already carry: the parent ("2" for "2.3") or an adjacent
  sibling. A numbered list item begins the same way, and the sequence is what
  tells them apart. A scheme no heading carries (an Act whose section titles
  are set as body lines, a licence in plain text) is counted from its longest
  run of lines numbered 1, 2, 3. A number is used once; chapters restart in
  each part; when one number comes twice on a page, the later line is the
  heading (a running head sits above it).
- **Levels** come from the numbering: part, then chapter, then the depth of
  the number. In a numbered document an unnumbered heading survives only as a
  standard section name (Abstract, References) or the title.
- **Split headings** are joined: "PART 2" over "GENERAL PROCESSING", and a
  title set on two lines when one line cannot stand alone.

The remediator's best evidence for a run-in heading is bold type, which the
layout extraction does not record (pdf-extract does not hand the font to its
output device); without it, a lead-in is split only when its number continues
the sequence.

### 3. Sections

**Author headings first.** Markdown headings (from Word styles, PDF type sizes
and verified bookmarks, slide titles) form the section tree. One heading over
everything is the document's title: it heads the map, and its line belongs to
no section (so in a draft, `s1` is the first `##` heading).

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
`next` reads the rest of the current section and then as many whole sections
as fit the budget, so a long document takes as few calls as the budget allows.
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
long Markdown docs. Public documents follow in the second round below.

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
  generated title of an opening section repeated the document's title words
  (fixed 2026-12-15: the title line is no longer part of the opening).

### Second round: public documents (2026-12-14)

Five public documents, chosen for the shapes the first round did not cover: a
two-column paper (BERT, NAACL 2019, 16 pages), a long report with charts and
boxes (the Federal Reserve's June 2025 Monetary Policy Report, 81 pages), an
Act of Parliament (the UK Data Protection Act 2018, 354 pages), and two
licences in plain text (Apache 2.0, CC BY 4.0).

The first build exposed the structure problems the pass above now handles:

| Document | Before | After |
|---|---|---|
| BERT | 66 sections; diagram labels ("Tok", "E1 EN E[") as headings; "3.1", "4", "4.2", "5", "A.2"… left as plain lines; "2.1", "5.3", "C.1" run into their paragraphs | 32 sections, 26 of them the paper's own: §1–6 with every subsection, References, Appendices A and B with A.2–A.5 and B.1 |
| Monetary Policy Report | cover lines as headings; "Recent Economic and Financial" / "Developments" split | Part 1's title one heading, its stack of section headings kept |
| UK DPA 2018 | the 15-page contents read as structure; 355 of 396 sections generated; 21 of 271 cross-references resolved | Parts → Chapters → numbered sections (1 Overview … 215), contents kept as text; 296 of 449 cross-references resolved |
| Apache 2.0 | 2 passages; the indented text read as one Markdown list | 9 numbered sections, run-in titles split |
| CC BY 4.0 | "Section 1 – Definitions." not recognised; 2 glossary entries | Sections 1–8; 12 glossary entries from unquoted "X means …" definitions |

- **Known-answer lookups** all land first after three ranking fixes: a passage
  that is mostly figures (a chart's axis labels) scores at most half; the
  opening passage of a section whose author's title carries every query word
  scores triple ("right of access" → §45 *Right of access by the data
  subject*, §94 *Right of access*); a glossary key equal to the query ranks
  first ("personal data" → s. 3(2) of the Act). The others: the May
  unemployment rate in the Fed report, BERT's test F1 and its 80/10/10
  masking, the Act's maximum penalty (§157), Apache's patent-litigation
  termination (§3).
- **Reading through.** CC BY reads in 3 calls at the default budget; the
  354-page Act in 78 (28 at 8,000 tokens). The labels add about 5% to the
  text.
- **TextTiling is unchanged** on the first round's Markdown (56–64% exact
  boundaries); the evaluation now feeds its stripped Markdown as Markdown.
- **Cost.** 0.5 s for BERT, 1.2 s for the Fed report, 3.8 s for the Act.
- **Known gaps.** BERT's title still splits over two headings, and
  "2.3 Transfer Learning from Supervised Data" carries words from the other
  column; "A.1" and "C.1" still run into their paragraphs. The Act's cover keeps "CHAPTER 12" (its chapter number in the
  statute book) as a heading. The Fed report's figure "Box 1—continued" lines
  are headings. A one-word definition ("You means …") is missed.

### Third round: a real model (2026-12-14)

Qwen4 35B (`qwen4-35b-a3b`, thinking effort high) through the installed
engine (API 2), as the Harness app, with the index served as a stdio MCP
server registered for the test and removed after. Each question got a fresh
session with `tool_allow` set to one arm's tools and memory off. Fifteen
questions over the five documents: twelve lookups and three that need the
structure (every Part 3 section that draws the higher maximum penalty, with
titles; three averages from BERT's flattened GLUE table; a summary of the Fed
report's Box 1). The baseline arm had today's readers (`lean_pdf_read_text`,
`lean_file_read`, `lean_doc_search`, `lean_doc_read_chunk`).

| | Index tools | Today's readers |
|---|---|---|
| Correct | 15 / 15 | 15 / 15 in substance; the penalty list wrote £20m for the Act's €20 million and dropped "(1)" from ss. 38 and 39 |
| Calls | 46, none failed | 27 |
| Input tokens | 176k | 369k |
| Tool output | 162k chars | 944k chars (the engine clips a long read) |
| Wall time | 116 s | 207 s |

- **Every answer named its place:** section and printed page for the PDFs,
  section and passage for plain text. The model used the map as intended: the
  Part 3 penalty list took the titles from the map of Part 3, and the Box 1
  summary read three sections in one call.
- **What the first run exposed, now fixed:**
  - The model often passes a bare file name. It was resolved against the
    engine's working folder (`C:\Program Files\Kitty`), and the error's hint
    listed three cache folders and not the session's folder, so 23 of 55 calls
    failed. A relative name is now looked for in the readable folders (and
    matched against open documents), and kitty-doc's hint lists the session's
    own grants first.
  - In plain text the model cited passage `p6` as "page 6". Pages are now
    written out ("page 41", not "p. 41"), and the map of an unpaged document
    says its `p` ids are passages.
  - It asked for `s2-s9`; a run of sections is now a target.
- **The lookups do not separate the arms.** A reader with a query parameter
  finds a definition or a figure as well as the index does, at about twice the
  tokens. Where the index should matter more is a document past the context
  window read in full, or a question that needs the outline; three questions
  are too few to show that.

### Fourth round: in Kitty's own tools (2026-12-29)

`doc_open`, `doc_find` and `doc_read` were built into kitty-tools, and a long scraped page is saved whole for
them (`DOCUMENT_INDEX_PLAN.md`, phases 1 and 2). Mistral 5 Nano, thinking high, six questions that give their own
web addresses, three runs each with the tools off and on, answers graded blind by Sonnet
(`evals/harness_tune/doc_index_*.py`, `runs/doc_index/`).

| Mean of 18 runs | Off | On |
|---|---|---|
| Required facts right | 94.3% | 95.7% |
| Grade, out of 10 | 8.1 | 8.3 |
| Claims the page does not support, all runs | 7 | 12 |
| Input tokens | 628K | 962K |
| Tool calls | 26 | 38 |
| Seconds | 46 | 53 |
| Cost | 0.9 cents | 1.1 cents |

Input tokens by question:

| Question | Off | On | Change |
|---|---|---|---|
| Whole essay, 27k tokens | 425K | 254K | -40% |
| PostgreSQL release notes, seven facts | 172K | 120K | -30% |
| NIST PDF, exact limits | 256K | 294K | +15% |
| curl manual, options by version | 403K | 482K | +20% |
| restic and Borg compared | 297K | 421K | +42% |
| Three EU laws compared | 2,216K | 4,201K | +90% |

**Left off** (`KITTY_DOCINDEX_ENABLED`). The rule was answers at least as correct and 15% less input, or clearly
better answers at a similar cost. The answers were about equal and the input rose. Most of the rise is the EU
question, whose runs vary widely, and one of its three "on" runs never read with the new tools; without it the two
versions are level (311K and 314K). Three runs a question cannot settle a small difference, but the 15% saving is
not there.

- 10 of 18 runs read with the new tools, though every run was told of them. The restic and Borg runs never did.
- They were used beside the older readers, not instead of them: NIST runs opened the map and also read the PDF's own
  outline and pages. More, smaller calls mean more steps, and each step sends the conversation again.
- They helped where one document had to be read through: the map, then `next` to the end, in fewer steps.
- Repeat scrapes of one page fell from 89 to 49.

Phase 3 (the outline in the scrape reply) is not built: it needed the tools to be used well. A next try would be to
replace the older readers' overlapping parts for long documents, not add to them.

## Later, if it holds up

- Move the converter and index into `kitty-doc`; Bacon switches to it.
- Replace `lean_pdf_read_text`, `lean_word_read_text`, `lean_file_read` (for long
  files), `lean_doc_read_chunk` and `lean_doc_search` with the three tools in
  `kitty-tools`, and have kitty-web's scrape hand back a `document_id` for a
  downloaded document or a long page.
- A semantic layer from passage embeddings, when the embedding model is present.
- Folder scope: `doc_find` across several open documents.
- Spreadsheets as their own shape: sheets, header rows, named ranges.
