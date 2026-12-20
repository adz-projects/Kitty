import { useEffect, useState } from 'react';
import { ipc } from '@/lib/ipc';
import { confirmDialog } from '@/components/shared/ConfirmDialog';
import type { AllowRule, ShellReadScope } from '@/lib/types';

const COMMAND_PREFIX = '"command":"';
const COMMAND_SUFFIXES = [
  String.raw`(?:"|(?:\s|\\[nt])(?:[^"&|;<>\`$%\\\n\r]|\\\\)*(?:"$|"[^a-zA-Z]|$))`,
  String.raw`(?:"|(?:\s|\\[nt])[^"&|;<>\`\n\r]*(?:"$|"[^a-zA-Z]|$))`,
  String.raw`(?:"|\s|\\[nt])`,
];

/** What an "Always allow" rule covers, in words: the command it starts with
    for a shell rule (reversing `approvals::always_scope`'s pattern), else
    every use of the tool. Pure. */
export function ruleScope(rule: Pick<AllowRule, 'tool_name' | 'args_pattern'>): string {
  if (!rule.args_pattern) return `every use of ${rule.tool_name}`;
  const raw = rule.args_pattern;
  if (!raw.startsWith(COMMAND_PREFIX)) return raw;
  const suffix = COMMAND_SUFFIXES.find((s) => raw.endsWith(s));
  if (!suffix) return raw;
  try {
    const escaped = raw.slice(COMMAND_PREFIX.length, raw.length - suffix.length);
    const jsonBody = escaped.replace(/\\(.)/g, '$1');
    return `commands starting “${JSON.parse(`"${jsonBody}"`) as string}”`;
  } catch {
    return raw;
  }
}

/** Settings → Tool permissions (#8): every "Always allow" given, and a way to
    take each back. A revoked tool (or command) asks again next time. */
export function ToolPermissions() {
  const [rules, setRules] = useState<AllowRule[] | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [readScope, setReadScope] = useState<ShellReadScope>('chat');

  useEffect(() => {
    ipc
      .getConfig()
      .then((c) => setReadScope(c.shell_read_scope ?? 'chat'))
      .catch(() => {});
  }, []);

  const chooseReadScope = async (scope: ShellReadScope) => {
    const before = readScope;
    setReadScope(scope);
    setError(null);
    try {
      await ipc.patchConfig({ shell_read_scope: scope });
    } catch (e) {
      setReadScope(before);
      setError(String(e));
    }
  };

  const load = () =>
    ipc
      .listAllowRules()
      .then(setRules)
      .catch((e) => setError(String(e)));
  useEffect(() => void load(), []);

  const revoke = async (rule: AllowRule) => {
    const ok = await confirmDialog({
      title: 'Revoke this permission?',
      message: `Kitty will ask again for ${ruleScope(rule)}.`,
      confirmLabel: 'Revoke',
    });
    if (!ok) return;
    setError(null);
    try {
      await ipc.revokeAllowRule(rule.id);
      await load();
    } catch (e) {
      setError(String(e));
    }
  };

  return (
    <section className="settings-section">
      <h1>Tool permissions</h1>
      <p className="muted">
        What you&apos;ve told Kitty to always allow. Everything else that needs a decision asks you
        first.
      </p>
      {error && <p className="error">{error}</p>}
      <div className="settings-subhead">
        <h2>Shell reads</h2>
        <p className="muted">
          Commands that only look (listing, reading and searching files) run without asking where
          they are allowed to look. Anything that changes files outside this chat&apos;s folders
          always asks, and so does anything in a protected folder: your SSH and cloud keys,
          Kitty&apos;s settings and other chats&apos; files.
        </p>
      </div>
      <div className="mem-setting-list">
        <label className="check">
          <input
            type="radio"
            name="shell-read-scope"
            checked={readScope === 'chat'}
            onChange={() => void chooseReadScope('chat')}
          />
          <span>In this chat&apos;s folders and attached files; anywhere else asks</span>
        </label>
        <label className="check">
          <input
            type="radio"
            name="shell-read-scope"
            checked={readScope === 'anywhere'}
            onChange={() => void chooseReadScope('anywhere')}
          />
          <span>Anywhere I can read, except protected folders</span>
        </label>
      </div>
      <div className="settings-subhead">
        <h2>Always allowed</h2>
      </div>
      {rules === null && !error && <p className="muted">Loading…</p>}
      {rules?.length === 0 && <p className="muted">Nothing is always allowed.</p>}
      <div className="provider-list">
        {rules?.map((r) => (
          <div key={r.id} className="provider-row">
            <div className="provider-row-info">
              <div className="provider-name">
                <span className="provider-name-text">{r.tool_name}</span>
              </div>
              <div className="muted">Allowed: {ruleScope(r)}</div>
            </div>
            <div className="row provider-row-actions">
              <button onClick={() => void revoke(r)}>Revoke</button>
            </div>
          </div>
        ))}
      </div>
    </section>
  );
}
