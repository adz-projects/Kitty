import { useEffect, useRef, useState } from 'react';
import { ipc } from '@/lib/ipc';
import { confirmDialog } from '@/components/shared/ConfirmDialog';
import { googleRule } from '@/lib/google';
import type { AllowRule } from '@/lib/types';
import { useRouteStore } from '@/stores/routeStore';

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

/** One provider's remembered answers. */
export interface RuleGroup {
  scope: string | null;
  title: string;
  rules: AllowRule[];
}

/** The rules by whose models they answer for, in provider name order, then
    those of removed providers, then those from before answers had one.
    `providers` is `null` while the names are unknown. Pure. */
export function groupRules(
  rules: AllowRule[],
  providers: Record<string, string> | null
): RuleGroup[] {
  const groups = new Map<string | null, AllowRule[]>();
  for (const r of rules) {
    const scope = r.scope || null;
    groups.set(scope, [...(groups.get(scope) ?? []), r]);
  }
  const rank = (scope: string | null) => (!scope ? 2 : providers && !providers[scope] ? 1 : 0);
  const title = (scope: string | null) => {
    if (!scope) return 'From before permissions were per provider';
    if (!providers) return 'A provider';
    return providers[scope] ?? 'A provider you removed';
  };
  return [...groups]
    .map(([scope, list]) => ({ scope, title: title(scope), rules: list }))
    .sort((a, b) => rank(a.scope) - rank(b.scope) || a.title.localeCompare(b.title));
}

/** Settings → Tool permissions (#8): every "Always allow" given, and a way to
    take each back. A revoked tool (or command) asks again next time. */
export function ToolPermissions() {
  const [rules, setRules] = useState<AllowRule[] | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [providers, setProviders] = useState<Record<string, string> | null>(null);
  const [accounts, setAccounts] = useState<Record<string, string> | null>(null);
  const [busy, setBusy] = useState(false);
  const live = useRef(true);
  const goto = useRouteStore((s) => s.goto);
  const scopeOf = (r: AllowRule) => googleRule(r.tool_name, accounts)?.scope ?? ruleScope(r);

  useEffect(() => {
    live.current = true;
    void ipc
      .listProviderAccounts()
      .then(
        (list) => live.current && setProviders(Object.fromEntries(list.map((p) => [p.id, p.name])))
      )
      .catch(() => {});
    return () => {
      live.current = false;
    };
  }, []);

  // Only a rule about Google has an account to name.
  const aboutGoogle = !!rules?.some((r) => googleRule(r.tool_name, null));
  useEffect(() => {
    if (!aboutGoogle) return;
    void ipc
      .googleOverview()
      .then((g) => {
        // Off or out of reach says nothing about which accounts there are.
        if (!live.current || !g.enabled || g.error) return;
        setAccounts(Object.fromEntries(g.accounts.map((a) => [a.id, a.name])));
      })
      .catch(() => {});
  }, [aboutGoogle]);

  const load = () =>
    ipc
      .listAllowRules()
      .then((all) => live.current && setRules(all))
      .catch((e) => live.current && setError(String(e)));
  useEffect(() => void load(), []);

  const revoke = async (revoked: AllowRule[], message: string) => {
    const ok = await confirmDialog({
      title: revoked.length === 1 ? 'Revoke this permission?' : 'Revoke these permissions?',
      message,
      confirmLabel: 'Revoke',
    });
    if (!ok) return;
    setError(null);
    setBusy(true);
    try {
      for (const r of revoked) await ipc.revokeAllowRule(r.id);
    } catch (e) {
      setError(String(e));
    }
    await load();
    setBusy(false);
  };

  return (
    <section className="settings-section">
      <h1>Tool permissions</h1>
      <p className="muted">
        What each provider&apos;s models may do is set on the provider. Here are the answers you
        asked Kitty to remember.
      </p>
      <div className="row">
        <button onClick={() => goto('settings', { section: 'providers' })}>Open Providers</button>
      </div>
      {error && <p className="error">{error}</p>}
      <div className="settings-subhead">
        <h2>Always allowed</h2>
        <p className="muted">
          An answer counts for the provider whose model asked. Switching something off for a
          provider overrides it.
        </p>
      </div>
      {rules === null && !error && <p className="muted">Loading…</p>}
      {rules?.length === 0 && <p className="muted">Nothing is always allowed.</p>}
      {groupRules(rules ?? [], providers).map((g) => (
        <div key={g.scope ?? ''} className="rule-group">
          <div className="rule-group-head">
            <h3>{g.title}</h3>
            {g.rules.length > 1 && (
              <button
                className="link"
                disabled={busy}
                onClick={() =>
                  void revoke(
                    g.rules,
                    `Kitty will ask again for all ${g.rules.length} under “${g.title}”.`
                  )
                }
              >
                Revoke all
              </button>
            )}
          </div>
          {!g.scope && (
            <p className="muted">Where a provider is set to Ask, Kitty still asks about these.</p>
          )}
          <div className="provider-list">
            {g.rules.map((r) => (
              <div key={r.id} className="provider-row">
                <div className="provider-row-info">
                  <div className="provider-name">
                    <span className="provider-name-text">
                      {googleRule(r.tool_name, accounts)?.title ?? r.tool_name}
                    </span>
                  </div>
                  <div className="muted">Allowed: {scopeOf(r)}</div>
                </div>
                <div className="row provider-row-actions">
                  <button
                    disabled={busy}
                    onClick={() => void revoke([r], `Kitty will ask again for ${scopeOf(r)}.`)}
                  >
                    Revoke
                  </button>
                </div>
              </div>
            ))}
          </div>
        </div>
      ))}
    </section>
  );
}
