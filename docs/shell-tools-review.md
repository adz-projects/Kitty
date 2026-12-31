# Workspace and shell tools review (2026-12-19)

Covers `lean_shell`, `lean_shell_ro` and `lean_analyze_workspace`
(`plugins/kitty-tools/src/tools/shell.rs`, `shell_ro.rs`,
`plugins/kitty-tools/src/tools/workspace.rs`) and what the engine does around them
(`BigTinyV2/daemon/src/agent/sandbox.rs`, `loop_.rs`, `mcp/manager.rs`). The
numbers come from the engine's database on this PC: 148 calls (79 `lean_shell`,
50 `lean_shell_ro`, 19 `lean_analyze_workspace`) from September and December.
Only counts, program names and the shapes of paths were read, never command
output. The files companion is `docs/file-tools-review.md`.

## What the data says

**The cost is wasted calls, not time.** The shell tools return quickly. What
costs a 35b model is a call that gives it nothing it can use, because it then
retries. 55 of the 129 shell calls (43%) were like that:

| What went wrong | Calls |
|---|---|
| `lean_shell` hard-denied as "would write outside" the folders | 31 |
| Exit code 1 and nothing else (the output is dropped on failure) | 8 |
| `lean_shell_ro` refused (chaining 4, path outside `cwd` 3) | 7 |
| `grep` / `rg` "not recognized": they aren't installed | 5 |
| The engine's 30 s tool timeout | 4 |

After a failed `lean_shell` call, the next call was another `lean_shell` 41
times out of 49. One chat had 22 denials in a row.

**Most denials are false positives.** `lean_shell` is a write tool to the
engine, so any path in the command outside the chat's folders is refused
outright, with no approval to ask for. The engine finds paths in the command
text with a regex (`extract_shell_paths`). In the 31 denied commands it found:

- **26 × `/5.0`**: the `Mozilla/5.0` in a `curl -A "…"` user agent. The regex
  takes any `/` as the start of a Unix absolute path, even mid-word, so
  `Mozilla/5.0` (and `text/html`, `HTTP/1.1`) becomes the path `/5.0`.
- **8 × `dir`-style switches**: `/a:…`, `/a-d` and one 7-letter switch. The
  switch filter only knows switches of one or two letters.
- **28 real paths in the user's Documents, Desktop, Downloads or OneDrive**,
  3 on other drives and 1 at a drive's root. These are working as designed, but 9 of the 31
  denied commands only read (`dir`, `type`, `findstr`), and a read the user
  might well allow gets no approval card at all.

December alone: 9 denials in 27 calls, so this is current, not fixed history.

**`lean_shell` runs in the wrong folder.** It takes no working folder, and the
kitty-tools process is started without one, so a command runs in whatever
folder Kitty itself was launched from. `dir` lists that folder. A relative
write (`mkdir out`, `… > notes.txt`) lands there, outside the chat's folder,
and passes the containment check, because the check finds no path to test.
Models work around it: 13 of 79 commands start with `cd`, and 18 chain with
`&&`. `lean_analyze_workspace` had the same problem and the engine fixed it by
filling in the chat's folder (`OPTIONAL_PATH_TOOLS`); `lean_shell` never got
that fix.

**Searching is most of what the shell is used for, and `findstr` does it
badly.** `findstr` is 41 of the 129 shell calls (33 of the 50 `lean_shell_ro`
calls).

- 23 of the 41 used a quoted multi-word pattern without `/c:`. `findstr`
  reads `"quarterly report"` as quarterly OR report, so the results were
  noise.
- 4 results were over 20,000 characters, and 3 hit the engine's cap at
  ~100,000 characters. The 100-line cap doesn't limit line length, and a
  search over a minified or binary file returns enormous lines. 100,000
  characters is about 25,000 tokens of a small model's context.
- `grep` and `rg`, which models know far better, aren't installed (5 "not
  recognized").

**`lean_shell_ro` advertises 11 commands that don't exist.** Under `cmd` on
Windows, `ls`, `cat`, `head`, `tail`, `wc`, `grep`, `rg`, `stat`, `file` and `du`
aren't there unless Git's Unix tools are on the PATH, and `find` is a different
program (a text search). Only `dir`, `type`, `findstr` and `tree` work as
described. The list of 15 names also costs description tokens on every turn.

**A failed command hides its output.** On a nonzero exit, only stderr is
returned. 8 of the 18 failures came back as "Exit code 1" and nothing more.
7 of those were `findstr` and `grep`, where exit code 1 means "no matches":
the model read a normal "nothing found" as an error.

**Timeouts give the wrong message.** The plugin's limit (30 s) equals the
engine's per-tool limit (30 s), so the engine always gives up first. The model
sees `[Tool 'lean_shell' error: [Tool 'lean_shell' timed out after 30s]]` and
never sees the plugin's own message, which in any case suggests "increase
timeout": there's no such argument. All 4 timeouts were runs of a script or
batch file.

**`curl` instead of the scraper.** 18 calls were `curl` downloads (all of them
denied by the `/5.0` bug). Even when they work, they bypass what
`lean_web_scrape` does: the downloads log, document reading, the fallbacks.
Now that `lean_web_scrape` takes a `path`, there's no reason for `curl`.

**`lean_analyze_workspace` works.** 19 calls, all successful, none truncated;
a median of 5 files listed, at most 83. In 9 of 19 the next call was a reader.
Models pass `max_depth` 1–3 themselves. The engine also puts a short listing
of the chat's folder in the prompt (`agent/context/workspace_snapshot.rs`), so
most orientation needs no call at all.

**Encoding is fine in practice.** `cmd` built-ins print in the console code
page, and the shell decodes as UTF-8, so an accented file name could come back
garbled. None of the 129 results contained a replacement character.

## Recommendations, in order

**1. Stop the false hard-denials (engine, `sandbox.rs`; small).**
- A `/` starts a path only at the start of a token: after the start of the
  string, whitespace, a quote or `=`. That ends `Mozilla/5.0`, `text/html` and
  `HTTP/1.1`.
- Treat `/x:value`, `/x-y` and longer all-letter switches as switches when the
  command is a `cmd` built-in or Windows program, the way `lean_shell_ro`
  already does.
- Together these are 34 of the 66 paths found in the denied commands
  (26 + 8). A command whose only paths were these would have run.

**2. A shell path outside the folders asks rather than refuses (engine,
`loop_.rs`; small, policy).** Keep the hard-deny for the file-write tools,
whose path is certain. For `lean_shell`, whose paths are guessed from text,
escalate to an approval that shows the command, as `lean_shell_ro` already
does. Kitty's card then lets the user say yes to `dir` on their Documents
folder. This is a policy change in the shared engine, so it should be
app-scoped or apply to `lean_shell` only.

**3. Run `lean_shell` in the chat's folder (engine + kitty-tools; small).**
Give `lean_shell` an optional `cwd`, which the engine fills with the chat's
folder when it's missing (add it to `OPTIONAL_PATH_TOOLS` under the `cwd`
key), and run there through the existing `shell_in`. Relative paths then mean
the chat's folder, `cd` stops being needed, and the containment check has a
folder to test.

**4. A native search tool (kitty-doc + kitty-tools; medium).**
`lean_file_search(pattern, path?, glob?, regex?, ignore_case?, context?,
max_results?)`, written in Rust with the `regex` and `ignore` crates, so
nothing is spawned.
- A pattern is a phrase unless `regex` is set.
- Binary files and the usual build folders are skipped.
- Lines are capped at ~300 characters around the match.
- Results come grouped as `file:line: text`, with a total count and the
  first N.
- It works on Android too, where neither shell tool exists.

It replaces `findstr` for 41 of 129 calls, and the `locator` specialist moves
to it from `lean_shell_ro`. Later it could also search documents already
extracted to the document cache.

**5. Honest output (kitty-tools `shell.rs`; small).**
- On a nonzero exit, return the tail of stdout as well as stderr.
- For `findstr` / `grep` / `rg`, exit code 1 with no output is a success:
  "No matches."
- Cap characters as well as lines: each line at ~500 characters and the whole
  result at ~8,000.
- When output is cut, save all of it to a file in the chat's folder and give
  the path, so `lean_file_read` can page through it (the same pattern as the
  scrape `path` save).

**6. Timeouts that fit the job (kitty-tools + Kitty's registration; small).**
- Add an optional `timeout_secs` (default 30, at most 300).
- Register kitty-tools with a per-server `timeout_s` above that maximum, so
  the plugin, not the engine, ends a long command and says so.
- Fix the message so it names the argument.

**7. `lean_shell_ro` advertises only what exists (kitty-tools; small).**
- Probe the PATH once at start-up and list only commands that are there.
- On Windows, describe `find` for what it is, or drop it.
- After 4, the list can shrink to `dir`, `tree` and `type`, or the tool can
  go, leaving the native search plus `lean_analyze_workspace`.

**8. Descriptions (kitty-tools; tiny).**
- `lean_shell`: it runs in the chat's folder (after 3); relative paths are
  there; `cd` isn't needed.
- To download a URL, use `lean_web_scrape` with `path`, not `curl`.
- PowerShell is `powershell -NoProfile -Command "…"`.
- Hide `dry_run` from the schema, as was done for the file tools.

**9. Small changes to `lean_analyze_workspace` (kitty-tools; tiny).** Show each
file's size, so a model can tell a 40 MB PDF from a 2 KB note before opening
it. Everything else can stay as it is.

**10. Code-page decoding (kitty-tools; tiny, low priority).** When output isn't
valid UTF-8, decode it with the console's OEM code page rather than replacing
characters. Nothing in the data needs it yet.

## Revised plan: one shell tool (2026-12-19)

**Built** (same day): `plugins/shell-policy`, the engine's
`agent/shell_scope.rs`, kitty-tools' single `lean_shell`, and Kitty's
`approvals::decide_shell` with Settings → Tool permissions → Shell reads.

**Changed since:** the "Shell reads" setting is gone. Whether a command may
read, write, or move, delete and run is set for each provider (Read files,
Write files, Move / delete / execute; `docs/ARCHITECTURE.md`, "Permissions").
The library also says what a command can do (`shell_policy::effect`): read,
write files, or move, delete or run something.

After the review, `lean_shell` and `lean_shell_ro` become one tool,
`lean_shell(command, cwd?, timeout_secs?)`. This replaces recommendations 2, 3
and 7, takes in 1 (for write commands) and 6, and leaves 4, 5, 9 and 10 for
later.

**Each call is judged, not each name.** The two tools existed because the
engine classes a tool as writing by its name. A small library,
`plugins/shell-policy`, now sorts each command:

- **Read**: one command from the OS's read list, with no chaining,
  redirection, substitution or variables, and none of the options that write
  or run something else (`find -delete` / `-exec`, `rg --pre`, `tree -o`,
  `file -C`) or that follow links out of a folder (`grep -R`, `rg -L`,
  `find -L`, `du -L`, `tree -l`). Its paths are known exactly.
- **Write**: anything else. Its paths are found in the text as well as they
  can be (a `/` starts a path only at the start of a word, so `Mozilla/5.0`
  is not one; `/a:-d` and `/a-d` are switches). A path that depends on a
  variable (`%TEMP%\x`, `$HOME/x`) can't be judged, so it asks.

The engine, and Kitty as the second check, both use the library.

**Scopes.**

| | Read | Write |
|---|---|---|
| The chat's folder, its working folder and every folder it has worked in | runs | runs |
| Files attached to the chat | runs | asks |
| The chat's own tool folder (downloads, saved searches) | runs | asks |
| Anywhere else | the setting decides | asks |
| Protected places | asks | asks |

- A write outside the chat's folders asks. It is never refused outright.
  The check sees only what the command line names: `python script.py` can
  write anywhere, so this is a guardrail, not a sandbox.
- Settings → Tool permissions → "Read commands can look in": **This chat's
  folders** (the default: a read elsewhere asks) or **Anywhere I can**.
  The setting is Kitty's, sent to the engine with its approval policy.
- Protected, whatever the setting: the engine's data folder, every chat's
  tool folders but this chat's own, Kitty's settings folder, and `~/.ssh`,
  `~/.gnupg` and `~/.aws`.
- A specialist allowed `lean_shell_ro` gets `lean_shell` for reads only: the
  engine refuses its write commands. `lean_shell_ro` stays the spelling for
  that grant, and a call by the old name runs as a read-only `lean_shell`
  call.

**The working folder.** `cwd` defaults to the chat's working folder, which
the engine fills in.

**Commands for each OS.** kitty-tools writes the description at start-up from
what the system has: on Windows `cmd`'s `dir`, `type`, `tree`, `where`,
`findstr`, `fc` and `find`, plus `rg` and Git's Unix tools when they're on
the PATH; on Linux and macOS `ls`, `cat`, `head`, `tail`, `wc`, `grep`,
`find`, `stat`, `file`, `du`, plus `tree` and `rg` when installed. `git`
isn't on the list: a repository's own settings can make `git status` or
`git diff` run programs.

**Timeouts.** `timeout_secs` (default 30, at most 300) is passed to the
engine for that call, so the plugin's own message, not the engine's, says
the command ran out of time.

## Measurement limits

- Timing: the stored message times are too coarse to measure a call's
  duration, so this review says nothing about shell speed beyond the
  timeouts.
- 148 calls is a small sample, from one person's chats. September had more
  shell use (52 calls) than December (27).
- Path shapes in denied commands were classified, not read; "real user
  folder" means the path's shape, not that the folder exists.
