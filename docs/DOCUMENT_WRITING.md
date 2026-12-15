# Writing documents: drafts by section, Office files in place

Status: design, with phase 1 prototyped in `plugins/kitty-docindex` (not
bundled, not registered). It extends the document index
(`docs/DOCUMENT_INDEX.md`), whose map and section ids it reuses.

## The problem

A model's output tokens are the slowest and dearest it spends, and today's
tools make it spend them on the same text more than once:

- **Whole documents as arguments.** `lean_file_write` and
  `lean_word_write_doc` take the full text. A Word file can only be created or
  appended to, so changing one paragraph of a report means reading it back and
  writing all of it again.
- **Edits that need exact text.** `lean_file_replace_str` works only when the
  model reproduces the old text exactly; small models miss on whitespace and
  fall back to rewriting the file.
- **The text stays in the conversation.** A 5k-token report written as a tool
  argument is sent again with every later step of the turn and every later
  turn. Compaction shortens old tool results, never arguments.
- **The reply repeats the document**, and a model that wants Markdown and Word
  writes the text twice.

Excel and OpenDocument files can only be read.

## The design

Two paths, one set of tools. Both address a document by the ids `doc_open`
shows, and every write returns the updated outline, never the text.

### Path 1: new documents, drafted in Markdown (most of the time)

Bacon's pattern: the document is Markdown, and Word (or PDF) is an export
with no model in it, so the same draft always gives the same file.

- **`doc_write`** writes one section of a Markdown (or plain-text) draft:
  add to the end (or start) of `s3`'s own text (`end of s3`), replace `s3`,
  insert a new section before or after it, or add at the start or end; empty
  text deletes. A call carries only the new text. A draft's `#` line is its title, `##`
  headings are its sections and `###` their subsections, so the ids follow
  the headings the model wrote.
- **Outline first.** The first call can be the headings alone; the model then
  fills one section per call. An interrupted task leaves the finished
  sections on disk, and a revision costs one section, not the document.
- **`doc_export`** turns the draft into Word with kitty-doc's writer (the one
  Bacon's Word export uses), with no text in the call. Pure Rust, so it works
  on Android too. PDF export later follows Bacon: the draft is laid out for
  print in a Kitty webview and WebView2's `PrintToPdf` writes it, so Kitty
  runs that tool itself, the way it runs the SSH tools (Windows first).
- **The exported file is not overwritten behind the user's back.** Kitty
  records the fingerprint of each file it exports. While the file is
  unchanged, edits go to the draft and it is exported again; once someone
  changes the file, it becomes the document and edits go to it directly
  (path 2). Phase 1 keeps the record for the server's life and refuses to
  overwrite a file it did not write unless asked.

### Path 2: existing Office and OpenDocument files, edited in place

The same addressing: `doc_open` maps the file, and an edit names an id and
carries only the new part. Everything else in the file is copied byte for
byte: headers, footers, images, comments, numbering definitions, styles and
other parts of the package.

- **Word (.docx).** `doc_write` replaces a section or paragraph run, inserts
  after one, or deletes. New paragraphs take the paragraph properties (style,
  list membership) of the ones they replace, so the document keeps its look.
  Edits can be written as **tracked changes** (`w:ins` / `w:del` by "Kitty"),
  so the person accepts or rejects them in Word; the default for a file Kitty
  did not create. Inline formatting inside a rewritten paragraph is lost for
  that paragraph only.
- **Excel (.xlsx).** `doc_cells` sets a range of values or formulas, or
  appends rows, by sheet and range. Cell styles are kept; formulas lose their
  cached values and the workbook is marked to recalculate on open
  (`fullCalcOnLoad`). Values are written as inline strings, so the shared
  string table is untouched. Binary `.xls` cannot be edited in place; the tool
  says so and offers a converted copy.
- **ODT / ODS.** The same section and cell edits on `content.xml`
  (`text:h` / `text:p`, `table:table-row` with repeated cells expanded only
  where written). Tracked changes in ODT come later.
- **Safety.** Every edit is written to a temporary file that replaces the
  original only after the result reopens cleanly. An edit whose range cuts
  partway into a table, a content control, a field or a tracked change is
  refused rather than guessed at.

### Tools

Kept few, for small models:

| Tool | Does |
|---|---|
| `doc_open`, `doc_find`, `doc_read` | as now: map, locate, read |
| `doc_write` | write or edit a section of a draft, Word or ODT file |
| `doc_cells` | write cells in a workbook (phase 3) |
| `doc_export` | draft → Word (phase 1), PDF (phase 4) |

### Engine (BigTinyV3, later)

Once a write succeeds, the engine can keep only a note of its argument in the
history ("wrote s3, 1.2k tokens, to report.md; doc_read to see it"). It is
cache-safe because it happens before that message is ever sent again (see
`BigTinyV2/prompt_determinism.md`). Tools opt in with an annotation, so
nothing changes for other apps.

## How a section maps to the file

The ids come from the index, so they are the ones `doc_open` shows, including
generated sections in a long stretch without headings. For a flowing document
(Markdown, text) each block keeps the byte range of the source it came from,
and a section's range is the union of its own blocks and its subsections'. A
write replaces exactly that range in the file as read (line endings kept as
the file has them). If the structure pass split or merged blocks so that two
sibling sections' ranges overlap, the write is refused with the outline,
rather than guessed.

Replacing `s3` with text that starts with a heading replaces the whole
section, heading included, subsections too; text without a heading replaces
only the section's own text under its heading, and its subsections stay.
Empty text deletes the section. A draft's `# Title` line is the document's
title, not a section, so `s1` is the first `##` heading.

**Writes queue.** A model often sends several edits in one step, and the
engine runs them together. Each write reads the file as the one before left
it; without that, the second write starts from the original and erases the
first (the first model run lost a paragraph exactly so). Ids given in one
step refer to the outline the model saw, so an edit that adds or removes a
heading can shift the ids a later edit in the same step names; every result
shows the current outline.

**New files need a full path.** One stdio server serves every chat of an
app, and a tool call does not say which chat it comes from, so the server
cannot know which folder a bare `briefing.md` belongs in (the engine's grants
file is the union of every chat's folders, and the search cache). A relative
export path means beside the draft. The engine should send the session's
folder with each call (MCP `_meta`); that is a BigTinyV3 item, with the
argument notes below.

## Phases

1. **Markdown drafts by section, and Word export.** `doc_write` on `.md` and
   `.txt`, `doc_export` to `.docx`. Measured against today's tools with Qwen4
   35B: output and input tokens, time, and unchanged sections staying
   byte-identical.
2. **Word in place**, with tracked changes. Tested on files from Word,
   LibreOffice and Google Docs before it is trusted: fields, content controls,
   lists continuing across sections and tables are where careless edits break
   a file.
3. **Excel cells.**
4. **ODT and ODS in place; PDF export.**
5. **Engine argument notes** (BigTinyV3).

Out of scope: layout (page breaks, columns, text boxes), and editing a PDF.

## Phase 1 results (2026-12-15)

Qwen4 35B (`qwen4-35b-a3b`, thinking effort high) through the installed
engine, as the Harness app, with the prototype served as a stdio MCP server
registered for the test and removed after. Each task ran in a fresh session
on a fresh copy of its files, with memory off and only one arm's tools
allowed: `doc_open`, `doc_find`, `doc_read`, `doc_write` and `doc_export`,
against today's `lean_file_read`, `lean_file_write`, `lean_file_append`,
`lean_file_replace_str`, `lean_file_replace_lines`, `lean_word_write_doc` and
`lean_word_read_text`.

Two documents: a fictional 1.3k-token annual review, and the Rust book's
error-handling chapter (12k tokens, 13 sections, MIT/Apache). Six tasks:

- `w-create`: a ~1,000-word briefing from raw notes, as Markdown and Word.
- `w-revise`: shorten the Summary to three sentences, add a paragraph to
  Risks, then Word.
- `w-table`: add a table of branch figures to Findings.
- `w-append`: a new last section, then Word.
- `L-edit`: add a paragraph to one subsection and rewrite the Summary of the
  long chapter, then Word.
- `L-table`: add a table at the end of one of its sections.

A checker compared every section the task did not name with the original,
byte for byte, and checked what was asked (sentences, table, paragraphs kept,
the Word file reads back with its sections).

| | Index tools | Today's tools |
|---|---|---|
| Correct | 6 / 6 | 6 / 6 |
| Untouched sections identical | all | all |
| Output tokens | 8.8k | 24.8k |
| Input tokens | 110k | 226k |
| Wall time | 95 s | 253 s |
| Calls | 32 | 24 |

| | Output tokens | Input tokens | Time |
|---|---|---|---|
| Short report, 4 tasks | 7.5k vs 10.2k | 76k vs 65k | 78 s vs 100 s |
| Long chapter, 2 tasks | 1.3k vs 14.6k | 35k vs 161k | 17 s vs 153 s |
| `L-edit` alone | 663 vs 13,705 | 22k vs 126k | 9 s vs 139 s |

- **The saving is where the document is long or goes to Word.** Today's
  tools edit a short file well: Qwen4 35B used `lean_file_replace_str` and
  `lean_file_replace_lines` cleanly and got every edit right. What costs is
  reading a long file whole (in chunks, 126k input tokens for `L-edit`) and
  `lean_word_write_doc`, which makes the model write the whole document again
  (47k characters for the chapter). On the short report the index tools spend
  a little more input on their extra calls (the map, then the section).
- **Four rounds to get here; each fixed a fault in the prototype:**
  1. Two `doc_write` calls sent in one step ran at once; each read the
     original file, and the second erased the first. Writes now queue.
  2. A bare new-file name was placed in the first "session folder", which
     for a shared server was the search cache; a later run then wrote into
     that stale file. Writes now take a document id, a full path, or the
     name of the one open document that has it, never a name looked up
     across the readable folders.
  3. Asked to add a table to a section, the model resent the whole section
     and dropped two of its paragraphs. `end of s3` / `start of s3` add to a
     section without resending it, and the description says to use them.
  4. A draft's map names the id to write with; the bare-name refusals (one
     wasted call per task, the text sent twice) dropped to the one new-file
     case, which needs the engine to send the session folder.
- **Ids stayed valid** across the edits a step sent together, since none
  added or removed a heading before another's target; the risk remains for
  one that does.
- **Not yet measured:** a document past the context window, several turns of
  revision on one draft, and smaller models.
