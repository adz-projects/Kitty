# Internal plugins

Kitty ships most subsystems as **internal plugins**: independent, tested
packages, frozen to standalone Windows `.exe`s at build time and bundled via
Tauri's `externalBin` mechanism. End users need no Python, `uv`, `pip`, or
Rust toolchain — see `plugins/README.md` for the directory layout and how to
add a new plugin; this file covers the *pattern* in more depth. The engine
itself (BigTiny V2, the Rust crate at `BigTinyV2/daemon/`) is built and
bundled the same way, even though it isn't a "plugin" in the
tool-augmentation sense — see `docs/bigtiny-backend.md`. (`plugins/bigtiny_rust/`
is the frozen V1 engine; nothing builds it.)

**As of 0.5.0 every bundled binary is Rust**, built with plain
`cargo build --release` — `kitty-tools`, `kitty-web`, `kitty-wasm`, and the
`bigtiny` daemon (which statically links **two** memory engines: the
behavioral-memory engine at `plugins/adaptive-pathway_rust/` and the
declarative factual-memory engine at `plugins/memorabilia_rust/`). No
PyInstaller step and no Python runtime is involved in a release build any
more; `plugins/build.py` remains only because it owns the target-triple naming
convention `externalBin` expects.

`plugins/memorabilia_rust/` is the newest of these and is wired in exactly
parallel to `adaptive-pathway_rust`: a non-workspace path dependency of the
daemon (`BigTinyV2/daemon/Cargo.toml`), hosted per app by
`BigTinyV2/daemon/src/plugins/memorabilia_host.rs`, exposing two read-only
lookup tools (`memorabilia_search`, `memorabilia_read_item`) through BigTiny's
in-process MCP registry, and registered from Kitty by the same
`bigtiny::mcp::ensure_builtin_servers` path (the `"memorabilia"` row). Its
enable flag rides the `BIGTINY_MEMORABILIA__ENABLED` env var, and its Settings
surface is the "Memorabilia" pane (`src/components/settings/Memorabilia.tsx`).
Both memory engines are switched **per app** (`PUT /api/apps/me/plugins/{plugin}`,
from `src-tauri/src/lifecycle/memory.rs`), on only when the embedding model is
on disk and the user has them on; the `BIGTINY_*__ENABLED` variables are just
the engine's start-up defaults.
It was vendored in from a previously-standalone repo; there is nothing
process-shaped to spawn or supervise, only the compiled-in crate.

This is not a deviation from "the exception, by design" framing (CLAUDE.md's
stack section): a frozen Rust binary has *less* runtime surface than a frozen
Python one (no interpreter, no onefile self-extraction latency), so it fits the
same externalBin-bundled-plugin slot even more comfortably. The Python freeze
pipeline described below is retained only as a record of how the retired
plugins were built; `plugins/build.py`'s `kind` field still accepts
`"python"` should a future plugin need it, but no target uses it and every
Python plugin's source has since been deleted.

## Why frozen `.exe`s, not a bundled Python runtime

The alternative (embed CPython + pip-install deps at first run) was
considered and rejected: it still requires shipping and provisioning a full
Python environment on the user's machine, just relocated — it doesn't remove
the dependency, only hides where it lives. A frozen binary has zero runtime
dependency on anything Python-related. The same reasoning applies to
`kitty-tools`'s Rust build: a `cargo build --release` output has zero runtime
dependency on a Rust toolchain.

## The two integration shapes, and why plugins are wired differently

| | HTTP sidecar (no current example — see note) | `kitty-tools` / `kitty-web` / `kitty-wasm` |
|---|---|---|
| What it is | HTTP sidecar (FastAPI/uvicorn) | stdio MCP server |
| Who spawns it | **Kitty** (`lifecycle/adaptive_pathway_proc.rs`) | **BigTiny** |
| Who monitors it | Kitty (health loop, `ManagedProcess`) | BigTiny (its own `/api/mcp/servers` status) |
| Registered via | Config field + Kitty's own process spawn | `bigtiny::mcp::ensure_builtin_servers` (upserts BigTiny's `/api/mcp/servers`) |
| Rust wiring | `lifecycle/<name>_proc.rs`, `commands/<name>.rs`, an HTTP client module | `bigtiny/mcp.rs`, `commands/mcp_servers.rs` — no lifecycle file, no `ManagedProcess` |

> **Note:** the Kitty-managed-sidecar column has no current occupant. Its
> only example was the Python `adaptive-pathway` sidecar, retired once the
> behavioral-memory engine moved into the engine. Even the engine is not
> Kitty-managed any more: on desktop it is shared by several apps, and Kitty
> only attaches to it (`lifecycle/bigtiny_v2.rs`), starting it when none is
> running but never supervising or killing it. The column is kept because the
> "two supervisors racing to own one child" hazard below is the reason the
> split exists, and that hazard outlives any one example.

**This split is deliberate, not incidental.** A plugin that BigTiny itself
spawns (any stdio MCP server) should *never* also get a Kitty-side
`ManagedProcess`/health-probe — that would be two supervisors racing to own
one child process. Decide which category a new plugin falls into before
writing any Rust wiring:

- **Kitty-managed process** (HTTP sidecar, background daemon Kitty talks to
  directly): a `lifecycle/<name>_proc.rs` with `spawn`/`ensure_running` +
  `probe_health`, a `ManagedProcess` field in `AppState`, commands for
  status/restart/enable. Think twice first: a process Kitty owns dies with
  Kitty, and anything another app might share must not.
- **BigTiny-managed MCP server** (stdio MCP server): follow the
  kitty-tools / kitty-web / kitty-wasm pattern — no lifecycle file, just an
  entry in `bigtiny::mcp::ensure_builtin_servers`'s upsert (registers/updates
  it in BigTiny's `/api/mcp/servers` by name) and a Settings toggle. BigTiny
  owns the process entirely.

### A third shape: in-process MCP server (exec()-restricted hosts)

Both shapes above assume the host can spawn a child process. That's false on
Android (10+ blocks `exec()` of anything in an app-writable directory), which
rules out `kitty-tools`' stdio subprocess the way desktop runs it. For that
case, the engine has a third `TransportType::InProcess` (`models/mcp.rs`):
the server runs as a Rust library linked directly into the daemon, connected
over an in-memory duplex pipe (`mcp::client::connect_in_process`) instead of
a child's stdin/stdout — see that method's doc comment for why `rmcp`'s
client side genuinely can't tell the difference between the two, and doesn't
need to. `mcp::builtin::connect` is the registry: a DB row with
`transport: "in_process"` and `command` set to a logical name (`"kitty-tools"`,
today) is what an in-process host upserts instead of a `stdio` row pointing
at a bundled exe — everything downstream (`mcp::manager`'s enable-toggle,
connect-timeout, and evict-stale-on-failed-reconnect handling) is identical
either way.

This is why `kitty-tools/Cargo.toml` already has a `[lib]` target alongside
its `[[bin]]`: the engine depends on it directly (`BigTinyV2/daemon/Cargo.toml`)
for `serve_in_process(stream, InProcessConfig)` — the exact same server and tool
router `main.rs` serves over stdio, just handed a different stream and an
explicit configuration. In-process, the configuration (grant roots, plugin
home, the visualization flag, the Brave key, the wasm guest paths) comes from
the MCP row's env map, converted by the engine's `mcp::builtin::connect` —
never from the process environment, which would be shared by every app and
every server in the process. The stdio `main` builds the same
`InProcessConfig` from its own environment, so there is one code path. The
two sides may pin *different* versions of `rmcp` and that's fine: the two sides
of the duplex pipe only ever exchange serialized JSON-RPC bytes, never Rust
types, so the version mismatch never has to resolve.

**Known, accepted tradeoff**: `kitty-tools/Cargo.toml`'s `[profile.release]`
(`opt-level = "z"`, fat LTO — tuned for its life as a small frozen exe) only
takes effect when cargo is building `kitty-tools` itself at the workspace
root. As a path dependency of the engine it silently inherits whatever
profile that build uses instead. Not worth hoisting both crates into a
shared Cargo workspace to fix — that would reverse this file's explicit
"deliberately not a workspace member" stance above (MSRV isolation,
`panic = "abort"` not leaking from `src-tauri`), and the size/speed
difference is unlikely to matter once `kitty-tools` is linked into a full
app binary rather than shipped standalone.

Three servers are wired into `mcp::builtin` today — `kitty-tools`,
`kitty-web` and `kitty-wasm`, all listed in `mcp::builtin::BUILTIN_SERVERS`
(a test asserts every advertised name actually connects). A future one
follows the same recipe: give it a `[lib]` target with its own
`serve_in_process` entry point, add it as a dependency of the engine, and
add one match arm to `mcp::builtin::connect` — nothing in `mcp::manager`,
`mcp::client`, or the DB schema needs to change.

## Each chat's tool files

kitty-web, kitty-tools and kitty-wasm keep what they make for a chat in a
folder of that chat's own, under the plugin home the engine gives each app:

```
<plugin home>/.cache/kitty-chats/<chat>/
    downloads/    lean_web_scrape's cached files; lean_cache_list; Python's /cache
    searches/     lean_web_search's saved result sets
    download-sources.jsonl   where each download came from (kitty-web writes it)
    scratchpad/   the scratchpad tools' file (off unless KITTY_SCRATCHPAD_ENABLED)
```

`<chat>` is the session's `tool_scope` metadata, else its own id: a
specialist, a cartridge stage and a branch work in the folder of the chat
they were made for. The engine sends it as a hidden argument, `_kitty_chat`,
on every call to these three servers (and to no other), after approval and
display; a value the model supplies is removed first, and the servers accept
only 1 to 64 letters, digits, `-` or `_`. Each server takes it out of the
arguments in its `call_tool` and carries it in that call's configuration
(`config::take_chat`, `InProcessConfig::chat_dir`). A session's allowed set
holds its own chat's folder under each of its app's servers, and no longer
the engine's data folder or the old shared caches
(`.cache/lean-goose-mcp`, `.cache/kitty-search-offload`,
`.cache/kitty-tools-scratchpad`): those let any chat of any app read, write
and delete every other chat's files. Deleting a chat removes its folder once
no session still works in it (`sessions::tool_scope_in_use`).

`downloads/` and `searches/` are a cache. Once every session working in a chat
has been idle for 24 hours (`sandbox::CHAT_CACHE_IDLE`), the engine removes
both (`MCPManager::sweep_idle_chat_caches`, at start-up and hourly); a folder
no session works in counts as idle. `download-sources.jsonl` stays: one line
per download, `{"file", "url", "at"}`, appended by kitty-web, so a reader
asked for a cleared file says it was cleared and names the URL to scrape
again (kitty-doc's `envelope::cleared_download_hint`), `lean_cache_list`
gives each download's source, and Python's file hint says the downloads went.

Files in the old shared folders stay on disk, but a chat reaches them only by
asking. A server called without a chat (standalone use, Bacon) keeps the
shared folders and gives Python no `/cache`. The extracted-document cache
(`doc_store`, under `.cache/lean-goose-mcp/documents`) stays per app: it is
keyed by a file's fingerprint and no tool lists it.

## `kitty-web` and `kitty-wasm`: the Rust replacements for the Python plugins

Both are Rust `rmcp` servers built exactly like `kitty-tools` (stdio binary on
desktop, in-process elsewhere), and both keep their predecessors' **tool names
and response envelopes byte-identical** — adaptive-pathway keys learned
routing on the literal name string, and the JSON envelope is the model's
prompt-visible contract.

**`kitty-web`** replaces `kitty-docs-web`'s three web tools (`lean_web_search`,
`lean_web_search_read_chunk`, `lean_web_scrape`), preserving the count-tiered
Brave-preferred behavior and the offload/keyword-index modes. Two deliberate
substitutions: `ddgs` has no Rust equivalent, so DuckDuckGo is scraped from its
own no-JS HTML endpoint (`parse_ddg_html` is written to degrade, not fail, when
that markup drifts — and `tests/live.rs` is how the drift gets noticed); and
`trafilatura` is replaced by `scraper` boilerplate-stripping plus `htmd`.

One addition beyond the Python original: **Bing is scraped as a co-equal
key-free engine** alongside DuckDuckGo, and `src/ratelimit.rs` paces both
process-wide. DuckDuckGo challenges an unauthenticated scrape under concurrent
load and serves that challenge with **HTTP 202**, which passes
`is_success()` — so it used to parse as a real page with no results and get
reported to the model as `NO_RESULTS` ("try a broader query"), which made the
model reword and retry and drove the challenge rate higher still. A scraped
engine's failure must be reported as `blocked`, and one scraped engine is not
a dependable tier on its own.

**Since kitty-web 1.6.0 the scraped engines are the last resort.** Measured
on 2026-12-15 from a throttled address, DuckDuckGo challenged every request
and Bing answered half of ten ordinary queries with pages matching one word
of the query, with nothing on the page to say it was degraded. Key-free
search is now **Firecrawl's `/v2/search`** (no key: at most 5 results a call,
an unpublished daily cap per address; a 429 pauses it until the reset) with
**Wikipedia's search API** beside it for reference questions. DuckDuckGo and
Bing are asked only when neither Brave nor Firecrawl produced anything, and
their results (and Wikipedia's) pass `src/relevance.rs`: a result must
contain at least half of the query's content words, both of two. The user can
add a Firecrawl key (`FIRECRAWL_API_KEY` on the row's env, keyring account
`firecrawl-search`), which lifts the 5-result limit and the daily cap, and
an email or web address of their own for Wikipedia's user agent
(`KITTY_WEB_CONTACT`, from `Config::web_contact`), which raises Wikipedia's
limit from 10 searches a minute to 200. Neither is needed.
`output_format="text"` is honored by rendering the extracted Markdown to plain
text (`scrape::markdown_to_text`).

**`kitty-google`** is a library, not a server: the engine links it for the
in-process `google` server (`BigTinyV2/daemon/src/google/`,
`docs/GOOGLE_PLAN.md`). It is not in `build.py`; a change to it means a new
engine binary. `cargo run --example trial` tries it with a real account.

**`kitty-docs-web` is retired.** Its web tools moved to `kitty-web`; its PDF
(PyMuPDF) and Excel (openpyxl) tools moved to `kitty-tools`, implemented on
`pdf-extract`/`lopdf` and `calamine` respectively
(`plugins/kitty-tools/src/tools/{pdf,excel}.rs`).
Its Python source has been deleted, as have `replacement-mcp` and
`brave-mcp-search` — the ports are verified and shipping, and git history
holds the originals. Excel is read-only by
design — spreadsheet *writes* go through the existing `lean_file_*` CSV tools,
so no lossy xlsx writer crept into the small frozen `kitty-tools` binary.

**`kitty-wasm`** replaces `wasm-math-mcp` outright. That plugin was neither
WebAssembly nor a set of math tools: it exposed one tool,
`execute_math_python`, running arbitrary Python in a `multiprocessing` worker
behind an AST allowlist. `kitty-wasm` is what the name always described — a
real wasmtime + WASI sandbox. The security model is genuinely different rather
than reimplemented: instead of inspecting Python source for forbidden
constructs (a denylist over a dynamic language), the guest simply has no
capability it isn't handed — no network, no filesystem beyond explicit mounts,
and runtime-enforced ceilings on wall-clock time and memory. `import os;
os.system(...)` is not dangerous there because there is no OS to reach.

Four things about `kitty-wasm` are worth knowing before touching it:

- **What Python can reach.** The chat's folder at `/work`, read-write and the
  working folder, and the chat's own downloads (where a scrape's
  `cached_path` points; see "Each chat's tool files" below) at `/cache`,
  read-only. A call the engine names no chat for gets no `/cache`. The engine fills in
  a missing `workspace` with the session's working directory and refuses a
  `workspace` outside the session's folders, as it refuses a write tool's
  path there; a `module_path` outside them asks first
  (`agent/sandbox.rs`, `SANDBOX_TOOLS`). Kitty's approvals check both too.
  The harness maps the two folders' host paths, in either slash style (and
  any case on Windows), to their mounts by wrapping `open` and the `os` file
  functions, so `open(r"C:\Users\…\chat\data.csv")` reads `/work/data.csv`;
  any other host path still reaches nothing. Each result lists the mounts as
  `folders`, and a file error carries a `hint` saying where files are.

- **The CPython guest is a pinned 26 MB download.** `guest.rs` pins the
  release tag, filename and SHA-256; a checksum mismatch is a hard failure,
  and nothing is fetched unless a caller passes `install=true`. On desktop
  the guest is bundled as an app resource (`src-tauri/resources/
  python-3.12.0.wasm`) and `ensure_builtin_servers` points `KITTY_WASM_PYTHON`
  at it, so first use is **offline** — the `install=true` download is then
  only a fallback for standalone/dev use of the server. Set `KITTY_WASM_PYTHON`
  to bundle or reuse a copy instead. Only the standard library is embedded —
  `networkx` (which the Python sandbox exposed) is pure Python and works if
  dropped into `<data dir>/site-packages`, but is not shipped.
- **Compiling the guest takes ~20s; running a script takes ~90ms.** The
  `.cwasm` module cache in `sandbox.rs` is therefore load-bearing, not an
  optimization — without it every tool call pays the 20s.
- **The desktop app runs `kitty-wasm`, not `wasm-math-mcp`.** `wasm-math-mcp`
  is retired: `ensure_builtin_servers` registers `kitty-wasm.exe` and the
  bundled guest, `wasm-math-mcp` sits in `RETIRED_BUILTINS` for stale-row
  cleanup, and its Python source stays in-tree, unbuilt, as the behavioral
  oracle (exactly like `replacement-mcp`/`kitty-docs-web`).

Anything calling into `sandbox::run_module` from async context **must** wrap it
in `tokio::task::spawn_blocking`: the synchronous WASI shim drives its host
functions with `block_on`, which panics outright on a thread already running
the tokio reactor. `server.rs` does this; the doc comment on `run_module`
explains it.

### The decision-model checks

`kitty-web` also reads an optional decision model from its row env
(`KITTY_DECIDER_URL`, `_DIALECT`, `_FEATURES`, `_THRESHOLDS`; Kitty writes them
in `ensure_builtin_servers` from Settings → Helper Models → Decision model, and `InProcessConfig`
carries them on Android). Two checks, each its own switch:

- **`page_classify`** — after a scrape (and on a 4xx/5xx body) the model labels
  the page; a confident bot challenge, paywall or error page comes back as
  `SCRAPE_CHALLENGE` / `SCRAPE_PAYWALL` / `SCRAPE_ERROR_PAGE` instead of being
  handed to the model as content. `ddg_challenge_marker` and friends stay as
  the non-model fallback.
- **`search_rerank`** — the merged result pool is reordered by relevance
  before ids, the offload and `take(count)`, so all three agree. Reorders,
  never drops; `engines.rerank` reports `ok` or `skipped`.

The endpoint is the user's, usually on their own machine or LAN, so it is the
one URL that does not go through `ssrf::check_url`. Both checks fail open.

The memory engines take the same model through a host-supplied trait rather
than configuration: adaptive-pathway's `traits::MemoryGate` (skip a learn pass
with nothing durable in it; judge recall relevance before DPP) and
memorabilia's `traits::WorthinessGate` (reject a low-value document after the
PII gate). The daemon attaches per-app implementations
(`decider/memory_gates.rs`) when it opens each engine.

## The freeze pipeline

```
plugins/<name>/               # bigtiny included — plugins/bigtiny/
  pyproject.toml         # pinned deps + a [project.scripts] entry point (Python)
  <name>.spec            # PyInstaller onefile spec, datas/hiddenimports (Python)
  Cargo.toml             # standalone crate, own [[bin]] (Rust — kitty-tools only)
  src/... or *.py
  tests/
```

`plugins/build.py` is the **desktop lane only** — it hardcodes the Windows
target triple and emits `.exe`s, because `externalBin` sidecars are a desktop
hosting shape and Android has none by design (see §"In-process MCP servers"
below). For each of its four targets (`bigtiny`, `kitty-tools`, `kitty-web`,
`kitty-wasm` — all Rust as of 0.5.0; `python plugins/build.py` with no args
builds all four):
1. **Python** (`kind: "python"`, the default): `pip install -e ".[extras]"`
   installs the target's own pinned dependencies (plus any
   optional-dependency-group extras the target needs, e.g. adaptive-pathway's
   `sidecar` vs `mcp` groups) into whatever Python environment is running the
   script, then `pyinstaller <name>.spec --noconfirm` freezes the entry point
   named in `pyproject.toml`'s `[project.scripts]` to a onefile `.exe`.
   **Rust** (`kind: "rust"`): `cargo build --release --locked` in the
   plugin's own standalone crate — no shared workspace with `src-tauri` (see
   `plugins/kitty-tools/Cargo.toml`'s doc comment for why: MSRV isolation,
   `[profile.*]` being workspace-root-only, and feature unification all argue
   against merging it into `src-tauri`'s workspace).
2. Both paths converge: copy the resulting exe into
   `src-tauri/binaries/<exe-name>-x86_64-pc-windows-msvc.exe` — the exact
   filename Tauri's `bundle.externalBin` (in `tauri.conf.json`) expects.

`replacement-mcp`, `brave-mcp-search`, `kitty-docs-web`, and `visualizations`
are retired — all of their tools now live inside `kitty-tools` (Rust) or
`kitty-web` (Rust), see `CLAUDE.md`'s "Internal plugins" section. Their source
stays in-tree, deliberately absent from `plugins/build.py`'s `PLUGINS` dict.

For `replacement-mcp`, `brave-mcp-search`, and `kitty-docs-web`, that source
remains the oracle to re-verify the Rust ports against if a behavioral gap ever
surfaces.
`visualizations` is the exception: its Rust rebuild in
`plugins/kitty-tools/src/tools/viz/` deliberately diverges rather than
porting it — three of the four original `diagram_type`s were static clipart
(`.replace()`-templated `.svg` files with hard-coded node text unrelated to
the caller's input), which the rebuild replaced with genuinely data-driven
layout code, plus added `generate_accessible_chart` and a `tree` diagram type
the Python version never had. Do not treat `visualizations.py` as a
correctness reference for the diagram generators; it documents the
pre-rebuild behavior, not an intended target.

`generate_accessible_svg` now ships "foolproof" guarantees on top of that
rebuild: a `textLength`+`lengthAdjust` backstop so a label can never paint
outside its node/triangle, decision labels that stay inside the triangle's
wide band, row-gutter branch tags, lane-header gutters in swimlanes, and
rejection of flowchart/tree edges that would skip a layer (`VIZ_LONG_EDGE`).
Every diagram is confined to a readability width budget (`MAX_CONTENT_W`,
shepherded in `layout/mod.rs`) — layouts wrap/compress to fit, and anything
still over is rejected (`VIZ_TOO_WIDE`) rather than rendered illegibly small.
`tests/viz_invariants.rs` holds the parse-based invariants (no node overlap,
headers clear of nodes, budget respected).

`generate_accessible_mermaid` (added alongside) does **not** share those
layout guarantees: its layout is Mermaid's, rendered server-side to a static
SVG by the Merman crate (`viz/mermaid.rs`); no JavaScript ships in a result.
Its "foolproof" contract is *guaranteed degradation, never a blank frame*: the
server rejects empty/oversized sources, and a parse/render failure returns an
error envelope.

**How a figure reaches the screen.** Each of the four tools returns a
`<figure>` fragment — class names only, no colours, fonts, styles or scripts —
in the `html_payload` of an envelope whose `render_config.target` is
`inline`. Kitty sanitizes it (DOMPurify, with every scripting, linking,
embedding and form element forbidden) and mounts it in a shadow root in the
chat itself (`src/lib/viz.ts`, `VisualizationCard`), styled by
`src/themes/viz.css`, whose colours are the theme's (`--viz-*`, documented in
`src/themes/README.md`). Mermaid is the one exception to "class names only":
it is rendered with a palette of sentinel colours that `mermaid.rs` rewrites to
the same theme properties. Font sizes are the single thing shared between the
two sides: the layout code measures text at the sizes `viz.css` sets, so the
two change together (`class_font_px`, the constants in `layout/`).

**Tauri validates every `externalBin` entry exists on disk at build time —
even for a plain `cargo build`, not just packaging.** The real binaries are
committed in `src-tauri/binaries/` as Git LFS objects, so a clone with LFS can
build straight away. `plugins/build.py` records a hash of each binary's source
in `src-tauri/binaries/manifest.json`, and `--verify-manifest` (run in CI)
fails when a binary is older than its source or is an LFS pointer rather than
the file — so after changing the engine or a plugin, rebuild it and commit the
binary with its manifest entry.

### Resolving the bundled path from Rust

Every plugin resolves its own bundled exe path the same way — next to the
currently-running app executable:

```rust
// config::bundled_plugin_path (src-tauri/src/config/mod.rs)
pub(crate) fn bundled_plugin_path(name: &str) -> Option<String> {
    let dir = std::env::current_exe().ok()?.parent()?.to_path_buf();
    let candidate = dir.join(name);
    candidate.exists().then(|| candidate.to_string_lossy().into_owned())
}
```

This returns `None` in dev (`cargo run`/`tauri dev` never copies the bundled
exe alongside the dev binary), in which case each plugin falls back to a bare
PATH-relative name (the engine falls back to `cargo run` against
`BigTinyV2/daemon`). `bigtiny::mcp::ensure_builtin_servers` uses the same resolution
for `kitty-tools.exe`/`kitty-web.exe`/`kitty-wasm.exe`
when registering them with BigTiny.

## Adding a new plugin

See `plugins/README.md`'s "Adding a plugin" section for the concrete
checklist. The one decision to make first: which of the two categories above
does it fall into?
