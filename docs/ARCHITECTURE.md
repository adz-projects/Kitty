# Architecture

One-page module map with dependency direction. Arrows read "depends on" /
"calls into."

> ## One engine: BigTiny V2.
>
> - **`BigTinyV2/` is the engine Kitty runs, on both platforms.** `daemon/`
>   (the engine), `protocol/` (wire types shared with clients), `client/` (the
>   reusable Rust client Kitty links). It is multi-app: several frontends
>   (Kitty, a research pipeline, an AI notebook) attach to one instance, each
>   with its own sessions, providers, MCP servers, schedules and plugin
>   instances. It is on the 3.x line (3.1.6, API version 3, as of Kitty 1.8.0); changes
>   made for Kitty are additive and app-scoped, because other apps share it.
> - **`plugins/bigtiny_rust/` (V1) is frozen and unused.** Nothing builds or
>   links it; it is kept only as a rollback path. A V1 install's data is
>   brought across by Kitty's one-click import (`commands/v1_import.rs`).

## Rust (`src-tauri/src/`)

```
lib.rs (app setup, window creation, generate_handler! list;
  │     `kitty.exe --uninstall-cleanup` is handled first → uninstall.rs)
  │
  ├─► windows.rs, tray.rs, hotkey.rs        chrome: windows (overlay geometry per
  │     screenshot.rs                        monitor), tray states, global shortcuts,
  │                                           Win32 region capture  [desktop only]
  │
  ├─► lifecycle/                             finding and keeping the engine
  │     mod.rs            start_stack / attach / re-attach
  │       ├─► bigtiny_v2.rs       attach to (or spawn) the shared engine  [desktop]
  │       ├─► bigtiny_embedded.rs host the engine in-process              [Android]
  │       ├─► bigtiny_app_key.rs  register as app `kitty`; verify / reclaim the key
  │       ├─► bigtiny_env.rs      the start-up env both hosts pass (SpawnSnapshot)
  │       ├─► bigtiny_proc.rs     /api/health probe, per-launch registration token
  │       ├─► health.rs           status loop (also run the moment an engine is
  │       │                        attached); re-attaches when the engine moved
  │       ├─► engine_restart.rs   safe restart (POST /api/admin/restart), queued
  │       │                        while other apps or Kitty's own turns are busy
  │       ├─► memory.rs           per-app memory plugins on/off (embedding model
  │       │                        on disk AND the user's toggle)
  │       ├─► decider.rs          the decision model: Settings + Kitty's
  │       │                        tool-group catalog → /api/apps/me/decider
  │       ├─► overnight.rs        the overnight learning window →
  │       │                        /api/apps/me/overnight (docs/MEMORY_OVERNIGHT.md)
  │       ├─► wake_task.rs        the Windows task that wakes the PC for it  [desktop]
  │       ├─► embedding.rs        is the embedding model on disk
  │       └─► app_events.rs       the /api/apps/me/events listener: approvals,
  │                                schedule runs, session titles, cartridge
  │                                runs (`cartridge://progress`)
  │
  ├─► approvals.rs                           which tool calls are answered
  │                                           automatically, the "always allow"
  │                                           scope, the pending list
  │
  ├─► bigtiny/                               REST/SSE client — the only chat backend
  │     client.rs      BigTinyClient: base URL + X-API-Key + JSON helpers
  │     sessions.rs    session CRUD, paging, search, replay as chat://* events
  │     stream.rs      POST .../send SSE → chat://* events (+ attach to a turn
  │                     running elsewhere), notices, tool results
  │     turn_text.rs   how a user turn is laid out (documents, file list) and
  │                     parsed back for replay
  │     debate.rs      `/debate`: the moderator brief and the panel armed for
  │                     the turn (pasted items saved to <chat>/debate/)
  │     cartridges.rs  the engine's cartridge commands (`/critique`,
  │                     `/deepresearch`, ...): lists them, starts a run with
  │                     attached files read to text (`kitty-doc`), reruns one
  │                     as another variant, lists and stops a chat's runs
  │     schedule.rs    `/schedule`: marks the chat, sends the brief (date, folders,
  │                     existing tasks, rules); checks a `propose_schedule` plan
  │                     (calendar rule or interval, in words) and saves it on
  │                     approval, with an optional test run; checks and applies a
  │                     `propose_schedule_change` (update, pause, resume, delete)
  │     ssh.rs         `/ssh`: marks the chat with its server, sends the brief;
  │                     runs `ssh_inspect` reads unasked, the plan card, and
  │                     approved scripts (copy + log in <chat>/ssh-runs/), then
  │                     records each result for the engine's tool
  │     kitty_specialists.rs  the `debater` specialist, the old `critic` deleted, and
  │                     extractor/analyst switched off for Kitty (once, after
  │                     each MCP self-heal)
  │     providers.rs   sync every setup's card into the engine (one row each)
  │     specialists.rs, mcp.rs (bundled servers self-heal), pathway.rs,
  │     memorabilia.rs, effort/ (ladder, detect), vision.rs, context_window.rs
  │
  ├─► config/                                app config (%APPDATA%/Kitty/config.json;
  │     mod.rs         Config, load/save,      app-private dir on Android);
  │                     patch (merge patch)     every save emits config://changed
  │     providers/     providers (a service, its key, its checked models),
  │                     setups.rs (a checked model with its own name,
  │                     thinking level, context length and prompt; its card
  │                     is `Config::card`), debate.rs (the Debate panel's
  │                     seats, each synced as a provider row of its own),
  │                     the card → provider → setup
  │                     migrations, network tier, secrets, endpoint scheme
  │                     probing, connection test
  │
  ├─► ai_models/                             a provider's models described from the
  │     mod.rs         OpenRouter catalog: ranked (intelligence less age),
  │                     $/$$/$$$ price bands
  │     defaults.rs    the suggested model (the first default, and the one
  │                     checked when a long list is fetched)
  │
  ├─► context_menu.rs                        WebView2's own right-click menu
  │                                           suppressed and bridged to Kitty's;
  │                                           browser keys off [Windows]
  │
  ├─► models/                                helper-model downloads (no AppHandle):
  │     download.rs    resumable HuggingFace fetch: .part + sha256 + rename,
  │                     cancel, licence errors, unfinished downloads
  │     gguf.rs        minimal header read for the model card
  │
  ├─► openrouter/                            catalog (cost tier, tool support)
  │
  ├─► ssh/                                   the OpenSSH client, for `/ssh`
  │     hosts.rs       Kitty's servers (aliases in ~/.ssh/config, sudo mode,
  │                     last test) in remote_hosts.json; config parse/append
  │     setup.rs       Add remote host: Kitty's key, host-key scan + trust, key
  │                     install window, connection probe
  │     readonly.rs    whether an inspect command only reads
  │     run.rs         one command, or a script: mktemp, scp, bash -n, run
  │                     (sudo -n / -S), streamed output, Stop that ends the
  │                     script's process group on the server [desktop]
  │     diff.rs        where a script installs its files, the server's copies
  │                     (read-only), and the changed lines for the card
  │
  ├─► commands/                              #[tauri::command] handlers — thin
  │     session/ provider.rs export.rs scheduled_tasks.rs v1_import.rs
  │     models.rs mcp_servers.rs incoming.rs setup.rs ... (no business logic)
  │     resume.rs            the last chat and unsent text, kept in a small file
  │
  ├─► android/                               Kotlin bridge [Android only]: secrets,
  │                                           notifications, share/notification
  │                                           intents, foreground services, SAF
  ├─► notifications.rs                       toasts (a channel per event on
  │                                           Android) + tray state
  ├─► working.rs                             what Android's notifications about a
  │                                           chat say (pure)
  ├─► uninstall.rs                           purge Kitty's data at uninstall
  ├─► log_capture.rs, wizard.rs, util.rs
  │
state.rs        AppState (managed Tauri state): config, the engine handle,
                StackStatus, in-flight sessions, pending approvals, downloads.
```

**Local inference** is embeddings for memory on both platforms, on LiteRT linked
into the engine (`BigTinyV2/daemon/src/litert/`), and on Windows only the local
summarizer, LFM3 on a `llama-server` process the engine starts and stops
(`BigTinyV2/daemon/src/llama/`: `plan.rs` picks the device and the order of
fallback, `server.rs` is the process, `mod.rs` the summarizer).
`litert/summarizer.rs` stays for installs whose older `.litertlm` model has not
been replaced yet. Which model an app summarizes with is
its own choice (`agent/summarizer_model.rs`, `/api/apps/me/summarizer-model`;
Kitty's `config/providers/summarizer.rs` and Settings → Helper Models). There is no local chat, and no Ollama module: `provider_type:
"ollama"` survives only as a *remote* endpoint dialect.

**Hosting.** Desktop attaches to a shared `bigtiny2-daemon.exe`
(`lifecycle/bigtiny_v2.rs` over the `bigtiny2-client` crate): it reads the
handshake, proves the process is a V2 engine, and spawns one under a lock only
when none is running. Kitty registers as the app `kitty` and keeps its key in
the Credential Manager; a lost key is reclaimed with the handshake's
registration token, keeping Kitty's data. Nothing in Kitty kills the engine:
another app may be mid-turn. A settings change that only applies at start-up
asks the engine to restart itself (`POST /api/admin/restart`), which it does
only when no other app is attached or busy; otherwise the change waits and the
hub says who is in the way ("Restart anyway" forces it). Android links the same
engine and hosts it in-process (`bigtiny_embedded.rs`), because Android 10+
will not `exec()` a binary from app storage; there, start-up settings apply the
next time Kitty starts. Both sit behind the same HTTP boundary, so nothing
above `lifecycle/` knows which it has.

**The first app to start the engine decides its start-up settings**
(summarizer, token management, specialist limits). Settings → Advanced says
when that app was not Kitty. Anything that must differ per app lives in the
engine's per-app tables instead (e.g. `app_plugins`, which is how memory is
switched per app without a restart).

**Events.** Chat streams arrive per turn (`/api/chat/{id}/send`, 15 s
keepalives). Everything else Kitty needs to hear about, for any of its chats,
arrives on one app-scoped stream (`/api/apps/me/events`, `app_events.rs`):
approvals waiting (answered automatically when safe, otherwise put in front of
the user — inline if the chat is on screen, a blocking dialog otherwise, and the
overlay is summoned if no Kitty window is visible), scheduled runs, titles.

Dependency direction is top-to-bottom: `commands/` calls into
`lifecycle/`/`config/`/`bigtiny/`, never the reverse.

## Frontend (`src/`)

```
windows/{hub,overlay,screenshot-select}/App.tsx  one entry point per window label
  │   hub = chat + saved chats + settings + wizard, routed by `routeStore`
  │         (Android's whole UI, and desktop's full window; `overlay` and
  │          `screenshot-select` are desktop-only)
  │
  ├─► components/hub/        ChatWorkspace, HubBanners (engine restart waiting,
  │                          hotkey failure, V1 import), MobileDrawer (Android)
  ├─► components/chat/       Composer, MessageList/MessageItem, MessageActions,
  │                          ThinkingBox, ApprovalPrompt + ApprovalModal,
  │                          ToolCallCard, OutputCards (what a turn left in
  │                          `outputs/`), ProviderBadge + BranchToProvider
  │                          (handoff gate), ChatHeaderMenu — shared by
  │                          overlay and hub (rule 5)
  ├─► components/sessions/   SessionList (paged, searchable) — the sidebar on
  │                          desktop, the menu drawer on Android
  ├─► components/settings/   one panel per Settings section (Tool permissions
  │                          lists "always allow" rules); access/ has the
  │                          On / Ask / Off rows the provider form, the setup
  │                          form and the MCP server dialog share;
  │                          WebSearchCard has web search with its keys
  ├─► components/artifacts/  ArtifactsPane — the drawer over the hub's right edge
  │                          (a bottom sheet on Android) listing the chat's
  │                          `outputs/` folder; never opens by itself
  ├─► components/shared/     Dialog (focus trap, Escape/Back), ConfirmDialog
  │                          (confirmDialog(), typed confirmation), FormScreen
  │                          (a Settings form: a dialog on desktop, full
  │                          window for a long one in FormSections, a screen
  │                          under the tabs on Android, swiped back), Banner,
  │                          ErrorDetail, StackStatusView, ContextMenu (the
  │                          window's one right-click menu; surfaces register
  │                          with `lib/contextMenu.ts`)
  ├─► components/wizard/     first run; repair opens at the broken step
  │
  ├─► stores/                zustand — render state only (rule 3)
  │     chatStore.ts (+ chat/ pure helpers), approvalStore.ts (every chat's
  │     waiting approvals), sessionStore.ts, stackStore.ts, routeStore.ts,
  │     adaptivePathwayStore.ts, mobileUiStore.ts, artifactsStore.ts (drawer
  │     open/unseen + the `outputs/` listing, tagged by the chat's cwd)
  │
  └─► lib/
        ipc.ts        the ONLY file that calls invoke() — typed wrappers
                      around every command, plus event listeners
        outputs.ts    the `outputs/` folder: path mapping, new-or-changed
                      diff, file-type labels
        types.ts      TS mirrors of Rust structs (kept in sync by hand)
        escapeStack.ts / backDismiss.ts   Escape and Android Back close the
                      topmost layer first
        incoming.ts   shares and notification taps from Android
        resume.ts     Android: reopen the last chat, keep unsent text per chat
        handoff.ts, relativeTime.ts, pasteFiles.ts, platform.ts, ...
```

`lib/ipc.ts` is the chokepoint CLAUDE.md's "webview never fetches localhost
directly" rule depends on.

## Plugins (`plugins/`)

See `docs/PLUGINS.md` for the pattern. `kitty-tools`, `kitty-web` and
`kitty-wasm` (Rust) are MCP servers registered in the engine's own
`/api/mcp/servers` (`bigtiny::mcp::ensure_builtin_servers`), not spawned by
Kitty; on desktop they are bundled executables (`externalBin`), and on Android
they run in-process (`transport: "in_process"`), configured through an explicit
`InProcessConfig` rather than the process environment. `python plugins/build.py`
builds them and the engine, and `--verify-manifest` checks the committed
binaries match their source.

- **`kitty-tools`**: 21 tools on desktop, 20 on Android (no `lean_shell`)
  — workspace, files, the folder search (`lean_file_search`), Word, Excel (reading, and writing through
  `office-check`'s IronCalc writer), PDF, the office check
  (`plugins/office-check/`, also linked by the engine's
  `agent/office_notes.rs`), the download list, the shell,
  document handles, image reading — plus 4 visualization tools (table, SVG,
  chart, Mermaid) behind their own toggle. The scratchpad tools are off unless
  `KITTY_SCRATCHPAD_ENABLED` is set; the engine's `plan` tool
  (`docs/PLAN_AND_COMPACTION.md`) replaces them. `lean_cache_view`, `_delete`
  and `_clear` are off the list: the engine clears a chat's downloads after
  24 idle hours. File edits hold a per-file lock (`kitty-doc/src/file_lock.rs`)
  and keep the file's encoding; see `docs/file-tools-review.md`.
- **`shell-policy`**: a library, not a server. It sorts a `lean_shell`
  command into a read (one command from the OS read list) or a write and
  finds the paths it reaches; the engine (`agent/shell_scope.rs`) and Kitty
  (`approvals::decide_shell`) both judge with it, and kitty-tools writes the
  shell's description from its read list. See `docs/shell-tools-review.md`.
- **`kitty-web`**: `lean_web_search`, `lean_web_search_read_chunk`,
  `lean_web_scrape`, `lean_web_find_document`. Firecrawl's search with
  Wikipedia by default (key-free, or with the user's Firecrawl key); Brave
  when a key is configured; DuckDuckGo and Bing as a relevance-checked last
  resort (`firecrawl.rs`, `wikipedia.rs`, `relevance.rs`). The scraper reads a JavaScript page's embedded data
  (`embedded.rs`), falls back to its AMP/WordPress/feed version or the Wayback
  Machine (`alternates.rs`), and lists the document files a page links or
  hides (`discover.rs`). Given `path`, `lean_web_scrape` saves the page or
  document to that file itself (`scrape::web_scrape_to_file`).
- **`kitty-wasm`**: 3 tools running Python or any WASI module in a wasmtime
  sandbox.

Two plugins are plain libraries, linked rather than run: **`kitty-doc`** (the
document code, under kitty-tools, in Bacon, and in Kitty itself, which reads an
attached file to text for a cartridge run) and **`kitty-critique`**, the old
`/critique` playbook, which only Bacon still links until it moves to the
cartridge route.

## Cartridges

`/critique` and `/deepresearch` are **cartridges**: commands the engine runs
from a definition (`BigTinyV2/cartridges/<id>/`, spec in
`docs/CARTRIDGES.md`) rather than code in either app. Kitty knows none of them
by name:

- **The command list** comes from the engine (`list_cartridges`, cached in
  `stores/cartridgeStore.ts`, refetched on `config://changed`) and is merged
  into the composer's own commands (`lib/slashCommands.ts`); the hint says
  what the command takes and how to ask for its other variant
  (`lib/cartridges.ts`).
- **Sending** a cartridge command starts a run instead of a turn
  (`start_cartridge` → `POST /api/chat/{id}/cartridge`). Pasted chips go as
  documents, attached files are read to text first, and the message Kitty
  composes (`turn_text::compose`) is what the chat stores, so the chips come
  back on reload. The overlay starts the run in a new chat and opens it.
- **`CartridgeRunCard`** follows `cartridge://progress`: the variant and why
  it was chosen (nothing for the default, so a critique never says
  "oneshot"), the stages when there are several, one line on what it is doing
  with a pulsing dot and the time since the run started, a warning when it
  has been silent for minutes, Watch and Stop. Watch opens the stage's own
  session, which reads its transcript and then joins the turn where it is
  (`/stream?from=now`), so the model's writing streams in. At the end the
  card reloads the chat once for the deliverable and offers "New chat from
  this" (a new chat with the deliverable as a document chip) and the other
  variant (`rerun_cartridge`). The chat takes no turn while a run is going,
  and Regenerate on a deliverable reruns it. The engine names a run's chat
  from its request and document.

The two memory engines — behavioural (`plugins/adaptive-pathway_rust`) and
factual (`plugins/memorabilia_rust`) — are linked into the engine and hosted per
app. They run only when the embedding model is on disk and the user has them
on; Kitty switches them per app (`PUT /api/apps/me/plugins/{plugin}`), which
takes effect at once. Adaptive Pathway learns from the dialogue; Memorabilia
learns only from the documents a turn brings in (pasted text, attached files,
scraped pages — `agent::memorabilia_harvest`). Each can be erased entirely from
Settings. Memorabilia and specialists are off on Android.
Adaptive Pathway's `privacy.rs` keeps email addresses, usernames, passwords and
phone, account or ID numbers out of both learning and recall.

**What keeps a long turn short** (engine, `BigTinyV2/daemon/src/`; the plan and
its measurements are `docs/HARNESS_FOCUS_PLAN.md`): `agent/repeats.rs` shortens
an item a tool already returned this turn and counts what searches brought;
`agent/checkpoint.rs` is the 20-step message, with those facts in it;
`plan/mod.rs` carries a step's `finding` forward. None of it applies to a
cartridge run (`chat_notes` in `agent/loop_.rs`). `agent/title.rs` names chats.

## Cross-cutting: who is the source of truth

1. **Conversations, schedules, providers as the engine uses them, MCP
   registrations, approval rules** → the engine. The frontend's `messages[]`
   is a reconstruction from `chat://*` events, never persisted app-side.
   Providers are Kitty's (`config.json` + secret store). A provider holds the
   models it offers and the ones the user checked; a *setup* is one checked
   model with its own name, thinking level, context length and system prompt.
   Each setup's card is synced into the engine as one provider row (chats,
   schedules and specialists pin a setup). Reasoning ladders are stored per
   provider and model (`effort_caps`), shared by the setups on that model.
2. **Settings** → `config.json`, written through `patch_config` (only the
   fields that changed), with `config://changed` telling every window.
3. **Secrets** → never `config.json`, never the webview. Desktop: Windows
   Credential Manager (`keyring`, service `kitty`); the engine seals the
   provider keys it holds with a key it keeps DPAPI-protected
   (`encryption.key.dpapi`). Android: AES-256-GCM under a non-exportable
   AndroidKeyStore key (`src/android/secrets.rs` over `SecretStore.kt`), which
   also holds the in-process engine's key.

## Cross-cutting: permissions

What a provider's models may do, from the form to the tool call:

1. `config/providers/access.rs` holds the table of capabilities (label, help,
   section, suggested levels). `get_access_options` sends it to the forms with
   the user's MCP servers; nothing in the frontend names a capability.
2. The levels are saved on the provider. `complete` fills in what a stored one
   lacks at start-up, so a capability added later gets its suggested level.
3. Each card (`Setup::card`) carries the stricter of its provider's and its
   setup's levels into its engine row as `config.access`.
4. The engine's `agent/access.rs` works out the session's levels as a turn
   starts (full access, a specialist's ceiling), takes memory, specialists and
   the working folder out of the session where they are off (each message saved
   meanwhile is marked `no_learn`), leaves tools out of the list, and judges
   every call. A file outside the folders that a call is allowed is granted to
   the tool servers for that call alone (`mcp/kitty_grants.rs`, `admit`).
   Kitty never decides a call that has a level; it shows the ones the engine
   asks about (`lifecycle/app_events.rs`).

Google's capabilities and the switch of each Google account
(`google_account:<id>`) travel the same way, except that one not named is off,
and that `agent/access.rs` leaves them to `google/tools.rs`: one search covers
several services, each at its own level.

**Adding a capability**: an id in `bigtiny2_protocol::access`, what needs it
in the engine's `agent/access.rs` (`needs`, `describe`), and a row in
`CAPABILITIES`. The form, the setups, the start-up fill-in and the engine row
follow from those.

## Cross-cutting: Google

See `docs/GOOGLE_PLAN.md`. The model sees Kitty's own tools, three that read
and nine that change something, which call Google's MCP servers:

- **`plugins/kitty-google/`**, a library the engine links: the MCP client
  (`client.rs`), sign-in (`oauth.rs`), the permissions asked for (`scopes.rs`),
  each service's queries and answers (`read.rs`), and what makes a thing at
  Google private (`write.rs`).
- **The engine's `google/`**: `mod.rs` keeps the accounts (sealed rows in
  `google_accounts`), refreshes tokens one at a time per account and marks the
  chats that hold something from Google; `sign_in.rs` waits for the browser;
  `tools.rs` plans each look (what is on, what asks, what is left out);
  `actions.rs` prepares a change from what is at Google now, asks where it
  must (Kitty's card first; that yes also answers Google's first form) and
  carries it out;
  `guard.rs` decides what a marked chat asks about.
- **Kitty**: `commands/google.rs` reads the client file, opens the browser and
  saves the levels; `components/settings/Google.tsx` and `settings/google/` are
  the page; `GooglePrompt` is the approval card, drawn from the pending
  action's `card`; `GoogleAccounts` and `googleChatStore` keep a chat to some accounts. No secret
  reaches the webview or `config.json`. On Android the sign-in uses a Web
  client and `turn_service` keeps the process awake behind the browser.

## Cross-cutting: right-click menus and Ctrl+F

WebView2's own menu never shows (`src-tauri/src/context_menu.rs`, after
Bacon's). Each window's `ContextMenuRequested` is handled in Rust (`Handled`
plus a deferral) and the native items worth keeping — spelling suggestions,
Add to dictionary, Cut/Copy/Paste, Paste as plain text, Select all — go to that
window as `context-menu://requested`; `ContextMenu.tsx` draws Kitty's menu and
answers with `context_menu_choose(id | null)`, so a native item is run by
WebView2 itself. **Never `preventDefault` the DOM `contextmenu` event on
Windows** (WebView2 would not raise the request). Surfaces register providers
on their element (`registerContextMenu` / `useContextMenu`): messages (link,
code block, copy, branch, regenerate, export, find), chat-list rows, output and
artifact cards. Anything else gets the native editing items in a field, Copy on
a selection, and otherwise no menu. Android keeps the system's long-press.

Browser accelerator keys are off, so Ctrl+F is Kitty's: it opens the chat's
find bar (`FindBar.tsx`, `lib/findInPage.ts`), which paints matches with the
CSS Custom Highlight API and renders every message while open (no
virtualization, no `content-visibility`), so every match can be found.
