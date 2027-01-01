import { useState } from 'react';
import { Dialog } from '@/components/shared/Dialog';
import { levelOf } from '@/lib/access';
import { accountKey, startingUse, usesAnyService, type GoogleAccount } from '@/lib/google';
import { TrustBadge } from '@/lib/provider_trust';
import type { AccessLevel, ProviderAccountView } from '@/lib/types';
import { isLocal } from '../providers/providerUtils';
import { LevelSwitch } from '../access/LevelSwitch';

/** Which providers' models may use a Google account: asked once it is
    connected, and again from its card. */
export function GoogleAccessDialog({
  account,
  isNew,
  providers,
  busy,
  error,
  onCancel,
  onSave,
}: {
  account: GoogleAccount;
  isNew: boolean;
  providers: ProviderAccountView[];
  busy: boolean;
  error: string;
  onCancel: () => void;
  onSave: (levels: Record<string, AccessLevel>) => void;
}) {
  const [levels, setLevels] = useState(() =>
    startingUse(
      providers.map((p) => ({
        id: p.id,
        trusted: p.is_trusted || isLocal(p.base_url),
        level: levelOf(p.access, accountKey(account.id)),
      })),
      isNew
    )
  );
  return (
    <Dialog title={`Who may use “${account.name}”?`} onClose={onCancel} blocking={busy}>
      <p className="muted">
        What a model finds in this account is sent to its provider. Choose which providers&apos;
        models may look in it; what they may read there, and whether Kitty asks you first, is set on
        each provider.
      </p>
      <div className="access-rows">
        {providers.map((p) => (
          <div className="access-row" key={p.id}>
            <div className="access-row-text">
              <span className="access-row-label">{p.name}</span>
              <small className="muted trust-note">
                <TrustBadge tier={p.network_tier} isTrusted={p.is_trusted} />
              </small>
              {levels[p.id] === 'on' && !usesAnyService(p.access, account) && (
                <small className="muted">
                  Its models may not use any of this account&apos;s services yet, so this does
                  nothing until you allow one under Providers.
                </small>
              )}
            </div>
            <LevelSwitch
              name={`google-access-${p.id}`}
              label={p.name}
              value={levels[p.id]}
              choices={busy ? [] : ['off', 'on']}
              unavailable={() => (busy ? 'Saving…' : 'An account is only on or off')}
              onChange={(level) => setLevels((l) => ({ ...l, [p.id]: level }))}
            />
          </div>
        ))}
        {providers.length === 0 && (
          <p className="muted">There is no provider yet. A new one starts without this account.</p>
        )}
      </div>
      {error && (
        <div className="chat-error" role="alert">
          {error}
        </div>
      )}
      <div className="modal-actions">
        {providers.length === 0 ? (
          <button className="primary" onClick={onCancel}>
            Close
          </button>
        ) : (
          <>
            <button onClick={onCancel} disabled={busy}>
              {isNew ? 'Nobody yet' : 'Cancel'}
            </button>
            <button className="primary" onClick={() => onSave(levels)} disabled={busy}>
              {busy ? 'Saving…' : 'Save'}
            </button>
          </>
        )}
      </div>
    </Dialog>
  );
}
