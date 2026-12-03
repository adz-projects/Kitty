// `/ssh`: parsing the command, and the shapes its cards and Settings →
// Remote hosts show. The checking is Rust's (`bigtiny::ssh`, `ssh::*`), so
// what a card shows is what running accepts.

/** `/ssh`'s three tools (the engine's `ssh_draft`). */
export const SSH_INSPECT_TOOL = 'ssh_inspect';
export const SSH_PLAN_TOOL = 'propose_ssh_plan';
export const SSH_RUN_TOOL = 'run_ssh_script';

/** A leading `/ssh`: what the user asked for after it (possibly empty), or
    `null` when the text is not the command. Whole word, so "/sshd" is a
    message. */
export function parseSshCommand(text: string): string | null {
  const m = /^\/ssh(?:\s+([\s\S]*))?$/.exec(text.trim());
  if (!m) return null;
  return (m[1] ?? '').trim();
}

/** How the login user becomes root (`ssh::hosts::SudoMode`). */
export type SudoMode = 'none' | 'nopasswd' | 'password';

export const SUDO_LABELS: Record<SudoMode, string> = {
  none: 'No sudo',
  nopasswd: 'Sudo without a password',
  password: 'Sudo with a password',
};

/** What a connection test found (`ssh::hosts::HostFacts`). */
export interface HostFacts {
  user: string;
  os: string;
  kernel: string;
  groups: string[];
  has: string[];
  sudo_nopasswd: boolean;
  checked_at: string;
}

/** One `Host` entry of the user's SSH config (`ssh::hosts::ConfigEntry`). */
export interface SshConfigEntry {
  alias: string;
  hostname: string | null;
  user: string | null;
  port: number | null;
  identity_file: string | null;
  added_by_kitty: boolean;
}

export interface SshHostRow {
  alias: string;
  sudo: SudoMode;
  facts: HostFacts | null;
  /** `null`: the alias is gone from the SSH config. */
  entry: SshConfigEntry | null;
}

export interface SshKeyStatus {
  path: string;
  exists: boolean;
  public_key: string | null;
}

export interface SshOverview {
  available: boolean;
  missing: string | null;
  hosts: SshHostRow[];
  other_entries: SshConfigEntry[];
  key: SshKeyStatus | null;
  config_path: string | null;
}

export interface SshScanResult {
  fingerprints: string[];
  known: boolean;
}

/** `user@host:port`, as far as the entry says. */
export function entryAddress(entry: SshConfigEntry | null, alias: string): string {
  if (!entry) return alias;
  const host = entry.hostname ?? entry.alias;
  const port = entry.port && entry.port !== 22 ? `:${entry.port}` : '';
  return `${entry.user ? `${entry.user}@` : ''}${host}${port}`;
}

/** A proposed plan (`bigtiny::ssh::PlanView`). */
export interface SshPlanView {
  goal: string;
  findings: string | null;
  steps: string[];
  changes: string[];
  verify: string | null;
  rollback: string | null;
  needs_root: boolean;
}

export interface SshScriptFile {
  name: string;
  content: string;
}

/** A script waiting to run (`bigtiny::ssh::ScriptView`). */
export interface SshScriptView {
  host: string;
  purpose: string;
  script: string;
  files: SshScriptFile[];
  as_root: boolean;
  sudo: SudoMode;
  problems: string[];
  notes: string[];
}

/** One line of a comparison (`ssh::diff::DiffLine`). */
export interface DiffLine {
  kind: 'same' | 'add' | 'del' | 'gap';
  text: string;
}

/** What one of a script's files would change on the server
    (`bigtiny::ssh::FileDiff`). */
export interface FileDiff {
  name: string;
  /** Where it goes, as the server resolved it. */
  path: string | null;
  status: 'new' | 'changed' | 'same' | 'unreadable' | 'large' | 'binary' | 'unknown';
  lines: DiffLine[];
  added: number;
  removed: number;
}

/** A file comparison's badge, in words. */
export function diffLabel(d: FileDiff): string {
  switch (d.status) {
    case 'new':
      return `New file, ${d.added} line${d.added === 1 ? '' : 's'}`;
    case 'changed':
      return `+${d.added} \u2212${d.removed}`;
    case 'same':
      return 'Unchanged';
    case 'unreadable':
      return 'The current copy needs root to read';
    case 'large':
      return 'Too large to compare';
    case 'binary':
      return 'Not text';
    default:
      return 'Kitty cannot tell where this goes';
  }
}

/** A diff line's leading mark, as a patch shows it. */
export function diffMark(kind: DiffLine['kind']): string {
  return kind === 'add' ? '+ ' : kind === 'del' ? '- ' : kind === 'gap' ? '\u22ef ' : '  ';
}

/** What running something did (`ssh::run::Outcome`). */
export interface SshOutcome {
  ok: boolean;
  exit_code: number | null;
  output: string;
  truncated: boolean;
  error?: string;
  stopped?: boolean;
  seconds: number;
  log?: string;
}

/** One line of a running script's output (`ssh://output`). */
export interface SshOutputLine {
  session_id: string;
  action_id: string;
  line: string;
}

/** Whether the script card should ask for the sudo password. */
export function needsPassword(view: Pick<SshScriptView, 'as_root' | 'sudo'>): boolean {
  return view.as_root && view.sudo === 'password';
}

/** Most lines the card keeps of a running script's output. */
export const MAX_OUTPUT_LINES = 400;

/** `lines` with `line` added, keeping the last `MAX_OUTPUT_LINES`. */
export function appendOutput(lines: string[], line: string): string[] {
  const next = lines.length >= MAX_OUTPUT_LINES ? lines.slice(1) : lines.slice();
  next.push(line);
  return next;
}

/** A valid name for a new host (`ssh::hosts::valid_alias`). */
export function validAlias(alias: string): boolean {
  return /^[A-Za-z0-9][A-Za-z0-9._-]{0,62}$/.test(alias);
}
