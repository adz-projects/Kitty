# Backlog

Deferred items. Per CLAUDE.md's Definition of Done, code carries no `TODO`s —
open an item here instead.

## Open

Nothing open.

## Noted for later

- **`/ssh` and command-limited sudoers.** `as_root` runs the whole script
  with `sudo bash`, so it needs sudo rights to bash (full root). A host whose
  sudoers allows only some commands (`apt-get`, `systemctl`) works only with
  `as_root: false` scripts that call `sudo -n <command>` themselves, which
  the brief does not yet explain.
- **`/ssh` on Android.** It drives the OpenSSH programs, which Android cannot
  run; an in-process client (`russh`) would be needed.
- **`/ssh` on Windows servers.** Scripts are bash, run from a `mktemp`
  folder with `sudo`, so Linux and macOS servers work and a Windows server
  is turned away at the connection test (`ssh::setup::probe`). It would need
  a PowerShell lane: its own brief, `.ps1` scripts, a temp folder under
  `$env:TEMP`, elevation instead of sudo, and its own read-only list.

- **`/ssh`: a diff for files a script edits in place.** The script card
  compares the files a script installs (`install`, `cp`, `mv`, `cat >`) with
  the server's copies (`ssh::diff`). A change made by `sed -i`, `tee -a` or a
  heredoc is not compared; the brief steers the model to whole files, so
  this is rare.

- **"Remember this" on an attachment or paste (overnight intake).** A
  document the user marks should go into Memorabilia without waiting for its
  topic to recur in a second chat. The engine supports it
  (`CaptureInput::pinned`, `captures.pinned`, promoted alone by the overnight
  pass); what is missing is a toggle on the composer's attachment and
  pasted-text chips, a marker in the turn text (`bigtiny::turn_text`) that
  survives replay, and `memorabilia_harvest` reading it.

- **Several paragraphs per decision-model call in the paragraph screen.** One
  call per paragraph is the accurate baseline; asking about several paragraphs
  as separate named questions in one call would cut per-call overhead on long
  documents. Measure it with the `live_d1_screen_eval` harness before
  switching it on (docs/MEMORY_OVERNIGHT.md).

- **Specialists and scheduled runs carry no reasoning effort.** The engine
  builds a delegate's and a scheduled run's metadata without
  `thinking_effort`, so both run at the model's default level. Adding a level
  to a specialist definition and a schedule would need the engine fields plus
  the star picker in their Settings forms.

- **Manual override of a card's detected reasoning levels.** Detection plus
  Re-detect covers the known sources; an endpoint none of them describe (a
  bespoke proxy) has no way to declare its ladder.

- **Scheduled tasks while Kitty is closed on Android (A5, decided against for
  v1).** On Android the engine lives in the app's process, so a schedule runs
  only while that process is alive; one that fell due while it was gone runs
  when Kitty next opens (the engine's start-up catch-up). The spike found a
  headless run feasible — WorkManager wakes the process, the Worker reads the
  engine's key from the SecretStore and starts the in-process engine through a
  JNI entry point, which catches up on due schedules and exits via
  `idle_exit_mins`. What makes it large is approvals: with no UI, nothing runs
  Kitty's safe-call policy (`approvals.rs`, today tied to an `AppHandle`), so
  every tool call would wait out the 10-minute timeout and be denied; answering
  from a notification also needs the app to attach to the already-running
  engine instead of starting a second one on the same database. Needs a device
  to build and test against.

- **Heavier document extraction (OCR / tables) for memorabilia ingest.** The
  turn-end memorabilia harvest (`agent::memorabilia_harvest`) extracts attached
  files and scraped documents via `kitty_tools::extract`, which is
  `pdf-extract` + `lopdf` for PDFs, `calamine` for spreadsheets, `quick-xml`
  for docx. Baseline is strong on **text** (~99–100% word recall on digital
  PDFs) but has **no table-structure reconstruction and no OCR** — scanned /
  image-only PDFs come back empty (flagged, not read). Deliberately not adding
  `docling` (or any OCR engine) now: it is Python + ML models, which breaks
  Kitty's Rust-only, no-Python-runtime, no-bundled-models stance (CLAUDE.md) and
  would bloat the Windows and Android bundles substantially for a marginal gain
  on the text a fact-memory actually needs. Revisit as an **optional** path (a
  docling sidecar, or a Rust OCR/table extractor) if scanned-PDF or table
  fidelity turns out to matter — the extraction seam is one function
  (`extract_document_text`), so swapping/augmenting it is localized.

- **Recipes (removed, not merely resolved).** This entry tracked the "recipes /
  skills" gap, then tracked the client-side template feature that filled it.
  Both are gone: recipes were **replaced by specialists** (delegate agents the
  model calls itself via `call_specialist`, defined daemon-side and bounded in
  wall-clock time and reasoning tokens — see CLAUDE.md). Every file this entry
  used to cite has been deleted: `src-tauri/src/config/{recipes,recipe_yaml}.rs`,
  `src-tauri/src/commands/recipes.rs`, `src/components/settings/Recipes.tsx`,
  `src/lib/recipes.ts`, and `chatStore.ts`'s `sendWithRecipe`. What users lost is
  a deterministic `/slug` shortcut; what they gained is delegation they never
  have to ask for. Kept as a tombstone because the trade is worth remembering,
  not as an open item.

- **ChatML import.** Export (`src-tauri/src/commands/export.rs`: `.chatml` +
  `.meta.json`, reasoning and the answering model per turn from the engine's
  stored history) is one-way. Re-importing a pair as a session is out of scope
  for v1.
- **macOS and Linux** are out of scope. What is Win32 today: the screenshot
  capture, the DPAPI protection of the engine's key, and the `keyring`
  backend feature.

- **Composer live markdown auto-formatting (shelved, code retained).** A
  contentEditable composer that converted `* `/`# `-`###### ` into live bullets
  and size-stepped headings as you typed, serializing back to markdown on send.
  Reverted to the plain `<textarea>` on 2026-07-19 by owner request ("disable
  the rich text editor for now, return to this later") — the feature worked but
  wasn't worth the contentEditable complexity yet. The DOM helpers and their
  unit tests are deliberately kept, unreferenced, at `src/lib/composerRichText.ts`
  and `src/lib/composerRichText.test.ts`; nothing imports them, so they cost
  nothing at runtime and aren't in any bundle. Two non-obvious findings are
  documented in their comments and worth re-reading before any retry:
  1. React's `onBeforeInput` prop is NOT the native `beforeinput` event — react-dom
     registers it as a synthetic polyfill over `compositionend`/`keypress`/`textInput`/`paste`,
     so `nativeEvent.inputType` is `undefined` and any `inputType === 'insertText'`
     check silently never fires. Attach a native listener with `addEventListener`.
  2. `Range.deleteContents()` empties a text node *in place* when both boundaries
     fall inside it, rather than removing the node — so `childNodes.length === 0`
     misses the "block is now empty" case; test `textContent === ''` instead.

- **Ship the CPython WASI guest on Android (Phase 8 finding).** `kitty-wasm`
  is an in-process MCP builtin on Android, but its 26 MB `python-3.12.0.wasm`
  guest is not bundled: `app.path().resource_dir()` there is an asset URI, not
  a filesystem path, so `bigtiny::mcp`'s `is_file()` probe fails, the
  `KITTY_WASM_PYTHON` override is left unset, and `execute_math_python`
  falls back to downloading the guest on first use. A stale
  copy *was* being packaged (11 MB compressed of the AAB) and was removed —
  packaging it as an asset achieves nothing without an
  extract-to-app-storage-on-first-run step, since wasmtime needs a real path.
  Fix is that extraction step plus pointing the env var at it; until then the
  behaviour is a first-use download, which is graceful but not offline.

  **Update 2026-08-21:** that download now actually works. It could not before
  — `guest::data_dir()` resolved to an unwritable path on Android, so every
  write failed (see docs/ANDROID.md §2.4a). This item stays open: the download
  path being functional is not the same as being offline, and bundling still
  needs the extract-to-app-storage step described above.

- **`litert-lm-rust` stays only as the source of `libLiteRt.dll`.** The
  summarizer moved to the LiteRT-LM runtime the embedder uses (1.3.0), so
  nothing calls the crate; its build script is still what downloads
  `libLiteRt.dll` and its WebGPU pieces for the `.tflite` embedder
  (EmbeddingGemma 1, kept for installs that have not downloaded
  EmbeddingGemma 2). Drop the crate, its `build.rs` import-library fix and
  those DLLs when the `.tflite` path retires.

- **Gemma 4 E2B is not offered as a choice beside LFM3.** The plan
  (`docs/SUMMARIZER_LFM3_PLAN.md`, part 5) kept it selectable for a release;
  the head-to-head showed its compaction replies unusable (0 of 9 parsed), so
  an install that has it uses it only until LFM3 is downloaded, and Settings
  offers to remove it once LFM3 is in use.

# Backlog

Deferred items. Per CLAUDE.md's Definition of Done, code carries no `TODO`s —
open an item here instead.

## Open

Nothing open.

## Noted for later

- **`/ssh` and command-limited sudoers.** `as_root` runs the whole script
  with `sudo bash`, so it needs sudo rights to bash (full root). A host whose
  sudoers allows only some commands (`apt-get`, `systemctl`) works only with
  `as_root: false` scripts that call `sudo -n <command>` themselves, which
  the brief does not yet explain.
- **`/ssh` on Android.** It drives the OpenSSH programs, which Android cannot
  run; an in-process client (`russh`) would be needed.
- **`/ssh` on Windows servers.** Scripts are bash, run from a `mktemp`
  folder with `sudo`, so Linux and macOS servers work and a Windows server
  is turned away at the connection test (`ssh::setup::probe`). It would need
  a PowerShell lane: its own brief, `.ps1` scripts, a temp folder under
  `$env:TEMP`, elevation instead of sudo, and its own read-only list.

- **`/ssh`: a diff for files a script edits in place.** The script card
  compares the files a script installs (`install`, `cp`, `mv`, `cat >`) with
  the server's copies (`ssh::diff`). A change made by `sed -i`, `tee -a` or a
  heredoc is not compared; the brief steers the model to whole files, so
  this is rare.

- **"Remember this" on an attachment or paste (overnight intake).** A
  document the user marks should go into Memorabilia without waiting for its
  topic to recur in a second chat. The engine supports it
  (`CaptureInput::pinned`, `captures.pinned`, promoted alone by the overnight
  pass); what is missing is a toggle on the composer's attachment and
  pasted-text chips, a marker in the turn text (`bigtiny::turn_text`) that
  survives replay, and `memorabilia_harvest` reading it.

- **Several paragraphs per decision-model call in the paragraph screen.** One
  call per paragraph is the accurate baseline; asking about several paragraphs
  as separate named questions in one call would cut per-call overhead on long
  documents. Measure it with the `live_d1_screen_eval` harness before
  switching it on (docs/MEMORY_OVERNIGHT.md).

- **Specialists and scheduled runs carry no reasoning effort.** The engine
  builds a delegate's and a scheduled run's metadata without
  `thinking_effort`, so both run at the model's default level. Adding a level
  to a specialist definition and a schedule would need the engine fields plus
  the star picker in their Settings forms.

- **Manual override of a card's detected reasoning levels.** Detection plus
  Re-detect covers the known sources; an endpoint none of them describe (a
  bespoke proxy) has no way to declare its ladder.

- **Scheduled tasks while Kitty is closed on Android (A5, decided against for
  v1).** On Android the engine lives in the app's process, so a schedule runs
  only while that process is alive; one that fell due while it was gone runs
  when Kitty next opens (the engine's start-up catch-up). The spike found a
  headless run feasible — WorkManager wakes the process, the Worker reads the
  engine's key from the SecretStore and starts the in-process engine through a
  JNI entry point, which catches up on due schedules and exits via
  `idle_exit_mins`. What makes it large is approvals: with no UI, nothing runs
  Kitty's safe-call policy (`approvals.rs`, today tied to an `AppHandle`), so
  every tool call would wait out the 10-minute timeout and be denied; answering
  from a notification also needs the app to attach to the already-running
  engine instead of starting a second one on the same database. Needs a device
  to build and test against.

- **Heavier document extraction (OCR / tables) for memorabilia ingest.** The
  turn-end memorabilia harvest (`agent::memorabilia_harvest`) extracts attached
  files and scraped documents via `kitty_tools::extract`, which is
  `pdf-extract` + `lopdf` for PDFs, `calamine` for spreadsheets, `quick-xml`
  for docx. Baseline is strong on **text** (~99–100% word recall on digital
  PDFs) but has **no table-structure reconstruction and no OCR** — scanned /
  image-only PDFs come back empty (flagged, not read). Deliberately not adding
  `docling` (or any OCR engine) now: it is Python + ML models, which breaks
  Kitty's Rust-only, no-Python-runtime, no-bundled-models stance (CLAUDE.md) and
  would bloat the Windows and Android bundles substantially for a marginal gain
  on the text a fact-memory actually needs. Revisit as an **optional** path (a
  docling sidecar, or a Rust OCR/table extractor) if scanned-PDF or table
  fidelity turns out to matter — the extraction seam is one function
  (`extract_document_text`), so swapping/augmenting it is localized.

- **Recipes (removed, not merely resolved).** This entry tracked the "recipes /
  skills" gap, then tracked the client-side template feature that filled it.
  Both are gone: recipes were **replaced by specialists** (delegate agents the
  model calls itself via `call_specialist`, defined daemon-side and bounded in
  wall-clock time and reasoning tokens — see CLAUDE.md). Every file this entry
  used to cite has been deleted: `src-tauri/src/config/{recipes,recipe_yaml}.rs`,
  `src-tauri/src/commands/recipes.rs`, `src/components/settings/Recipes.tsx`,
  `src/lib/recipes.ts`, and `chatStore.ts`'s `sendWithRecipe`. What users lost is
  a deterministic `/slug` shortcut; what they gained is delegation they never
  have to ask for. Kept as a tombstone because the trade is worth remembering,
  not as an open item.

- **ChatML import.** Export (`src-tauri/src/commands/export.rs`: `.chatml` +
  `.meta.json`, reasoning and the answering model per turn from the engine's
  stored history) is one-way. Re-importing a pair as a session is out of scope
  for v1.
- **macOS and Linux** are out of scope. What is Win32 today: the screenshot
  capture, the DPAPI protection of the engine's key, and the `keyring`
  backend feature.

- **Composer live markdown auto-formatting (shelved, code retained).** A
  contentEditable composer that converted `* `/`# `-`###### ` into live bullets
  and size-stepped headings as you typed, serializing back to markdown on send.
  Reverted to the plain `<textarea>` on 2026-07-19 by owner request ("disable
  the rich text editor for now, return to this later") — the feature worked but
  wasn't worth the contentEditable complexity yet. The DOM helpers and their
  unit tests are deliberately kept, unreferenced, at `src/lib/composerRichText.ts`
  and `src/lib/composerRichText.test.ts`; nothing imports them, so they cost
  nothing at runtime and aren't in any bundle. Two non-obvious findings are
  documented in their comments and worth re-reading before any retry:
  1. React's `onBeforeInput` prop is NOT the native `beforeinput` event — react-dom
     registers it as a synthetic polyfill over `compositionend`/`keypress`/`textInput`/`paste`,
     so `nativeEvent.inputType` is `undefined` and any `inputType === 'insertText'`
     check silently never fires. Attach a native listener with `addEventListener`.
  2. `Range.deleteContents()` empties a text node *in place* when both boundaries
     fall inside it, rather than removing the node — so `childNodes.length === 0`
     misses the "block is now empty" case; test `textContent === ''` instead.

- **Ship the CPython WASI guest on Android (Phase 8 finding).** `kitty-wasm`
  is an in-process MCP builtin on Android, but its 26 MB `python-3.12.0.wasm`
  guest is not bundled: `app.path().resource_dir()` there is an asset URI, not
  a filesystem path, so `bigtiny::mcp`'s `is_file()` probe fails, the
  `KITTY_WASM_PYTHON` override is left unset, and `execute_math_python`
  falls back to downloading the guest on first use. A stale
  copy *was* being packaged (11 MB compressed of the AAB) and was removed —
  packaging it as an asset achieves nothing without an
  extract-to-app-storage-on-first-run step, since wasmtime needs a real path.
  Fix is that extraction step plus pointing the env var at it; until then the
  behaviour is a first-use download, which is graceful but not offline.

  **Update 2026-08-21:** that download now actually works. It could not before
  — `guest::data_dir()` resolved to an unwritable path on Android, so every
  write failed (see docs/ANDROID.md §2.4a). This item stays open: the download
  path being functional is not the same as being offline, and bundling still
  needs the extract-to-app-storage step described above.

- **`litert-lm-rust` stays only as the source of `libLiteRt.dll`.** The
  summarizer moved to the LiteRT-LM runtime the embedder uses (1.3.0), so
  nothing calls the crate; its build script is still what downloads
  `libLiteRt.dll` and its WebGPU pieces for the `.tflite` embedder
  (EmbeddingGemma 1, kept for installs that have not downloaded
  EmbeddingGemma 2). Drop the crate, its `build.rs` import-library fix and
  those DLLs when the `.tflite` path retires.

- **Gemma 4 E2B is not offered as a choice beside LFM3.** The plan
  (`docs/SUMMARIZER_LFM3_PLAN.md`, part 5) kept it selectable for a release;
  the head-to-head showed its compaction replies unusable (0 of 9 parsed), so
  an install that has it uses it only until LFM3 is downloaded, and Settings
  offers to remove it once LFM3 is in use.

- **`lean_read_image` on a non-vision provider (item 5 follow-up, 2026-09-19).**
  The new `lean_read_image` tool is advertised to every session regardless of
  the active provider's vision capability, because the daemon tracks no
  vision/accepts-images flag per provider (user-turn images are gated only by
  Kitty's frontend). If a non-vision model calls the tool, the loop injects an
  `image_url` user turn that a strict non-vision provider will 400 on. The tool
  description says it is only useful with a vision model, but the real fix is to
  relay the Kitty provider's `accepts_images` into the daemon and gate either
  the tool advertisement or the image injection on it.
