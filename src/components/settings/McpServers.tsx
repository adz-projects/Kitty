import { useEffect, useState, type ReactNode } from 'react';
import { isAndroid } from '@/lib/platform';
import { ipc } from '@/lib/ipc';
import type { McpServer } from '@/lib/types';
import { confirmDialog } from '@/components/shared/ConfirmDialog';

/** `adaptive-pathway` is managed solely by the single enable checkbox in
    Settings → Advanced → Adaptive Pathway — showing it here too would be a
    confusing second control over the same thing. `kitty-wasm`,
    `kitty-tools`, and `kitty-web` each get their own dedicated card below,
    not the generic list.

    `replacement-mcp`, `brave-mcp-search`, `kitty-docs-web`, `wasm-math-mcp`,
    and `visualizations` are retired (their tools now live inside
    `kitty-tools`, `kitty-web`, and `kitty-wasm` — see `plugins/kitty-tools`,
    `plugins/kitty-web`, and `plugins/kitty-wasm`) but stay listed here for
    one release as a guard, in case an older install's BigTiny DB still has a
    stale row under one of these names before this app version's startup
    cleanup runs. */
const HIDDEN_SERVER_NAMES = new Set([
  // The behavioral-memory engine's in-process MCP server (superseded the
  // stdio 'adaptive-pathway' name below, which is now in the daemon's
  // RETIRED_BUILTINS cleanup list — kept here too for the same one-release
  // guard as everything else in this set).
  'pathway',
  // The daemon's own delegation tool server (`call_specialist`). Registered
  // by `ensure_builtin_servers` like the rest of this set, and configured
  // under Settings -> Specialists rather than as an editable MCP card.
  'specialists',
  // Memorabilia is switched on and off under Settings -> Memorabilia. The
  // old deep-research server is retired (`RETIRED_BUILTINS`), and stays
  // hidden until Kitty has removed its row.
  'memorabilia',
  'research',
  'tidy',
  'schedule',
  'ssh',
  'adaptive-pathway',
  'replacement-mcp',
  'wasm-math-mcp',
  'brave-mcp-search',
  'visualizations',
  'kitty-tools',
  'kitty-web',
  'kitty-wasm',
  'kitty-docs-web',
  // The Bacon notebook server (Bacon phase 10): a private row managed by its
  // own card below, not an editable generic MCP row.
  'bacon',
]);

type Transport = 'stdio' | 'sse' | 'streamable_http';

const emptyForm = {
  name: '',
  // Android can't start a program (Android 10+ refuses to exec one from app
  // storage), so a custom server there is a remote one (#83).
  transport: (isAndroid() ? 'streamable_http' : 'stdio') as Transport,
  command: '',
  args: '',
  url: '',
  env: '',
  apiKey: '',
  /** Whether the server being edited already has an auth header configured
      server-side — BigTiny redacts the real value in every response
      (`"***"`, encrypted at rest), so this is a presence flag, not
      something the real value could ever be read back into. Drives the
      "Key stored" placeholder and the submit-time omit-if-untouched
      logic below, mirroring Providers.tsx's `has_secret` convention. */
  hasStoredKey: false,
};

/** `headers` only ever carries this one convenience shape from the UI — a
    bearer token typed into "API key" — even though the backend field itself
    is a generic header map (a power-user editing the raw MCP server config
    elsewhere could set something else there; this form just doesn't need
    to expose that generality). Empty input means "no auth header at all",
    not an empty-string token. */
function headersFromApiKey(apiKey: string): Record<string, string> | undefined {
  const trimmed = apiKey.trim();
  return trimmed ? { Authorization: `Bearer ${trimmed}` } : undefined;
}

/** Whether the server already has some auth header set — BigTiny redacts
    the real value to `"***"` in every response, so this can only ever be a
    presence check, never a real value to populate the edit field with
    (unlike the pre-encryption behavior this replaces, which read the real
    key back out of the response — that's no longer possible now that the
    server never echoes it). */
function hasApiKeyConfigured(headers: Record<string, string>): boolean {
  return Boolean(headers.Authorization ?? headers.authorization);
}

/** Quote-aware whitespace tokenizer for the Args field — a plain `split(/\s+/)`
    tears a single argument containing a space (e.g. any Windows path under
    "...\Documents\Claude Code\...") into two separate array elements, which
    Node/whatever interpreter then sees as two positional args instead of one
    path, and fails to start with no useful error (confirmed real report:
    `node "...\Claude" "Code\...\index.js"` — silently exits, surfaces to the
    user as an opaque "No response from MCP server"). A double-quoted span is
    kept as one token with the quotes stripped; unquoted text still splits on
    whitespace exactly as before, so existing single-word args are unaffected.
    No backslash-escape support for embedded quotes — Windows paths never
    contain a `"`, so it isn't needed here. */
export function parseArgs(s: string): string[] {
  const args: string[] = [];
  const re = /"([^"]*)"|(\S+)/g;
  let m: RegExpExecArray | null;
  while ((m = re.exec(s)) !== null) {
    args.push(m[1] !== undefined ? m[1] : m[2]);
  }
  return args;
}

/** Inverse of `parseArgs`, for round-tripping an existing server's `args`
    array back into the editable text field — an arg containing whitespace
    must be re-quoted, or editing-and-resaving an already-correct server
    would silently reintroduce the exact splitting bug `parseArgs` fixes. */
export function formatArgs(args: string[]): string {
  return args.map((a) => (/\s/.test(a) ? `"${a}"` : a)).join(' ');
}

function parseEnv(s: string): Record<string, string> {
  const out: Record<string, string> = {};
  for (const pair of s.split(',')) {
    const [k, ...rest] = pair.split('=');
    const key = k?.trim();
    if (key) out[key] = rest.join('=').trim();
  }
  return out;
}

function formatEnv(env: Record<string, string>): string {
  return Object.entries(env)
    .map(([k, v]) => `${k}=${v}`)
    .join(', ');
}

const statusLabel = (s: McpServer): string => {
  if (s.status === 'connected') return 'Connected';
  if (s.status === 'error') return s.error_message ? `Error: ${s.error_message}` : 'Error';
  return 'Disconnected';
};

/** Health line for a bundled server whose card otherwise only exposes an
    on/off toggle. Previously the bundled servers were hidden from the generic
    list *and* showed no status anywhere, so a `kitty-tools` that failed to
    spawn (a wrong bundled exe path, say) was completely invisible — the model
    just silently got no tools. This surfaces the same status + "Error: …" row
    + Retry button the generic cards have, without making the row editable.
    Renders nothing while connected (the toggle already says "on") or when the
    server isn't registered at all. */
function BuiltinHealth({
  health,
  onRetry,
}: {
  health?: McpServer;
  onRetry: (s: McpServer) => void | Promise<void>;
}) {
  if (!health || health.status === 'connected') return null;
  return (
    <div className="row" style={{ marginTop: 8, alignItems: 'center' }}>
      <span className="chat-error" style={{ margin: 0 }}>
        {statusLabel(health)}
      </span>
      {health.enabled && <button onClick={() => void onRetry(health)}>Retry connect</button>}
    </div>
  );
}

/** MCP servers — the BigTiny-backed replacement for the old goosed-path
    "Extensions" settings. Servers are daemon-global and take effect live: no
    restart to add, edit, delete, or toggle. */
export function McpServers() {
  const [servers, setServers] = useState<McpServer[]>([]);
  // The full list, unfiltered — the bundled servers are hidden from the
  // generic list (each has its own card) but their live rows still drive the
  // health line on those cards, so we keep them rather than discard them.
  const [allServers, setAllServers] = useState<McpServer[]>([]);
  const [error, setError] = useState('');
  const [form, setForm] = useState(emptyForm);
  const [editingId, setEditingId] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);

  const load = async () => {
    try {
      const all = await ipc.listMcpServers();
      setAllServers(all);
      setServers(all.filter((s) => !HIDDEN_SERVER_NAMES.has(s.name)));
    } catch (e) {
      setError(String(e));
    }
  };
  useEffect(() => void load(), []);

  // Live status while this page is open (#68): servers connect and drop on
  // their own schedule.
  useEffect(() => {
    const t = window.setInterval(() => void load(), 10_000);
    return () => window.clearInterval(t);
  }, []);

  // Visualizations live inside the file tools and Brave and Firecrawl inside web search, so
  // each can only be on while its parent is (#68).
  const [toolsOn, setToolsOn] = useState(true);
  const [webOn, setWebOn] = useState(true);
  useEffect(() => {
    void ipc
      .getKittyToolsEnabled()
      .then(setToolsOn)
      .catch(() => {});
    void ipc
      .getKittyWebEnabled()
      .then(setWebOn)
      .catch(() => {});
  }, []);

  /** The live row for a bundled server, matched by name — `undefined` if the
      daemon hasn't registered it (older/newer builds carry different bundled
      names), in which case the card shows no health line rather than a false
      "disconnected". */
  const healthOf = (name: string) => allServers.find((s) => s.name === name);

  const resetForm = () => {
    setForm(emptyForm);
    setEditingId(null);
  };

  const startEdit = (s: McpServer) => {
    setEditingId(s.id);
    setForm({
      name: s.name,
      transport: s.transport,
      command: s.command ?? '',
      args: formatArgs(s.args),
      url: s.url ?? '',
      env: formatEnv(s.env),
      apiKey: '',
      hasStoredKey: hasApiKeyConfigured(s.headers),
    });
  };

  const toggle = async (s: McpServer, enabled: boolean) => {
    setError('');
    try {
      await ipc.setMcpServerEnabled(s.id, enabled);
      await load();
    } catch (e) {
      setError(String(e));
    }
  };

  const retry = async (s: McpServer) => {
    setError('');
    try {
      await ipc.connectMcpServer(s.id);
      await load();
    } catch (e) {
      setError(String(e));
    }
  };

  const remove = async (s: McpServer) => {
    const ok = await confirmDialog({
      title: `Delete "${s.name}"?`,
      message: 'Its tools stop being offered to the model.',
      confirmLabel: 'Delete',
      danger: true,
    });
    if (!ok) return;
    setError('');
    try {
      await ipc.deleteMcpServer(s.id);
      if (editingId === s.id) resetForm();
      await load();
    } catch (e) {
      setError(String(e));
    }
  };

  const isRemote = form.transport === 'sse' || form.transport === 'streamable_http';

  const submit = async () => {
    if (!form.name.trim()) return;
    if (form.transport === 'stdio' && !form.command.trim()) return;
    if (isRemote && !form.url.trim()) return;
    setBusy(true);
    setError('');
    try {
      if (editingId) {
        // A blank API-key field while editing means "untouched" (the real
        // value is never read back from the server — it's redacted to
        // "***" in every response), not "clear it" — omit `headers` from
        // the patch entirely so BigTiny's own "field absent = don't touch"
        // contract leaves whatever's already stored alone. Still explicitly
        // clears headers when switching to a non-remote transport, since a
        // stdio server has no business carrying auth headers around.
        const headers = !isRemote
          ? {}
          : form.apiKey.trim()
            ? headersFromApiKey(form.apiKey)
            : undefined;
        await ipc.updateMcpServer(editingId, {
          name: form.name.trim(),
          transport: form.transport,
          command: form.transport === 'stdio' ? form.command.trim() : null,
          args: form.transport === 'stdio' ? parseArgs(form.args) : [],
          url: isRemote ? form.url.trim() : null,
          env: parseEnv(form.env),
          headers,
        });
      } else {
        await ipc.addMcpServer({
          name: form.name.trim(),
          transport: form.transport,
          command: form.transport === 'stdio' ? form.command.trim() : null,
          args: form.transport === 'stdio' ? parseArgs(form.args) : [],
          url: isRemote ? form.url.trim() : null,
          env: parseEnv(form.env),
          headers: isRemote ? headersFromApiKey(form.apiKey) : undefined,
          enabled: true,
        });
      }
      resetForm();
      await load();
    } catch (e) {
      setError(String(e));
    } finally {
      setBusy(false);
    }
  };

  return (
    <section className="settings-section">
      <h1>MCP servers</h1>
      <p className="muted">
        Extra tools your chats can use, from tool servers you add here. Kitty&apos;s own tools are
        built in. Changes apply at once.
      </p>
      {error && <div className="chat-error">{error}</div>}
      <div className="ext-grid ext-grid-1col" style={{ marginBottom: 16 }}>
        <KittyWasmCard health={healthOf('kitty-wasm')} onRetry={retry} />
        <KittyToolsCard
          health={healthOf('kitty-tools')}
          onRetry={retry}
          onChange={(on) => {
            setToolsOn(on);
            void load();
          }}
        />
        <VisualizationsCard parentOn={toolsOn} />
        <KittyWebCard
          health={healthOf('kitty-web')}
          onRetry={retry}
          onChange={(on) => {
            setWebOn(on);
            void load();
          }}
        />
        <BraveMcpSearchCard parentOn={webOn} />
        <FirecrawlSearchCard parentOn={webOn} />
        <WikipediaContactCard parentOn={webOn} />
        {/* bacon-mcp is a desktop stdio executable. */}
        {!isAndroid() && <BaconMcpCard />}
      </div>

      <div className="ext-grid ext-grid-1col">
        {servers.map((s) => (
          <div className="ext-card" key={s.id}>
            <div className="ext-card-head">
              <span className="ext-card-name">{s.name}</span>
              <input
                type="checkbox"
                checked={s.enabled}
                onChange={(ev) => void toggle(s, ev.target.checked)}
              />
            </div>
            <span className="muted ext-card-desc">
              {s.transport === 'stdio' ? s.command : s.url} — {statusLabel(s)}
            </span>
            <div className="row" style={{ marginTop: 8 }}>
              <button onClick={() => startEdit(s)}>Edit</button>
              {s.status !== 'connected' && s.enabled && (
                <button onClick={() => void retry(s)}>Retry connect</button>
              )}
              <button onClick={() => void remove(s)}>Delete</button>
            </div>
          </div>
        ))}
        {servers.length === 0 && !error && <p className="muted">No MCP servers configured.</p>}
      </div>

      <div className="field" style={{ marginTop: 16 }}>
        <span>{editingId ? 'Edit MCP server' : 'Add MCP server'}</span>
        <div className="row">
          <input
            placeholder="Name"
            value={form.name}
            onChange={(e) => setForm({ ...form, name: e.target.value })}
          />
          <select
            value={form.transport}
            onChange={(e) => setForm({ ...form, transport: e.target.value as Transport })}
          >
            {!isAndroid() && <option value="stdio">stdio</option>}
            <option value="sse">sse (legacy HTTP+SSE)</option>
            <option value="streamable_http">Streamable HTTP</option>
          </select>
        </div>
        {form.transport === 'stdio' ? (
          <>
            <input
              placeholder="Command"
              value={form.command}
              onChange={(e) => setForm({ ...form, command: e.target.value })}
            />
            <input
              placeholder='Args (space-separated; use "quotes" around a value with spaces)'
              value={form.args}
              onChange={(e) => setForm({ ...form, args: e.target.value })}
            />
            <input
              placeholder="Env (KEY=VALUE, comma-separated)"
              value={form.env}
              onChange={(e) => setForm({ ...form, env: e.target.value })}
            />
          </>
        ) : (
          <>
            <input
              placeholder="Server URL"
              value={form.url}
              onChange={(e) => setForm({ ...form, url: e.target.value })}
            />
            <input
              type="password"
              placeholder={
                form.hasStoredKey
                  ? 'Key stored — leave blank to keep, or type to replace'
                  : 'API key (optional — sent as a Bearer token)'
              }
              value={form.apiKey}
              onChange={(e) => setForm({ ...form, apiKey: e.target.value })}
            />
          </>
        )}
        <div className="row">
          <button
            className="primary"
            disabled={
              busy ||
              !form.name.trim() ||
              (form.transport === 'stdio' ? !form.command.trim() : !form.url.trim())
            }
            onClick={() => void submit()}
          >
            {busy ? 'Saving…' : editingId ? 'Save changes' : 'Add server'}
          </button>
          {editingId && <button onClick={resetForm}>Cancel</button>}
        </div>
      </div>
    </section>
  );
}

/** Dedicated card for the bundled `kitty-wasm` server (see
    `plugins/kitty-wasm/`) — sandboxed WebAssembly (wasmtime + WASI) Python
    and arbitrary-module execution, on by default, the Rust replacement for
    the retired `wasm-math-mcp`. Same shape as `KittyToolsCard`'s toggle: no
    credentials, a plain checkbox. Its 26 MB CPython guest is bundled with the
    app so first use is offline. */
function KittyWasmCard({
  health,
  onRetry,
}: {
  health?: McpServer;
  onRetry: (s: McpServer) => void | Promise<void>;
}) {
  const [enabled, setEnabled] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState('');

  useEffect(() => {
    void ipc
      .getKittyWasmEnabled()
      .then(setEnabled)
      .catch((e) => setError(String(e)));
  }, []);

  const toggle = async (next: boolean) => {
    setBusy(true);
    setError('');
    try {
      await ipc.setKittyWasmEnabled(next);
      setEnabled(next);
    } catch (e) {
      setError(String(e));
    } finally {
      setBusy(false);
    }
  };

  return (
    <label className="ext-card">
      <div className="ext-card-head">
        <span className="ext-card-name">Python Sandbox</span>
        <input
          type="checkbox"
          checked={enabled}
          disabled={busy}
          onChange={(ev) => void toggle(ev.target.checked)}
        />
      </div>
      <span className="muted ext-card-desc">
        Lets the agent run Python code in an isolated sandbox with no network access.
      </span>
      <BuiltinHealth health={health} onRetry={onRetry} />
      {error && <div className="chat-error">{error}</div>}
    </label>
  );
}

/** Dedicated card for the visualization tools — accessible HTML tables, SVG
    diagrams, and charts, rendered inline in chat as their own always-visible
    card (see `VisualizationCard`). Hosted inside the combined `kitty-tools`
    server (see `KittyToolsCard` above); this toggle flips the
    `KITTY_VIZ_ENABLED` env var rather than spawning its own process. On by
    default, no credentials — same shape as `KittyWasmCard`. */
function VisualizationsCard({ parentOn }: { parentOn: boolean }) {
  const [enabled, setEnabled] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState('');

  useEffect(() => {
    void ipc
      .getVisualizationsEnabled()
      .then(setEnabled)
      .catch((e) => setError(String(e)));
  }, []);

  const toggle = async (next: boolean) => {
    setBusy(true);
    setError('');
    try {
      await ipc.setVisualizationsEnabled(next);
      setEnabled(next);
    } catch (e) {
      setError(String(e));
    } finally {
      setBusy(false);
    }
  };

  return (
    <label className="ext-card">
      <div className="ext-card-head">
        <span className="ext-card-name">Create Visualizations</span>
        <input
          type="checkbox"
          checked={enabled && parentOn}
          disabled={busy || !parentOn}
          onChange={(ev) => void toggle(ev.target.checked)}
        />
      </div>
      <span className="muted ext-card-desc">
        Lets the agent draw tables, diagrams, and charts inline in the conversation.
      </span>
      {!parentOn && (
        <span className="muted ext-card-desc">Needs Read and Write Files to be on.</span>
      )}
      {error && <div className="chat-error">{error}</div>}
    </label>
  );
}

/** Dedicated card for the bundled `kitty-tools` server (see
    `plugins/kitty-tools/`) — the Rust consolidation of `replacement-mcp`'s
    shell/workspace/file/word/cache/scratchpad tools, plus Excel/PDF reading
    (ported from the retired `kitty-docs-web`), plus the 3 visualization
    tools (separately gated by `VisualizationsCard` below, which toggles an
    env var on this one process rather than spawning its own). Web search
    does NOT live here — see `BraveMcpSearchCard`/`KittyWebCard` below, it
    moved to `kitty-web`. On by default, no credentials required for this
    toggle itself — same shape as `KittyWasmCard`. */
function KittyToolsCard({
  health,
  onRetry,
  onChange,
}: {
  health?: McpServer;
  onRetry: (s: McpServer) => void | Promise<void>;
  onChange?: (enabled: boolean) => void;
}) {
  const [enabled, setEnabled] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState('');

  useEffect(() => {
    void ipc
      .getKittyToolsEnabled()
      .then(setEnabled)
      .catch((e) => setError(String(e)));
  }, []);

  const toggle = async (next: boolean) => {
    setBusy(true);
    setError('');
    try {
      await ipc.setKittyToolsEnabled(next);
      setEnabled(next);
      onChange?.(next);
    } catch (e) {
      // Saved, but the engine may not have taken it: show what is saved.
      setError(String(e));
      const saved = await ipc.getKittyToolsEnabled().catch(() => next);
      setEnabled(saved);
      onChange?.(saved);
    } finally {
      setBusy(false);
    }
  };

  return (
    <label className="ext-card">
      <div className="ext-card-head">
        <span className="ext-card-name">Read and Write Files</span>
        <input
          type="checkbox"
          checked={enabled}
          disabled={busy}
          onChange={(ev) => void toggle(ev.target.checked)}
        />
      </div>
      <span className="muted ext-card-desc">
        {isAndroid()
          ? 'Lets the agent read and edit chat files, Word docs, Excel sheets, and PDFs.'
          : 'Lets the agent read, edit, and run things on your machine — files, shell commands, Word docs.'}
      </span>
      <BuiltinHealth health={health} onRetry={onRetry} />
      {error && <div className="chat-error">{error}</div>}
    </label>
  );
}

/** Dedicated card for the bundled `kitty-web` server (see
    `plugins/kitty-web/`) — web scraping and the merged
    `lean_web_search`/`lean_web_search_read_chunk` web search tools (Brave
    and a Firecrawl key controlled separately by the cards below; without
    either, search uses Firecrawl's key-free allowance with Wikipedia, so it
    works here with no credentials). The Rust replacement for the
    retired `kitty-docs-web` server's web half; on by default, no
    credentials — same shape as `KittyWasmCard`. */
function KittyWebCard({
  health,
  onRetry,
  onChange,
}: {
  health?: McpServer;
  onRetry: (s: McpServer) => void | Promise<void>;
  onChange?: (enabled: boolean) => void;
}) {
  const [enabled, setEnabled] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState('');

  useEffect(() => {
    void ipc
      .getKittyWebEnabled()
      .then(setEnabled)
      .catch((e) => setError(String(e)));
  }, []);

  const toggle = async (next: boolean) => {
    setBusy(true);
    setError('');
    try {
      await ipc.setKittyWebEnabled(next);
      setEnabled(next);
      onChange?.(next);
    } catch (e) {
      // Saved, but the engine may not have taken it: show what is saved.
      setError(String(e));
      const saved = await ipc.getKittyWebEnabled().catch(() => next);
      setEnabled(saved);
      onChange?.(saved);
    } finally {
      setBusy(false);
    }
  };

  return (
    <label className="ext-card">
      <div className="ext-card-head">
        <span className="ext-card-name">Search the Web</span>
        <input
          type="checkbox"
          checked={enabled}
          disabled={busy}
          onChange={(ev) => void toggle(ev.target.checked)}
        />
      </div>
      <span className="muted ext-card-desc">
        Lets the agent search the web and read pages. Works without a key, through Firecrawl’s free
        search and Wikipedia.
      </span>
      <BuiltinHealth health={health} onRetry={onRetry} />
      {error && <div className="chat-error">{error}</div>}
    </label>
  );
}

/** A search service switched on by the user's own API key, inside the
    `kitty-web` server (see `KittyWebCard` above): the toggle spawns nothing
    and never decides whether `lean_web_search` exists, only whether the key
    is on that server's env. Unlike every other builtin card, "enabled" and
    "configured" are tracked separately: disabling always wipes the stored
    key server-side, so the checkbox alone can never turn it back on —
    re-enabling always re-opens the API key form. This is deliberate (see
    `brave_mcp_search_enabled`'s doc comment in Rust `config/mod.rs`), not a
    rough edge to smooth over. */
function SearchKeyCard({
  parentOn,
  name,
  description,
  placeholder,
  getStatus,
  saveKey: saveKeyCall,
  disable: disableCall,
}: {
  parentOn: boolean;
  name: string;
  description: ReactNode;
  placeholder: string;
  getStatus: () => Promise<{ enabled: boolean; configured: boolean }>;
  saveKey: (apiKey: string) => Promise<void>;
  disable: () => Promise<void>;
}) {
  const [enabled, setEnabled] = useState(false);
  const [configured, setConfigured] = useState(false);
  const [apiKey, setApiKey] = useState('');
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState('');

  const load = () =>
    getStatus()
      .then((s) => {
        setEnabled(s.enabled);
        setConfigured(s.configured);
      })
      .catch((e) => setError(String(e)));

  // eslint-disable-next-line react-hooks/exhaustive-deps
  useEffect(() => void load(), []);

  const disable = async () => {
    setBusy(true);
    setError('');
    try {
      await disableCall();
      setApiKey('');
      await load();
    } catch (e) {
      setError(String(e));
    } finally {
      setBusy(false);
    }
  };

  const saveKey = async () => {
    if (!apiKey.trim()) return;
    setBusy(true);
    setError('');
    try {
      await saveKeyCall(apiKey);
      setApiKey('');
      await load();
    } catch (e) {
      setError(String(e));
    } finally {
      setBusy(false);
    }
  };

  // The server is only really on when both halves agree: the intent flag
  // (app config) and a key actually being present (Windows Credential
  // Manager). They live in different stores, so they *can* drift apart —
  // confirmed real bug: archiving/resetting config.json left `enabled:
  // false` next to a surviving credential, and the old `!configured` gate
  // on the key form meant that state rendered an unchecked checkbox with no
  // form and no way back on. The form is now gated on `!isOn`, so any
  // not-fully-on state (including either half of a drift) is recoverable by
  // just entering a key, which rewrites both halves in one step.
  const isOn = enabled && configured && parentOn;

  return (
    <div className="ext-card">
      <div className="ext-card-head">
        <span className="ext-card-name">{name}</span>
        <input
          type="checkbox"
          checked={isOn}
          disabled={busy || !parentOn}
          onChange={(ev) => {
            if (!ev.target.checked) void disable();
            // Checking it does nothing by itself — the API key form below
            // (shown whenever !isOn) is what actually turns it on.
          }}
        />
      </div>
      <span className="muted ext-card-desc">{description}</span>
      {!parentOn && <span className="muted ext-card-desc">Needs Search the Web to be on.</span>}
      {parentOn && !isOn && configured && (
        <span className="muted ext-card-desc">
          A saved key was found but the server is switched off. Enter a key to turn it back on —
          this replaces the saved one.
        </span>
      )}
      {parentOn && !isOn && (
        <div className="row" style={{ marginTop: 8 }}>
          <input
            type="password"
            placeholder={placeholder}
            value={apiKey}
            onChange={(e) => setApiKey(e.target.value)}
            onKeyDown={(e) => {
              if (e.key === 'Enter') {
                e.preventDefault();
                void saveKey();
              }
            }}
          />
          <button
            className="primary"
            disabled={busy || !apiKey.trim()}
            onClick={() => void saveKey()}
          >
            {busy ? 'Saving…' : 'Enable'}
          </button>
        </div>
      )}
      {error && <div className="chat-error">{error}</div>}
    </div>
  );
}

/** Brave, with the user's key: preferred over Firecrawl for small searches,
    and queried with it for broader ones. Off by default. */
function BraveMcpSearchCard({ parentOn }: { parentOn: boolean }) {
  return (
    <SearchKeyCard
      parentOn={parentOn}
      name="Search with Brave"
      description="Prefers Brave over Firecrawl for web search, using your own Brave Search API key."
      placeholder="Brave Search API key"
      getStatus={ipc.getBraveMcpSearchStatus}
      saveKey={ipc.setBraveMcpSearchApiKey}
      disable={() => ipc.setBraveMcpSearchEnabled(false)}
    />
  );
}

/** Firecrawl with the user's key instead of its key-free allowance (5
    results a call, capped per address per day). Off by default. */
function FirecrawlSearchCard({ parentOn }: { parentOn: boolean }) {
  return (
    <SearchKeyCard
      parentOn={parentOn}
      name="Firecrawl key"
      description={
        <>
          Without a key, web search uses Firecrawl’s free allowance: 5 results a search and a daily
          limit per internet connection. A free Firecrawl key (1,000 credits a month, no card) lifts
          both.{' '}
          <button
            className="link"
            onClick={(e) => {
              e.preventDefault();
              void ipc.openUrl('https://www.firecrawl.dev/app/api-keys');
            }}
          >
            Get a key
          </button>
        </>
      }
      placeholder="Firecrawl API key (fc-…)"
      getStatus={ipc.getFirecrawlSearchStatus}
      saveKey={ipc.setFirecrawlSearchApiKey}
      disable={() => ipc.setFirecrawlSearchEnabled(false)}
    />
  );
}

/** The contact sent to Wikipedia with each search. Wikipedia allows a
    program that gives no way to reach its user 10 searches a minute, and one
    that does 200. Optional, and empty by default: it is the user's to give. */
function WikipediaContactCard({ parentOn }: { parentOn: boolean }) {
  const [saved, setSaved] = useState('');
  const [draft, setDraft] = useState('');
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState('');

  useEffect(() => {
    void ipc
      .getWebContact()
      .then((c) => {
        setSaved(c);
        setDraft(c);
      })
      .catch((e) => setError(String(e)));
  }, []);

  const save = async (value: string) => {
    setBusy(true);
    setError('');
    try {
      const stored = await ipc.setWebContact(value);
      setSaved(stored);
      setDraft(stored);
    } catch (e) {
      setError(String(e));
    } finally {
      setBusy(false);
    }
  };

  const changed = draft.trim() !== saved;

  return (
    <div className="ext-card">
      <div className="ext-card-head">
        <span className="ext-card-name">Contact for Wikipedia</span>
      </div>
      <span className="muted ext-card-desc">
        Web search adds a Wikipedia article when one fits. Wikipedia allows a program 10 searches a
        minute, or 200 when it says how to reach the person using it. Give an email address or a web
        page of yours to have it sent to Wikipedia with each search; leave it empty to send none.
      </span>
      {!parentOn && <span className="muted ext-card-desc">Needs Search the Web to be on.</span>}
      <div className="row" style={{ marginTop: 8 }}>
        <input
          type="text"
          placeholder="you@example.org or https://…"
          value={draft}
          disabled={busy || !parentOn}
          spellCheck={false}
          onChange={(e) => setDraft(e.target.value)}
          onKeyDown={(e) => {
            if (e.key === 'Enter' && changed) {
              e.preventDefault();
              void save(draft);
            }
          }}
        />
        <button
          className="primary"
          disabled={busy || !parentOn || !changed}
          onClick={() => void save(draft)}
        >
          {busy ? 'Saving…' : 'Save'}
        </button>
        {saved && (
          <button disabled={busy || !parentOn} onClick={() => void save('')}>
            Remove
          </button>
        )}
      </div>
      {error && <div className="chat-error">{error}</div>}
    </div>
  );
}

/** Dedicated card for the Bacon notebook MCP server (Bacon phase 10). A
    private stdio row pointing at the `bacon-mcp` executable, so Kitty can
    search/read Bacon notes and save things into Bacon mid-conversation. Off
    by default and shown only when Bacon is installed. The path auto-resolves
    (Bacon's install folder, then a sibling Bacon checkout's build output)
    unless set explicitly. */
function BaconMcpCard() {
  // Whether to show the card at all, decided once per visit to this panel:
  // only when Bacon is installed. Hidden until known, and hidden if the check
  // itself fails.
  const [offered, setOffered] = useState(false);
  const [enabled, setEnabled] = useState(false);
  const [path, setPath] = useState('');
  const [registered, setRegistered] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState('');

  useEffect(() => {
    void ipc
      .getBaconMcpStatus()
      .then((s) => {
        setOffered(s.installed);
        setEnabled(s.enabled);
        setPath(s.path ?? '');
        setRegistered(s.registered);
      })
      .catch(() => setOffered(false));
  }, []);

  const toggle = async (next: boolean) => {
    setBusy(true);
    setError('');
    try {
      await ipc.setBaconMcpEnabled(next, path.trim() === '' ? null : path.trim());
      setEnabled(next);
      const s = await ipc.getBaconMcpStatus().catch(() => null);
      if (s) setRegistered(s.registered);
    } catch (e) {
      setError(String(e));
      const s = await ipc.getBaconMcpStatus().catch(() => null);
      if (s) {
        setEnabled(s.enabled);
        setRegistered(s.registered);
      }
    } finally {
      setBusy(false);
    }
  };

  if (!offered) return null;

  return (
    <div className="ext-card">
      <label className="ext-card-head">
        <span className="ext-card-name">Bacon Notebook</span>
        <input
          type="checkbox"
          checked={enabled}
          disabled={busy}
          onChange={(ev) => void toggle(ev.target.checked)}
        />
      </label>
      <span className="muted ext-card-desc">
        Search and read your Bacon notes, and save things into Bacon, mid-conversation. Needs the
        Bacon app's bacon-mcp server built (crates/bacon-mcp).
      </span>
      <input
        type="text"
        value={path}
        placeholder="bacon-mcp path (blank = auto-detect sibling Bacon build)"
        onChange={(ev) => setPath(ev.target.value)}
        onBlur={() => enabled && void toggle(true)}
        style={{ marginTop: 8, width: '100%' }}
        aria-label="bacon-mcp executable path"
      />
      {enabled && (
        <span className="muted ext-card-desc">
          {registered
            ? 'Registered with the engine.'
            : 'Not registered yet. Turn it off and on again once the engine is running.'}
        </span>
      )}
      {error && <div className="chat-error">{error}</div>}
    </div>
  );
}
