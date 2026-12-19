# File tools review (2026-12-19)

The five kitty-tools file tools (`lean_file_read`, `_write`, `_append`,
`_replace_str`, `_replace_lines`, all in `plugins/kitty-doc/src/tools/fs.rs`)
plus `lean_analyze_workspace`, reviewed for speed and accuracy with a
35b-class model in mind. The figures come from the live engine database
(aggregates only: tool names, sizes, statuses, timings) and from a test run
against kitty-doc itself.

## What the data says

434 file-tool calls in the engine's history, mostly from Qwen 27B / 35B-A3B:
reads 269, `replace_str` 66, `write` 43, `replace_lines` 20, `analyze` 19,
`append` 17.

**The disk takes no time; the model's typing does.** Every file tool returns
in under the database's one-second resolution. The time goes into generating
the arguments: a `lean_file_write` comes a median 64 s after the previous
message (p90 265 s); an `append` 34 s (p90 216 s); an edit 10–20 s. Write
and append content is large, a median 12,000 characters. At the measured
output speeds (qwen4-35b-a3b about 80 tokens/s, roughly 250 characters/s;
Qwen3.8 27B about 28 tokens/s, roughly 100 characters/s), a 12,000-character
file costs about 50 s on the 35B and 2 minutes on the 27B. JSON escaping adds
only 3%.

So making writes faster means having the model type less, or never typing
the same text twice. Making the tool itself faster gains nothing.

**One write in seven was cut off, and then retried as it was.** 6 of the 43
writes failed with `malformed tool arguments: EOF while parsing a string at
line 1 column 35802`. Each was cut off at 34,000–39,000 characters, about 8,000
tokens: the provider's default output limit. Kitty's setups send no
`max_tokens`, so the provider default applies. The model is not told it hit a
limit, so in one chat it retried the same whole-file write 5 times in a row,
each attempt about 4–5 minutes of generation.

**Half the long writes retype text that is already in the context.** Of 43
writes over 1,500 characters, 17 copy at least 60% of their text from an
earlier `lean_web_scrape` result (5-word shingle overlap), and 5 copy an
earlier reply. That is the model transcribing a page or its own answer into a
file: slow, and every transcription can alter the text.

**Parallel edits to one file lose changes.** 14 assistant messages carried 2–7
edits to the same file. The engine runs up to 5 of a message's calls at once
(`max_concurrent_tool_calls`), and each edit reads the file, changes it and
writes it back with no lock. In a test of 7 parallel `replace_str` calls on
one file, 50 runs out of 50 lost edits that had reported success.

**`replace_str` works well.** All 54 successful calls matched exactly one
occurrence, and none failed with TARGET_NOT_FOUND. The two failures were
FILE_READ_ERROR. The edit tools read with `read_to_string`, so a UTF-16 or
Windows-1252 file that `lean_file_read` decodes cannot be edited. 12 of the
43 writes were `.bat` files, the kind of file PowerShell and older Windows
tools save in those encodings.

**Line edits are followed by a re-read.** 9 of the 17 successful
`replace_lines` calls were followed by a `lean_file_read` of the same file.
The edit moved the line numbers, and the result does not show the new ones.

**Reads mostly work.** 20 of 269 (7%) were FILE_NOT_FOUND. 13 of those were
relative paths, which the engine already anchors to the chat's folder
(`qualify_relative_path_args`), so they are wrong guesses, not a resolution
bug. 6 were FILE_READ_ERROR, and 24 were identical re-reads within a chat.

**Smaller things.**
- `lean_file_write`'s `path` doc says "Parent directories must already
  exist", but the code creates them.
- `dry_run` appears on all four write tools and was used once in 146 calls.
- `path` is documented as absolute, yet 112 calls passed relative paths and
  they work.
- While a write is generated, nothing in Kitty shows it. Tool-call arguments
  are not streamed, and `ToolStart` arrives only after the whole call. A
  4-minute write looks like a stalled chat and cannot be stopped as a write.

## Recommendations, in order

**Status (2026-12-19):** 1, 2, 3 and 6–10 are built. 4 (save a reply) and 5
(show a write in progress) are not. For 2, the setup output limit was not
added; the size guidance and the cut-off handling cover it.

1. **Lock a file for the length of an edit** (accuracy; small). Add a
   process-wide per-path lock in kitty-doc around every read-modify-write:
   `write`, `append`, both replaces, and the Word/Excel writers. Same-file
   calls then run one after another, in order, and none is lost. The lock
   belongs in kitty-doc, not the engine, because Bacon links the same
   library; on Android everything shares one process anyway.

2. **Make a cut-off write cost nothing** (speed: the worst case; small to
   medium).
   - The engine knows the step ended on `finish_reason: length`. When a call's
     arguments are then unparseable, it should say so: "This call was cut off
     by the output limit after about 35,000 characters. Write the file in
     parts under 20,000 characters: lean_file_write for the first part, then
     lean_file_append for each next one."
   - Better still, keep what arrived: for a `write` to a new file or an
     `append`, parse the received prefix leniently, save it, and answer with
     how much was saved and its last line, so the model continues with
     `append` and no generation is wasted. Never do this for a write that
     replaces an existing file, which would truncate it.
   - The write and append descriptions should give the size: "Keep one call
     under about 20,000 characters; write a longer file in parts." The model
     cannot know its output limit.
   - Optionally, a setup could carry an output limit sent as `max_tokens`,
     for providers that default low.

3. **Save a scraped page without retyping it** (speed and exactness; small).
   Add an optional `save_as` path to `lean_web_scrape`. kitty-web writes the
   extracted Markdown itself (inside the chat's folders, same checks as
   `lean_file_write`) and returns the path, size and the first lines. This
   covers 17 of the 43 long writes, and the copy is exact.

4. **Save a reply without retyping it** (speed; small in Kitty, medium in the
   engine).
   - In Kitty: "Save as…" on an assistant message, which writes its Markdown
     with no model involved.
   - For the model: let `lean_file_write` take `content_from: "reply"`, which
     the engine fills with the text the model wrote in the same step. The
     document then streams visibly to the user instead of inside an unseen
     tool argument. This needs a live test with the 35B first, to see that it
     uses it reliably.

5. **Show a write while it is being generated** (perceived speed, control;
   medium). Emit a progress event as a call's arguments stream: the tool
   name, the path once it has arrived, and characters so far. Kitty's card
   then reads "Writing report.md: 14 KB", with Stop. Today the user waits
   blind.

6. **Have edits return what changed** (fewer round trips; small).
   `replace_str` and `replace_lines` return the edited lines with their new
   numbers (two lines of context each side, capped near 30 lines) and the new
   line count. That removes the check-read after a line edit and keeps
   chained line edits on correct numbers.

7. **Require a unique match unless asked** (accuracy; small). `replace_str`
   replaces every occurrence silently. Make it refuse more than one match
   unless `replace_all: true`, and list the matching line numbers when it
   refuses. All 54 real calls matched once, so this costs nothing in
   practice and closes a silent-damage path. While there, have a miss return
   the nearest whitespace-insensitive match. It has not happened yet, and it
   is cheap.

8. **Edit files in their own encoding** (accuracy; small). Decode in the
   edit tools as `lean_file_read` does (`decode_text`), and write back in the
   same encoding: UTF-16 with its BOM, a UTF-8 BOM kept, Windows-1252 kept.
   `append` should match the file's encoding too.

9. **Suggest names on a missing file** (fewer round trips; small).
   FILE_NOT_FOUND on a read or edit lists up to five similar names from the
   parent folder, or from the chat's folder when the parent does not exist.
   That replaces the `lean_analyze_workspace` call that usually follows.

10. **Trim the descriptions** (accuracy, a few tokens per turn; trivial).
    - Drop the false "Parent directories must already exist".
    - Describe `path` as "the file's path; a relative path is in the chat's
      folder".
    - Drop `dry_run` from the write tools' schemas, keeping it in code.

**Not recommended.**
- A batch-edit tool, or diff/patch input: models already send several edits
  in one message, which recommendation 1 makes safe. `replace_str` succeeds
  every time, and small models write unreliable diff hunks.
- Making the file operations themselves faster: they take no measurable
  time.

## Measurement limits

- The database stores times to the second, so tool execution reads as 0 s.
- "Generation time" runs from the previous message to the call. It includes
  time to first token and any reasoning, though reasoning was mostly off in
  these chats.
- Many rows carry no model name, and the providers behind the cut-off writes
  have since been re-synced, so the exact output limit of that provider is
  inferred from where the cuts fell.
