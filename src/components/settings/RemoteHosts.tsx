import { useCallback, useEffect, useState } from 'react';
import { ipc } from '@/lib/ipc';
import {
  entryAddress,
  SUDO_LABELS,
  validAlias,
  type HostFacts,
  type SshHostRow,
  type SshKeyStatus,
  type SshOverview,
  type SshScanResult,
  type SudoMode,
} from '@/lib/ssh';
import { Modal } from '@/components/shared/Modal';
import { confirmDialog } from '@/components/shared/ConfirmDialog';
import { relativeTime } from '@/lib/relativeTime';

/** One line on what a connection test found. Pure. */
export function factsLine(facts: HostFacts | null): string {
  if (!facts) return 'Not tested yet';
  const parts = [facts.os || facts.kernel, facts.user && `as ${facts.user}`];
  if (facts.has.includes('docker')) parts.push('Docker');
  return parts.filter(Boolean).join(' · ');
}

/** Settings → Remote hosts: the servers `/ssh` can work on. Each is an alias
    in the user's own SSH config; Kitty adds what SSH has no place for (how
    sudo works there, what the last test found). */
export function RemoteHosts() {
  const [overview, setOverview] = useState<SshOverview | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [testing, setTesting] = useState<string | null>(null);
  const [testErrors, setTestErrors] = useState<Record<string, string>>({});
  const [adding, setAdding] = useState(false);

  const refresh = useCallback(() => {
    ipc
      .sshOverview()
      .then((o) => {
        setOverview(o);
        setError(null);
      })
      .catch((e) => setError(String(e)));
  }, []);

  useEffect(refresh, [refresh]);

  const test = async (alias: string) => {
    setTesting(alias);
    setTestErrors((t) => ({ ...t, [alias]: '' }));
    try {
      await ipc.sshTestHost(alias);
    } catch (e) {
      setTestErrors((t) => ({ ...t, [alias]: String(e) }));
    } finally {
      setTesting(null);
      refresh();
    }
  };

  const setSudo = async (alias: string, sudo: SudoMode) => {
    try {
      await ipc.sshSetSudo(alias, sudo);
    } catch (e) {
      setError(String(e));
    }
    refresh();
  };

  const remove = async (h: SshHostRow) => {
    const ok = await confirmDialog({
      title: `Remove ${h.alias}?`,
      message:
        'Kitty stops offering it to /ssh. Its entry in your SSH config, and Kitty’s key on the server, stay as they are.',
      confirmLabel: 'Remove',
    });
    if (!ok) return;
    try {
      await ipc.sshRemoveHost(h.alias);
    } catch (e) {
      setError(String(e));
    }
    refresh();
  };

  const addExisting = async (alias: string) => {
    try {
      await ipc.sshAddExistingHost(alias);
      refresh();
      await test(alias);
    } catch (e) {
      setError(String(e));
    }
  };

  return (
    <section className="settings-section">
      <h1>Remote hosts</h1>
      <p className="muted">
        Servers Kitty can work on with <code>/ssh</code>: the model looks around, proposes a plan,
        and runs scripts you approve one by one. Kitty uses your own SSH setup
        {overview?.config_path ? ` (${overview.config_path})` : ''} and never keeps a server
        password.
      </p>
      {error && <p className="error">{error}</p>}
      {overview === null && !error && <p className="muted">Loading…</p>}
      {overview && !overview.available && <p className="error">{overview.missing}</p>}
      {overview?.available && (
        <>
          {overview.hosts.length === 0 && <p className="muted">No servers yet.</p>}
          <div className="provider-list">
            {overview.hosts.map((h) => (
              <div key={h.alias} className="provider-row">
                <div className="provider-row-info">
                  <div className="provider-name">
                    <span className="provider-name-text">{h.alias}</span>
                    <span className="muted"> {entryAddress(h.entry, h.alias)}</span>
                  </div>
                  <div className="muted">
                    {h.entry ? factsLine(h.facts) : 'No longer in your SSH config.'}
                    {h.facts && ` · tested ${relativeTime(h.facts.checked_at, Date.now())}`}
                  </div>
                  {testErrors[h.alias] && <div className="error">{testErrors[h.alias]}</div>}
                </div>
                <div className="row provider-row-actions">
                  <select
                    value={h.sudo}
                    title="How the login user becomes root on this server"
                    onChange={(e) => void setSudo(h.alias, e.target.value as SudoMode)}
                  >
                    {(Object.keys(SUDO_LABELS) as SudoMode[]).map((m) => (
                      <option key={m} value={m}>
                        {SUDO_LABELS[m]}
                      </option>
                    ))}
                  </select>
                  <button disabled={testing !== null} onClick={() => void test(h.alias)}>
                    {testing === h.alias ? 'Testing…' : 'Test'}
                  </button>
                  <button onClick={() => void remove(h)}>Remove</button>
                </div>
              </div>
            ))}
          </div>
          <div className="row">
            <button className="primary" onClick={() => setAdding(true)}>
              Add remote host…
            </button>
          </div>
          {overview.other_entries.length > 0 && (
            <>
              <h2>Also in your SSH config</h2>
              <p className="muted">
                Hosts you already reach with <code>ssh name</code>. They need key login without a
                password prompt to work from Kitty.
              </p>
              <div className="provider-list">
                {overview.other_entries.map((e) => (
                  <div key={e.alias} className="provider-row">
                    <div className="provider-row-info">
                      <div className="provider-name">
                        <span className="provider-name-text">{e.alias}</span>
                        <span className="muted"> {entryAddress(e, e.alias)}</span>
                      </div>
                    </div>
                    <div className="row provider-row-actions">
                      <button disabled={testing !== null} onClick={() => void addExisting(e.alias)}>
                        Use with Kitty
                      </button>
                    </div>
                  </div>
                ))}
              </div>
            </>
          )}
        </>
      )}
      {adding && overview && (
        <AddHostWizard
          initialKey={overview.key}
          taken={[
            ...overview.hosts.map((h) => h.alias),
            ...overview.other_entries.map((e) => e.alias),
          ]}
          onClose={() => {
            setAdding(false);
            refresh();
          }}
        />
      )}
    </section>
  );
}

type Step = 'details' | 'hostkey' | 'key' | 'done';

/** Add remote host: the server's details, its host key, Kitty's key on it,
    then the SSH config entry and a connection test. */
function AddHostWizard({
  initialKey,
  taken,
  onClose,
}: {
  initialKey: SshKeyStatus | null;
  taken: string[];
  onClose: () => void;
}) {
  const [step, setStep] = useState<Step>('details');
  const [alias, setAlias] = useState('');
  const [address, setAddress] = useState('');
  const [user, setUser] = useState('');
  const [port, setPort] = useState(22);
  const [scan, setScan] = useState<SshScanResult | null>(null);
  const [key, setKey] = useState<SshKeyStatus | null>(initialKey);
  const [added, setAdded] = useState(false);
  const [facts, setFacts] = useState<HostFacts | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [copied, setCopied] = useState(false);

  const step1Problem = !validAlias(alias)
    ? 'Give it a short name: letters, digits, dots, dashes.'
    : taken.includes(alias)
      ? `"${alias}" is already in your SSH config.`
      : !address.trim()
        ? 'Enter the server address.'
        : !user.trim()
          ? 'Enter the user name you log in as.'
          : port < 1 || port > 65535
            ? 'The port must be between 1 and 65535.'
            : null;

  const act = async (f: () => Promise<void>) => {
    setBusy(true);
    setError(null);
    try {
      await f();
    } catch (e) {
      setError(String(e));
    } finally {
      setBusy(false);
    }
  };

  const lookUp = () =>
    act(async () => {
      setScan(await ipc.sshScanHost(address.trim(), port));
      setStep('hostkey');
    });

  const trust = () =>
    act(async () => {
      await ipc.sshTrustHost(address.trim(), port);
      setStep('key');
    });

  const makeKey = () => act(async () => setKey(await ipc.sshCreateKey()));

  const openWindow = () =>
    act(async () => ipc.sshOpenInstallWindow(address.trim(), port, user.trim()));

  const copyKey = async () => {
    if (!key?.public_key) return;
    await navigator.clipboard.writeText(key.public_key);
    setCopied(true);
  };

  const testIt = () =>
    act(async () => {
      if (!added) {
        await ipc.sshAddHost(alias, address.trim(), user.trim(), port);
        setAdded(true);
      }
      setFacts(await ipc.sshTestHost(alias));
      setStep('done');
    });

  return (
    <Modal title="Add remote host" onClose={onClose}>
      {step === 'details' && (
        <>
          <p className="muted">
            The server needs SSH running and an account you can log in to with a password, once.
            Kitty then sets up a key so it never needs that password again.
          </p>
          <div className="field">
            <span>Name in Kitty</span>
            <input
              value={alias}
              placeholder="e.g. prod"
              onChange={(e) => setAlias(e.target.value.trim())}
            />
          </div>
          <div className="field">
            <span>Server address</span>
            <input
              value={address}
              placeholder="e.g. 203.0.113.10 or box.example.com"
              onChange={(e) => setAddress(e.target.value)}
            />
          </div>
          <div className="row">
            <div className="field">
              <span>User</span>
              <input value={user} onChange={(e) => setUser(e.target.value)} />
            </div>
            <div className="field">
              <span>Port</span>
              <input
                type="number"
                min={1}
                max={65535}
                value={port}
                onChange={(e) => setPort(Number(e.target.value))}
              />
            </div>
          </div>
          {error && <p className="error">{error}</p>}
          <div className="actions">
            <button
              className="primary"
              disabled={busy || step1Problem !== null}
              title={step1Problem ?? undefined}
              onClick={() => void lookUp()}
            >
              {busy ? 'Contacting the server…' : 'Next'}
            </button>
            <button onClick={onClose}>Cancel</button>
          </div>
        </>
      )}

      {step === 'hostkey' && scan && (
        <>
          {scan.known ? (
            <p>Your computer already trusts this server&apos;s key.</p>
          ) : (
            <>
              <p>
                This is the server&apos;s identity. Trusting it means SSH will refuse to connect if
                it ever changes, which is what protects you from an impostor.
              </p>
              <ul className="ssh-list ssh-fingerprints">
                {scan.fingerprints.map((f) => (
                  <li key={f}>
                    <code>{f}</code>
                  </li>
                ))}
              </ul>
              <p className="muted">
                To check, run <code>ssh-keygen -lf /etc/ssh/ssh_host_ed25519_key.pub</code> on the
                server (or ask whoever runs it) and compare.
              </p>
            </>
          )}
          {error && <p className="error">{error}</p>}
          <div className="actions">
            {scan.known ? (
              <button className="primary" onClick={() => setStep('key')}>
                Next
              </button>
            ) : (
              <button className="primary" disabled={busy} onClick={() => void trust()}>
                Trust this server
              </button>
            )}
            <button onClick={() => setStep('details')}>Back</button>
          </div>
        </>
      )}

      {step === 'key' && (
        <>
          {!key?.exists ? (
            <>
              <p>
                Kitty needs a key of its own to log in with. It is made on this computer, in{' '}
                <code>{key?.path ?? '~/.ssh/kitty_ed25519'}</code>, and never leaves it; only its
                public half goes on servers.
              </p>
              {error && <p className="error">{error}</p>}
              <div className="actions">
                <button className="primary" disabled={busy} onClick={() => void makeKey()}>
                  Make Kitty&apos;s key
                </button>
                <button onClick={onClose}>Cancel</button>
              </div>
            </>
          ) : (
            <>
              <p>
                Now put Kitty&apos;s public key on the server for <strong>{user}</strong>. The
                easiest way: Kitty opens a window where SSH asks for {user}&apos;s password on the
                server. You type it there; Kitty never sees it.
              </p>
              <div className="actions">
                <button disabled={busy} onClick={() => void openWindow()}>
                  Open a window to add the key
                </button>
              </div>
              <p className="muted">
                Or add this line to <code>~/.ssh/authorized_keys</code> for {user} on the server
                yourself:
              </p>
              <pre className="approval-cmd ssh-pubkey">{key.public_key}</pre>
              <div className="actions">
                <button onClick={() => void copyKey()}>{copied ? 'Copied' : 'Copy key'}</button>
              </div>
              {error && <p className="error">{error}</p>}
              <div className="actions">
                <button className="primary" disabled={busy} onClick={() => void testIt()}>
                  {busy ? 'Testing…' : 'The key is on the server: test it'}
                </button>
                <button onClick={onClose}>Cancel</button>
              </div>
              {added && (
                <p className="muted">
                  &ldquo;{alias}&rdquo; is in your SSH config now; test again once the key is on the
                  server.
                </p>
              )}
            </>
          )}
        </>
      )}

      {step === 'done' && facts && (
        <>
          <p>
            Connected to <strong>{alias}</strong>: {factsLine(facts)}.
          </p>
          <p className="muted">
            {facts.sudo_nopasswd
              ? 'Sudo works there without a password, so scripts that need root run once you approve them.'
              : facts.groups.some((g) => ['sudo', 'wheel', 'admin'].includes(g))
                ? 'Sudo asks for a password there: you type it on each script card that needs root.'
                : `${facts.user} cannot use sudo there, so Kitty can only make changes that user is allowed to.`}{' '}
            You can change this in the list.
          </p>
          <p className="muted">
            Try it in a chat: <code>/ssh {alias} what is running on this server?</code>
          </p>
          <div className="actions">
            <button className="primary" onClick={onClose}>
              Done
            </button>
          </div>
        </>
      )}
    </Modal>
  );
}
