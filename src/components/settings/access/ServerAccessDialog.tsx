import { useState } from 'react';
import { Dialog } from '@/components/shared/Dialog';
import { levelOf, stricter } from '@/lib/access';
import { TrustBadge } from '@/lib/provider_trust';
import type { AccessLevel, ProviderAccountView } from '@/lib/types';
import { isLocal } from '../providers/providerUtils';
import { SERVERS_HELP } from './AccessRows';
import { LevelSwitch } from './LevelSwitch';

/** The level each provider starts with for a server: what it has for one
    already added; for a new one, on for the trusted and off for the rest, or
    what the provider gives new servers where that is stricter. */
export function startingLevels(
  accounts: ProviderAccountView[],
  serverId: string | null
): Record<string, AccessLevel> {
  return Object.fromEntries(
    accounts.map((a) => {
      const suggested: AccessLevel = a.is_trusted || isLocal(a.base_url) ? 'on' : 'off';
      const own = levelOf(a.access, `server:${serverId ?? ''}`);
      return [a.id, serverId ? (own ?? suggested) : (stricter(own, suggested) ?? suggested)];
    })
  );
}

/** Which providers' models may use an MCP server: asked before a new one is
    added, and again from its card. */
export function ServerAccessDialog({
  serverName,
  serverId,
  accounts,
  busy,
  error,
  onCancel,
  onSave,
}: {
  serverName: string;
  /** `null` for a server about to be added. */
  serverId: string | null;
  accounts: ProviderAccountView[];
  busy: boolean;
  error: string;
  onCancel: () => void;
  onSave: (levels: Record<string, AccessLevel>) => void;
}) {
  const [levels, setLevels] = useState(() => startingLevels(accounts, serverId));
  return (
    <Dialog title={`Who may use “${serverName}”?`} onClose={onCancel}>
      <p className="muted">
        Choose which providers&apos; models get its tools. {SERVERS_HELP} You can change this later
        here or on each provider.
      </p>
      <div className="access-rows">
        {accounts.map((a) => (
          <div className="access-row" key={a.id}>
            <div className="access-row-text">
              <span className="access-row-label">{a.name}</span>
              <small className="muted trust-note">
                <TrustBadge tier={a.network_tier} isTrusted={a.is_trusted} />
              </small>
            </div>
            <LevelSwitch
              name={`server-access-${a.id}`}
              label={a.name}
              value={levels[a.id]}
              choices={['off', 'ask', 'on']}
              onChange={(level) => setLevels((l) => ({ ...l, [a.id]: level }))}
            />
          </div>
        ))}
      </div>
      {error && (
        <div className="chat-error" role="alert">
          {error}
        </div>
      )}
      <div className="modal-actions">
        <button onClick={onCancel} disabled={busy}>
          {serverId ? 'Cancel' : 'Back'}
        </button>
        <button className="primary" onClick={() => onSave(levels)} disabled={busy}>
          {busy ? 'Saving…' : serverId ? 'Save' : 'Add server'}
        </button>
      </div>
    </Dialog>
  );
}
