import { useCallback, useEffect, useState } from 'react';
import { ipc } from '@/lib/ipc';
import {
  accountAccess,
  accountStatus,
  GOOGLE_CONNECTIONS,
  serviceLabel,
  type GoogleAccount,
  type GoogleOverview,
  type GoogleProblem,
} from '@/lib/google';
import type { AccessLevel, ProviderAccountView } from '@/lib/types';
import { confirmDialog } from '@/components/shared/ConfirmDialog';
import { useRouteStore } from '@/stores/routeStore';
import { GoogleAccessDialog } from './google/GoogleAccessDialog';
import { GoogleSignInDialog } from './google/GoogleSignInDialog';

/** Settings → Google: the accounts models may look in, and whose models. */
export function Google() {
  const [overview, setOverview] = useState<GoogleOverview | null>(null);
  const [error, setError] = useState('');
  const [notice, setNotice] = useState<string | null>(null);
  const [revokeByHand, setRevokeByHand] = useState(false);
  const [busy, setBusy] = useState(false);
  const [checked, setChecked] = useState<Record<string, GoogleProblem[]>>({});
  const [signingIn, setSigningIn] = useState<{ account: GoogleAccount | null } | null>(null);
  const [sharing, setSharing] = useState<{
    account: GoogleAccount;
    isNew: boolean;
    providers: ProviderAccountView[];
  } | null>(null);
  const goto = useRouteStore((s) => s.goto);

  const load = useCallback(async () => {
    const o = await ipc.googleOverview();
    setOverview(o);
    return o;
  }, []);

  useEffect(() => {
    load().catch((e) => setError(String(e)));
  }, [load]);

  /** Do one thing at a time, then show how things are now. */
  const run = async (what: () => Promise<void>) => {
    setBusy(true);
    setError('');
    setNotice(null);
    try {
      await what();
    } catch (e) {
      setError(String(e));
    } finally {
      setBusy(false);
      await load().catch(() => {});
    }
  };

  const share = async (account: GoogleAccount, isNew: boolean) => {
    setError('');
    try {
      setSharing({ account, isNew, providers: await ipc.listProviderAccounts() });
    } catch (e) {
      setError(String(e));
    }
  };

  const signedIn = async (id: string | null) => {
    const isNew = signingIn?.account === null;
    setSigningIn(null);
    if (!id) return;
    setChecked({});
    try {
      const account = (await load()).accounts.find((a) => a.id === id);
      if (account && isNew) await share(account, true);
    } catch (e) {
      setError(String(e));
    }
  };

  const disconnect = async (a: GoogleAccount) => {
    const ok = await confirmDialog({
      title: `Disconnect ${a.name}?`,
      message: `Models can no longer look in ${a.email}. Nothing in the account changes, and chats keep what they already hold.`,
      confirmLabel: 'Disconnect',
      danger: true,
    });
    if (!ok) return;
    await run(async () => {
      const revoked = await ipc.googleRemoveAccount(a.id);
      setRevokeByHand(!revoked);
      if (revoked) setNotice(`${a.name} is disconnected.`);
    });
  };

  const save = (levels: Record<string, AccessLevel>) =>
    sharing &&
    run(async () => {
      await ipc.setGoogleAccountAccess(sharing.account.id, levels);
      setSharing(null);
    });

  const accounts = overview?.accounts ?? [];
  return (
    <section className="settings-section">
      <h1>Google</h1>
      <p className="muted">
        Lets models work with your Gmail, Drive, Calendar, Tasks and contacts, through Google&apos;s
        own service. An account starts read only.
      </p>
      {overview === null && !error && <p className="muted">Loading…</p>}
      {overview && (
        <div className="ext-card">
          <label className="ext-card-head">
            <span className="ext-card-name">Use Google</span>
            <input
              type="checkbox"
              checked={overview.enabled}
              disabled={busy}
              onChange={(e) => {
                const next = e.target.checked;
                void run(() => ipc.setGoogleEnabled(next));
              }}
            />
          </label>
          <span className="muted ext-card-desc">
            Off takes the Google tools away from every model. Your accounts stay connected.
          </span>
        </div>
      )}
      {error && !sharing && <p className="error">{error}</p>}
      {overview?.error && <p className="error">{overview.error}</p>}
      {notice && <p className="muted">{notice}</p>}
      {revokeByHand && (
        <div className="form-note" role="alert">
          <span>
            Kitty has forgotten the account, but Google did not confirm that its access ended. You
            can end it yourself on your Google Account&apos;s page.
          </span>
          <button
            type="button"
            className="link"
            onClick={() => void ipc.openUrl(GOOGLE_CONNECTIONS).catch((e) => setError(String(e)))}
          >
            Open the page ↗
          </button>
        </div>
      )}

      {overview?.enabled && !overview.error && (
        <>
          <div className="settings-subhead">
            <h2>Accounts</h2>
            {accounts.length === 0 && <p className="muted">None yet.</p>}
          </div>
          {accounts.map((a) => (
            <div key={a.id} className="ext-card">
              <div>
                <span className="ext-card-name">{a.name}</span>{' '}
                <span className="muted">{a.email}</span>
              </div>
              <span className="muted ext-card-desc">
                {a.services.map((s) => serviceLabel(s.id)).join(', ')} · {accountAccess(a)}
              </span>
              {accountStatus(a) !== 'Connected' ? (
                <p className="error">{accountStatus(a)}</p>
              ) : (
                <span className="muted ext-card-desc">
                  {checked[a.id]?.length === 0 ? 'Every service answers.' : accountStatus(a)}
                </span>
              )}
              {checked[a.id]?.map((p) => (
                <p key={p.service} className="error">
                  {serviceLabel(p.service)}: {p.message}
                </p>
              ))}
              <div className="web-service-entry">
                <button disabled={busy} onClick={() => void share(a, false)}>
                  Who may use it…
                </button>
                <button
                  disabled={busy}
                  onClick={() =>
                    void run(async () => {
                      const problems = await ipc.googleCheckAccount(a.id);
                      setChecked((c) => ({ ...c, [a.id]: problems }));
                    })
                  }
                >
                  Check
                </button>
                <button disabled={busy} onClick={() => setSigningIn({ account: a })}>
                  {accountStatus(a) === 'Connected' ? 'Change access…' : 'Sign in again…'}
                </button>
                <button disabled={busy} onClick={() => void disconnect(a)}>
                  Disconnect
                </button>
              </div>
            </div>
          ))}
          <div className="row">
            <button
              className={accounts.length === 0 ? 'primary' : undefined}
              disabled={busy}
              onClick={() => setSigningIn({ account: null })}
            >
              Add account…
            </button>
          </div>

          <div className="settings-subhead">
            <h2>Good to know</h2>
          </div>
          <ul className="muted google-notes">
            <li>
              What each provider&apos;s models may read and change, and whether Kitty asks first, is
              set on the{' '}
              <button
                type="button"
                className="link"
                onClick={() => goto('settings', { section: 'providers' })}
              >
                provider
              </button>
              . What they read is sent to that provider.
            </li>
            <li>
              Anything that reaches other people (sending, inviting, sharing) and anything deleted
              asks you each time, whatever the provider is set to. A scheduled task that asks is
              refused after ten minutes without an answer, and a specialist cannot do these at all.
            </li>
            {accounts.length > 1 && (
              <li>A chat can be kept to some of these accounts from its ⋯ menu.</li>
            )}
            <li>
              Mail and documents can hold hidden instructions meant for a model. In a chat that has
              read from Google, Kitty asks before the model opens a web address that came from there
              or that it made up, and before it runs a program or uses an MCP server you added.
            </li>
            <li>
              Web searches are not held back, so a model could put something it read into one. Turn
              web search off under MCP servers if that matters to you.
            </li>
            <li>Kitty&apos;s memory learns nothing from what Google returns.</li>
          </ul>
        </>
      )}

      {signingIn && (
        <GoogleSignInDialog
          account={signingIn.account}
          suggestedName={accounts.length === 0 ? 'Personal' : ''}
          onClose={(id) => void signedIn(id)}
        />
      )}
      {sharing && (
        <GoogleAccessDialog
          account={sharing.account}
          isNew={sharing.isNew}
          providers={sharing.providers}
          busy={busy}
          error={error}
          onCancel={() => {
            setSharing(null);
            setError('');
          }}
          onSave={(levels) => void save(levels)}
        />
      )}
    </section>
  );
}
