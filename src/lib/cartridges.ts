// Cartridges: the slash commands the engine runs from a definition
// (`/critique`, `/deepresearch`, and any an app registers; docs/CARTRIDGES.md).
// The engine lists them (`list_cartridges`); this turns that list into the
// composer's commands and hints, and reads a run for its card. Pure.

import type { SlashCommand } from './slashCommands';

export interface CartridgeStageInfo {
  id: string;
  tools: string[];
}

export interface CartridgeVariantInfo {
  id: string;
  /** What a request asks for when this variant fits; empty for the default. */
  when: string;
  triggers: string[];
  stages: CartridgeStageInfo[];
}

/** One entry of `GET /api/cartridges`: a command, without its prompts. */
export interface CartridgeInfo {
  id: string;
  version: string;
  name: string;
  description: string;
  builtin: boolean;
  /** A built-in that one of the app's own replaces. */
  shadowed: boolean;
  command: {
    name: string;
    hint: string;
    /** `draft`: needs a pasted or attached document. */
    input: 'text' | 'draft' | string;
    default_request?: string | null;
  };
  default_variant: string;
  variants: CartridgeVariantInfo[];
  output_file: boolean;
}

export type CartridgeRunStatus = 'running' | 'done' | 'failed' | 'cancelled' | 'interrupted';

export interface CartridgeStageRecord {
  id: string;
  session_id?: string | null;
  status: 'pending' | 'running' | 'done' | 'timed_out' | 'failed' | 'cancelled' | string;
  tool_calls?: number;
  error?: string | null;
}

export interface CartridgeToolActivity {
  call_id: string;
  name: string;
  status: 'running' | 'done' | 'failed' | string;
}

/** The running stage, while there is one. */
export interface CartridgeCurrent {
  stage: string;
  session_id: string;
  step: number;
  tool_calls: number;
  tools: CartridgeToolActivity[];
  /** The tail of what the stage has written since its last tool call. */
  text: string;
  started_ms: number;
  last_activity_ms: number;
}

/** A run, as the engine reports it (`cartridge_progress`, the run routes). */
export interface CartridgeRun {
  id: string;
  session_id: string;
  status: CartridgeRunStatus;
  cartridge: { id: string; version: string; name?: string; command: string };
  variant: string;
  variants?: string[];
  default_variant?: string;
  choice?: { variant: string; reason: string; trigger?: string; probability?: number } | null;
  choice_reason?: string | null;
  request: string;
  documents?: number;
  stages: CartridgeStageRecord[];
  current?: CartridgeCurrent | null;
  deliverable?: string | null;
  output_path?: string | null;
  error?: string | null;
  created_at?: string;
  updated_at?: string;
}

/** How long a live stage may show no sign of life before the card says so.
    A model's reasoning counts as life, and a web page gets at most ~27 s. */
export const STALL_MS = 150_000;

/** The composer's entries for the engine's commands. */
export function cartridgeSlashCommands(catalog: CartridgeInfo[]): SlashCommand[] {
  return catalog
    .filter((c) => !c.shadowed)
    .map((c) => ({
      name: c.command.name,
      args: c.command.hint,
      description: c.description,
      takesText: true,
    }));
}

/** The cartridge `text` invokes, and the words after the command; `null`
    when it is not one of them. The command must be a whole word. */
export function parseCartridgeCommand(
  text: string,
  catalog: CartridgeInfo[]
): { cartridge: CartridgeInfo; text: string } | null {
  const m = /^\/([A-Za-z0-9][\w-]*)(?:\s+([\s\S]*))?$/.exec(text.trim());
  if (!m) return null;
  const name = m[1].toLowerCase();
  const cartridge = catalog.find((c) => !c.shadowed && c.command.name.toLowerCase() === name);
  return cartridge ? { cartridge, text: (m[2] ?? '').trim() } : null;
}

/** The composer's hint while a cartridge command is typed: what it takes, and
    how to ask for each other variant. */
export function cartridgeHint(c: CartridgeInfo): string {
  const parts = [`${c.name}: ${c.command.hint}.`];
  if (c.command.input === 'draft') parts.push('Attach or paste the draft.');
  for (const v of c.variants) {
    if (v.id === c.default_variant || !v.triggers.length) continue;
    parts.push(
      v.when ? `Say “${v.triggers[0]}” for ${v.when}.` : `Say “${v.triggers[0]}” for ${v.id}.`
    );
  }
  return parts.join(' ');
}

export function isLiveRun(status: CartridgeRunStatus | string): boolean {
  return status === 'running';
}

/** "wave1" → "Wave 1", "write" → "Write". */
export function stageLabel(id: string): string {
  const spaced = id.replace(/[_-]+/g, ' ').replace(/([a-z])(\d)/gi, '$1 $2');
  return spaced.charAt(0).toUpperCase() + spaced.slice(1);
}

/** The variants a run could be run again as, other than its own. */
export function otherVariants(run: CartridgeRun, catalog: CartridgeInfo[]): string[] {
  const known =
    run.variants ?? catalog.find((c) => c.id === run.cartridge.id)?.variants.map((v) => v.id) ?? [];
  return known.filter((v) => v !== run.variant);
}

/** Whether a run's variant searches the web: Kitty's winning runs all used
    Brave, so without a Brave key the card says so. */
export function usesWebSearch(run: CartridgeRun, catalog: CartridgeInfo[]): boolean {
  const variant = catalog
    .find((c) => c.id === run.cartridge.id)
    ?.variants.find((v) => v.id === run.variant);
  return variant?.stages.some((s) => s.tools.includes('lean_web_search')) ?? false;
}

/** The run a chat should show: its live one, else its newest. */
export function runForSession(runs: CartridgeRun[], sessionId: string | null): CartridgeRun | null {
  if (!sessionId) return null;
  const mine = runs.filter((r) => r.session_id === sessionId);
  return mine.find((r) => isLiveRun(r.status)) ?? mine[0] ?? null;
}

/** Whether a chat has a run going: it takes no other turn meanwhile. */
export function hasLiveRun(runs: CartridgeRun[], sessionId: string): boolean {
  return runs.some((r) => r.session_id === sessionId && isLiveRun(r.status));
}

/** Merge an update into the run list, keyed by id, newest first. */
export function upsertRun(runs: CartridgeRun[], run: CartridgeRun): CartridgeRun[] {
  const i = runs.findIndex((r) => r.id === run.id);
  if (i === -1) return [run, ...runs];
  const prev = runs[i];
  // Never regress a terminal run state back to `running` (e.g. when a `cancel()`
  // or `start()` HTTP response arrives after the terminal SSE event).
  if (!isLiveRun(prev.status) && isLiveRun(run.status)) {
    return runs;
  }
  const next = runs.slice();
  next[i] = { ...prev, ...run };
  return next;
}

/** The finished run whose deliverable `text` is, if any: Regenerate on it
    runs the cartridge again rather than asking the chat's own model. */
export function runDelivering(runs: CartridgeRun[], text: string): CartridgeRun | null {
  const t = text.trim();
  if (!t) return null;
  return runs.find((r) => r.status === 'done' && (r.deliverable ?? '').trim() === t) ?? null;
}

/** Whether a live run has shown no sign of life for too long. */
export function isStalled(run: CartridgeRun, now: number): boolean {
  const last = run.current?.last_activity_ms;
  return isLiveRun(run.status) && !!last && now - last > STALL_MS;
}

/** "12s", "3m 05s", "1h 02m". */
export function formatDuration(ms: number): string {
  const s = Math.max(0, Math.floor(ms / 1000));
  if (s < 60) return `${s}s`;
  const m = Math.floor(s / 60);
  if (m < 60) return `${m}m ${String(s % 60).padStart(2, '0')}s`;
  return `${Math.floor(m / 60)}h ${String(m % 60).padStart(2, '0')}m`;
}

/** What a tool call is doing, in words. */
const TOOL_ACTIVITY: Record<string, string> = {
  lean_web_search: 'Searching the web',
  lean_web_search_read_chunk: 'Reading search results',
  lean_web_scrape: 'Reading a page',
  lean_web_find_document: 'Looking for a document',
  lean_pdf_read_text: 'Reading a PDF',
  lean_pdf_read_outline: 'Reading a PDF',
  lean_word_read_text: 'Reading a document',
  lean_word_read_outline: 'Reading a document',
  lean_excel_inspect: 'Reading a spreadsheet',
  lean_excel_read_rows: 'Reading a spreadsheet',
  lean_office_check: 'Checking a file',
  lean_excel_write: 'Writing a spreadsheet',
  lean_file_read: 'Reading a file',
  lean_doc_read_chunk: 'Reading a document',
  lean_doc_search: 'Searching a document',
  doc_open: 'Reading a document',
  doc_find: 'Searching a document',
  doc_read: 'Reading a document',
};

/** One line on where a run is: the stage when there is more than one, and
    what it is doing. */
export function runStatusLine(run: CartridgeRun): string {
  switch (run.status) {
    case 'running': {
      const cur = run.current;
      if (!cur) return 'Starting…';
      const running = cur.tools.filter((t) => t.status === 'running').map((t) => t.name);
      const last = running[running.length - 1];
      const doing = last
        ? (TOOL_ACTIVITY[last] ?? 'Using a tool')
        : cur.text
          ? 'Writing'
          : 'Thinking';
      if (run.stages.length < 2) return `${doing}…`;
      const i = run.stages.findIndex((s) => s.id === cur.stage);
      const of = i >= 0 ? ` (${i + 1} of ${run.stages.length})` : '';
      return `${stageLabel(cur.stage)}${of}: ${doing.toLowerCase()}…`;
    }
    case 'done':
      return run.output_path ? `Done. Saved to ${run.output_path}` : 'Done.';
    case 'cancelled':
      return 'Stopped.';
    case 'interrupted':
      return 'Interrupted: Kitty’s engine restarted while it ran.';
    default:
      return run.error ? `Failed: ${run.error}` : 'Failed.';
  }
}

/** The chip label for a deliverable carried into a new chat: its first
    heading when it starts with one, else the cartridge's name. */
export function reportLabel(report: string, name: string): string {
  const first = report.trimStart().split('\n', 1)[0] ?? '';
  const heading = /^#{1,6}\s+(.+?)\s*#*\s*$/.exec(first)?.[1]?.replace(/[*_`]/g, '').trim();
  if (!heading) return name;
  return heading.length > 80 ? `${heading.slice(0, 79)}…` : heading;
}

/** When a run started, in ms: the engine stores `created_at` as SQLite's UTC
    `YYYY-MM-DD HH:MM:SS`. Falls back to the current stage's start. */
export function runStartedMs(run: CartridgeRun): number | null {
  if (run.created_at) {
    const iso = run.created_at.includes('T') ? run.created_at : run.created_at.replace(' ', 'T');
    const ms = Date.parse(/(?:[zZ]|[+-]\d\d:?\d\d)$/.test(iso) ? iso : `${iso}Z`);
    if (!Number.isNaN(ms)) return ms;
  }
  return run.current?.started_ms ?? null;
}

const VARIANT_LABELS: Record<string, string> = {
  factcheck: 'with fact-checking',
  multishot: 'multishot',
  oneshot: 'one pass',
};

/** How the card names a run's variant: nothing for the cartridge's default
    (a critique is always one pass), else words for it. */
export function variantLabel(run: CartridgeRun, catalog: CartridgeInfo[]): string | null {
  const def =
    run.default_variant ?? catalog.find((c) => c.id === run.cartridge.id)?.default_variant;
  if (!run.variant || run.variant === def) return null;
  return VARIANT_LABELS[run.variant] ?? run.variant;
}
