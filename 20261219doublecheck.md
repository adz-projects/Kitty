# Double-check of the BigTiny and tool work on `bigtinyv3` (2026-12-19)

Scope: the engine and tool commits from `078a498` to `b9da506`: shell-policy and
the merged shell, the file tools and cut-off calls, kitty-web search and save,
the idle download sweep, the Python sandbox's folders, per-chat tool folders,
task plans and exchange notes, the one-engine-per-folder guard, and the
message prune. The docindex prototype and the cartridge runner were not
re-reviewed line by line.

**Verified** means the problem was reproduced: shell items through
`shell_policy::judge` in a scratch program, cmd behaviour by running cmd. **By
reading** means it follows from the code but was not run. *Pre-existing*
means the problem predates this branch's change to that code.

## Bug fixes

### High: the shell runs commands that reach outside the chat without asking

Each of these returned "no person needed" with the chat folder as `cwd`
(`C:/Chats/one`, or `/chat` on Unix). The setting was "this chat's folders"
unless noted.

1. **A rooted path with a backslash is not seen as a path in a write.**
   **Verified.**
   - Example: `del /s /q \Users\x\Documents\*` runs.
   - Cause: `looks_like_path` (`plugins/shell-policy/src/lib.rs:777`)
     accepts a drive path, a UNC path, a leading `/` and `..`, but not a
     leading single `\`. Reads are not affected, because `resolve` handles
     a leading `\`.
   - Fix: on Windows, treat a word that starts with one `\` as a rooted path.
2. **PowerShell variables and `~` are not seen.** **Verified.**
   - Examples: `powershell -NoProfile -Command "Remove-Item -Recurse
     $env:USERPROFILE\Documents"` and `... ~\Documents` both run.
   - The tool's description recommends `powershell -NoProfile -Command`,
     which makes this the likeliest way in.
   - Cause: on Windows, `write_paths` only counts `%VAR%` as a variable
     (`lib.rs:717`), and only Unix treats `~` as home (`lib.rs:787`).
   - Fix: on Windows, treat `$env:`, `$HOME`, `${...}` and a leading `~`
     followed by `\` or `/` as unresolved, so the command asks.
3. **Changing drive escapes the folder check.** **Verified.**
   - Examples: `cd /d D: & del /q *` and `D: & del /q *` both run.
   - Cause: a bare drive (`D:`) or a drive-relative path (`D:x`) is not a
     path to `looks_like_path`, so the delete appears to run in the chat
     folder.
   - Fix: in a write, treat a bare `X:` word and a drive-relative `X:x` word
     as unresolved.
4. **cmd splits a reader's arguments at `,` and `;`.** **Verified** (cmd
   printed both files for `type a.txt,b.txt` and `dir /b a.txt;b.txt`).
   - Example: `type a.txt,C:\Users\x\.ssh\id_rsa` passes as a read of one
     file inside the chat (`cwd/a.txt,C:/...`), but cmd prints the key. This
     gets past even the protected folders.
   - Fix: refuse `,` `;` `=` in reads by cmd's own commands (add them to
     `forbidden_chars` for Windows), or split on them.

### Medium

5. **`findstr /f:list.txt` reads whatever files the list names.**
   **Verified.**
   - Only `list.txt` is checked, and the model can write that list inside
     the chat folder first.
   - Fix: treat `/f:` like `wc --files0-from`, as a write option (in
     `write_options`, or a check in `windows_paths`).
6. **A wildcard followed by `..` climbs out unchecked.** **Verified**
   (`cat /chat/*/../../etc/passwd`).
   - Cause: `resolve` keeps only the folder before the wildcard and drops
     the rest (`lib.rs:812-826`).
   - It applies on Unix, and on Windows to Git's Unix tools, which expand
     globs themselves.
   - Fix: return `None` (unresolved) when the part after the wildcard has a
     `..` segment.
7. **A wildcard can reach into a protected folder under "anywhere".**
   **Verified** (`cat /home/*/.ssh/id_rsa`, and `cat C:/Users/*/.ssh/id_rsa`
   with Git's `cat`).
   - Cause: only the folder before the wildcard is checked, and it is not
     protected itself.
   - Fix: when a target has a wildcard, also ask if any protected folder
     lies inside the folder being expanded (the reverse `within` check).
8. **Git's tools on Windows honour single quotes, but the parser does not.**
   **Verified** (`cat 'a b' 'C:/Users/x/.ssh/id_rsa'` passes).
   - Cause: on Windows `words()` splits only on double quotes, so
     `'C:/Users/...'` resolves as a relative name inside the chat. Git's
     `cat` removes the quotes and reads the key.
   - Fix: when the program is one of the Unix readers (not cmd's own),
     parse with `sh` quoting rules, or refuse `'`.
9. **Kitty can approve a shell call that the engine stopped to ask about.**
   **By reading.**
   - `on_pause` runs `approvals::decide_shell` without knowing why the
     engine paused. Kitty's protected list lacks the engine's data folder
     (`agent/shell_scope.rs` adds `data_root`), and it works out the `find`
     flavour from its own PATH.
   - With "anywhere" on, a read under `%APPDATA%\BigTinyV2` (another app's
     plugin home, say) is escalated by the engine and then auto-approved by
     Kitty. The engine's key and database files are still hard-denied
     earlier (`daemon_internal_path`).
   - Fix, either of:
     - the engine marks a reasoned escalation so no app may answer it on its
       own (a flag on the pause and pending listing);
     - or `allowed_dirs` returns the engine's protected list and Kitty uses
       it.
10. **The shell description garbles `findstr`.** **Verified.**
    - On a Windows machine where Windows' `find` comes first on the PATH
      (the normal case), the list reads `dir, type, tree, where, find
      (Windows' text search)str, fc, find (Windows' text search)`.
    - Cause: `str::replace("find", …)` also matches inside `findstr`
      (`plugins/kitty-tools/src/tools/shell.rs:153`).
    - The test passed only because this machine has Git's `find` first.
    - Fix: replace the list entry, not the substring, and test with a
      forced PATH.
11. **The file editor turns other line separators into line breaks.**
    **By reading**, *pre-existing*.
    - `lean_file_replace_lines` splits with `py_splitlines`, which also
      breaks on `\x0b`, `\x0c`, `\x1c`–`\x1e`, U+0085, U+2028 and U+2029,
      then rejoins every line with `\n` or `\r\n`.
    - Any edit therefore rewrites every form feed (old C and Python sources)
      and every U+2028 (common inside JavaScript and JSON strings) across the
      whole file as a newline.
    - Fix: split on `\n` / `\r\n` / `\r` only for editing (and reading, so
      the line numbers agree).
12. **A UTF-8 file with one bad byte is read entirely as Windows-1252.**
    **By reading.**
    - Every accented character then shows as mojibake (`Ã©`), and an
      `old_str` typed with `é` never matches.
    - Worse, a `new_str` with `é` is written as the single byte `0xE9` into
      what is really a UTF-8 file.
    - Fix: when the bytes are nearly all valid UTF-8 (say, fewer than one
      bad sequence per 1,000), treat the file as lossy UTF-8 and refuse the
      edit, as other lossy encodings are refused.
13. **Web search has no overall deadline.** **By reading.**
    - `normal_search` tries Brave (30 s client timeout), then Firecrawl
      keyed and then key-free in sequence (25 s each, plus up to a 10 s
      retry wait), then the scraped engines (up to a 20 s queue wait).
    - The engine gives kitty-web 30 s, so a slow provider ends in an engine
      timeout with nothing returned, rather than in whatever had arrived.
    - Fix: one ~25 s budget for the call, as the scraper has, with each step
      given what remains.

### Low

14. **Unix `cd` with no argument goes home unseen.** **Verified**
    (`cd; rm -rf Documents` runs).
    - The same applies to `cd ~` and `cd -`. Not reachable on Kitty desktop
      (Windows), but the engine is shared and runs on Unix.
    - Fix: in a write, treat a `cd`, `pushd` or `chdir` with no path, or
      with `-`, as unresolved.
15. **Bash brace expansion climbs out.** **Verified**
    (`cat /chat/{a,../../etc/passwd}`).
    - `/bin/sh` is bash on macOS, and bash expands braces even in sh mode.
    - Fix: add `{` and `}` to the Unix forbidden characters.
16. **Windows short (8.3) names and junctions defeat the path check.**
    **Verified** for 8.3 (`type C:\Users\x\SSH~1\id_rsa` under "anywhere").
    - The check is lexical. Junctions already inside a granted folder are
      the same problem. Making a new junction is a write and asks, so that
      route is covered.
    - Fix: `std::fs::canonicalize` each target that exists, before
      comparing.
17. **The engine and kitty-tools can disagree on which `find` runs.**
    **By reading.**
    - The engine computes `UNIX_FIND` from its own PATH; the tool runs with
      the MCP child's PATH.
    - If they differ, `find C:/Users/x/.ssh -name id_rsa` is parsed as
      Windows `find`, its pattern swallows the folder, and the folder is
      never checked.
    - Fix: judge `find` both ways and take the stricter result.
18. **Edit results number lines differently from `lean_file_read`.**
    **By reading**, *pre-existing*.
    - `MULTIPLE_MATCHES` and `changed_lines` count `\n` (`line_of`), while
      reads number by `py_splitlines`. In a file with a lone `\r` or the
      separators in 11, the numbers disagree. Fixing 11 fixes this too.
19. **Mixed line endings.** **By reading.**
    - One `\r\n` anywhere makes `lean_file_replace_lines` rewrite every line
      ending in the file as CRLF.
    - `lean_file_replace_str` turns a plain-`\n` `old_str` into CRLF, so it
      no longer matches the LF lines of a mixed file.
    - Fix: take the ending of the lines being replaced, not of the whole
      file.
20. **Appending to a file over the 4 MB read cap assumes UTF-8.**
    **By reading.**
    - A large UTF-16 log (PowerShell's `>`) gets UTF-8 bytes appended.
    - Fix: sniff the first 3 bytes for a BOM even when the file is too large
      to decode.
21. **The per-file lock does not fold `.` or `..`, or relative spellings.**
    **By reading.** `C:/w/./a.md` and `C:/w/a.md` take different locks.
    `resolve` normally makes paths absolute, so this is rare. Fix: normalize
    the key.
22. **`lean_file_write` reports the wrong byte count.** **By reading.**
    `bytes` is the UTF-8 length, not what was written, when the file keeps a
    UTF-16 or Windows-1252 encoding. Cosmetic.

## Efficiency improvements

1. **Judge a shell pause once in Kitty.** `on_pause` calls `judge_shell`
   twice (`decide_shell`, then again for `can_always_allow`), and each call
   rescans the PATH for `find.exe` (`unix_find_first`). Return the judgement
   from one call and cache the PATH answer in a `OnceLock`.
2. **Cache the read list for refusals.** `reads_only_refusal` rescans every
   PATH folder for 12 programs on each refusal. Compute it once
   (`Lazy<Vec<&str>>`), as kitty-tools does for the description.
3. **Remove exchange notes once their messages are pruned.** Nothing deletes
   an `exchange_notes` row until its session is deleted. A long chat's notes
   for already-compacted, already-pruned exchanges are dead weight. Delete
   notes with `end_rowid <= compacted_through_rowid` in the prune pass.
4. **Read the file once in `lean_file_write`.** `encoding_for_rewrite` reads
   and decodes the whole existing file only to pick its encoding. A BOM
   check needs 3 bytes; only the Windows-1252 case needs the full UTF-8
   test. Read the prefix first and decode the rest only when it has no BOM
   and is not plain ASCII.

## Performance improvements

1. **Reuse one HTTP client per search provider.** `firecrawl::search`
   (`firecrawl.rs:289`) and `wikipedia::search` (`wikipedia.rs:152`) build a
   new `reqwest::Client` on every call. That costs a new connection pool,
   and with it a DNS lookup and TLS handshake per search, typically
   100–300 ms. Keep one client per provider in a `OnceLock`, as the scraper
   keeps its shared client.
2. **Measure idle chats in one query.** `sweep_idle_chat_caches` runs
   `tool_scope_idle_secs` once per chat folder, each time a full scan of
   `sessions` that parses every row's metadata (`json_extract`), hourly and
   at start-up. With 1,000 chat folders and 2,000 sessions that is 1,000
   full scans an hour. Two ways out:
   - one grouped query over all folders;
   - or an expression index on `json_extract(metadata, '$.tool_scope')`,
     which also speeds `tool_scope_in_use` at chat deletion.
3. **Give web search one budget, and run the key-free fallback alongside the
   keyed call.** This is the speed side of bug 13. When a Firecrawl key
   fails, the key-free call starts only afterwards, so one search can spend
   up to 50 s before Wikipedia's results are even used. Start the scraped
   fallback when the budget's first half is spent, rather than after
   everything has failed.

## Checked and found sound

- **Cut-off call salvage** (`agent/cut_off.rs`): it keeps only a new file's
  write or an append, trims to the last whole line, decodes escapes cut in
  half, and leaves existing files alone.
- **The per-file lock:** no tool takes two locks, so no lock-order deadlock.
- **Exchange notes after a regenerate:** `messages` uses implicit rowids,
  but nothing deletes a chat's newest rows (the prune keeps the newest per
  session), so a regenerated reply cannot inherit an old note's `end_rowid`.
- **The engine's shell flow:**
  - `cwd` is filled before the judgement;
  - the reads-only refusal comes before any approval;
  - an "always allow" rule cannot skip a reasoned escalation;
  - the engine's own key and database files are still hard-denied first.
- **The Python sandbox's mounts:** the workspace is writable and downloads
  are read-only, and wasmtime does not follow links out of a mount.
