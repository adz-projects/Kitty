import { useState } from 'react';
import { ipc } from '@/lib/ipc';
import { isAndroid } from '@/lib/platform';
import { Dialog } from '@/components/shared/Dialog';
import {
  GOOGLE_PHONE_REDIRECT,
  GOOGLE_SERVICES,
  googleSetupPage,
  serviceLabel,
  type GoogleAccount,
  type GoogleProblem,
} from '@/lib/google';

/** Connect a Google account, or sign one in again. Kitty opens Google's pages
    in the user's own browser; it never sees their password. */
export function GoogleSignInDialog({
  account,
  suggestedName = 'Personal',
  onClose,
}: {
  /** `null` for a new one. */
  account: GoogleAccount | null;
  suggestedName?: string;
  /** With the account's id once it is connected. */
  onClose: (connected: string | null) => void;
}) {
  const phone = isAndroid();
  const [name, setName] = useState(account?.name ?? suggestedName);
  const [services, setServices] = useState<string[]>(
    () => account?.services.map((s) => s.id) ?? GOOGLE_SERVICES.map((s) => s.id)
  );
  const [canWrite, setCanWrite] = useState(account?.can_write ?? false);
  const [allFiles, setAllFiles] = useState(account?.all_files ?? false);
  const [file, setFile] = useState<string | null>(null);
  const [newClient, setNewClient] = useState(account === null);
  const [waiting, setWaiting] = useState(false);
  const [error, setError] = useState('');
  const [done, setDone] = useState<{ id: string; problems: GoogleProblem[] } | null>(null);
  const [fileDeleted, setFileDeleted] = useState(false);

  const attempt = async (what: () => Promise<void>) => {
    setError('');
    try {
      await what();
    } catch (e) {
      setError(String(e));
    }
  };

  const pick = () =>
    attempt(async () => {
      const picked = await ipc.googlePickClientFile();
      if (picked) setFile(picked);
    });

  const signIn = () =>
    attempt(async () => {
      setWaiting(true);
      try {
        const connected = await ipc.googleSignIn({
          account: account?.id ?? null,
          name: name.trim(),
          services,
          can_write: canWrite,
          all_files: canWrite && allFiles && services.includes('drive'),
          use_client_file: newClient,
        });
        setDone({ id: connected.account, problems: connected.problems });
      } finally {
        setWaiting(false);
      }
    });

  const close = () => {
    if (waiting) void ipc.googleCancelSignIn().catch(() => {});
    onClose(done?.id ?? null);
  };

  if (done) {
    return (
      <Dialog title="Connected" onClose={close}>
        {done.problems.length === 0 ? (
          <p>Every service you chose answers.</p>
        ) : (
          <>
            <p>The account is connected, but these do not answer yet:</p>
            <ul>
              {done.problems.map((p) => (
                <li key={p.service}>
                  <strong>{serviceLabel(p.service)}</strong>: {p.message}
                </li>
              ))}
            </ul>
            <p className="muted">
              A service Google has just switched on can take a few minutes. “Check” on the account
              asks again.
            </p>
          </>
        )}
        {newClient && !fileDeleted && (
          <div className="form-note">
            <span className="muted">
              {file} holds a secret and is no longer needed: the sign-in is kept encrypted on this{' '}
              {phone ? 'phone. Delete it from your downloads.' : 'computer.'}
            </span>
            {!phone && (
              <button
                type="button"
                className="link"
                onClick={() =>
                  void attempt(async () => {
                    await ipc.googleDeleteClientFile();
                    setFileDeleted(true);
                  })
                }
              >
                Delete the file
              </button>
            )}
          </div>
        )}
        {fileDeleted && <p className="muted">The file is deleted.</p>}
        {error && <p className="error">{error}</p>}
        <div className="modal-actions">
          <button className="primary" onClick={close}>
            {account ? 'Done' : 'Next: who may use it'}
          </button>
        </div>
      </Dialog>
    );
  }

  const ready = name.trim() !== '' && services.length > 0 && (!newClient || file !== null);
  const step = (n: number, text: string) => (newClient ? `${n}. ${text}` : text);
  return (
    <Dialog
      title={account ? `Access to “${account.name}”` : 'Add a Google account'}
      onClose={close}
      className="google-dialog"
    >
      {newClient && (
        <>
          <div className="google-step">
            <h3>1. Make your own key at Google</h3>
            <p className="muted">
              Google asks for a project of your own, which is free. On its page, keep “Create a new
              project”, leave the type at {phone ? '“Web application”' : '“Desktop app”'} and “Use
              this client for an AI-powered agent” on, and press Continue. Then press Download JSON.
            </p>
            {phone && (
              <p className="muted">
                Where it asks for an authorized redirect URI, enter exactly{' '}
                <code>{GOOGLE_PHONE_REDIRECT}</code> before you continue.
              </p>
            )}
            <button
              type="button"
              disabled={waiting}
              onClick={() => void attempt(() => ipc.openUrl(googleSetupPage(phone)))}
            >
              Open Google&apos;s page ↗
            </button>
          </div>
          <div className="google-step">
            <h3>2. Give Kitty the file</h3>
            <div className="web-service-entry">
              <button type="button" disabled={waiting} onClick={() => void pick()}>
                Choose the file…
              </button>
              <span className="muted">{file ?? 'Its name starts with client_secret'}</span>
            </div>
          </div>
        </>
      )}
      <div className="google-step">
        <h3>{step(3, 'Sign in')}</h3>
        <label className="field">
          <span>Name for the account</span>
          <input
            value={name}
            maxLength={60}
            disabled={waiting}
            onChange={(e) => setName(e.target.value)}
          />
        </label>
        <div className="google-services" role="group" aria-label="Services">
          {GOOGLE_SERVICES.map((s) => (
            <label key={s.id} className="check">
              <input
                type="checkbox"
                disabled={waiting}
                checked={services.includes(s.id)}
                onChange={(e) =>
                  setServices((all) =>
                    GOOGLE_SERVICES.map((x) => x.id).filter((id) =>
                      id === s.id ? e.target.checked : all.includes(id)
                    )
                  )
                }
              />
              <span>{s.label}</span>
            </label>
          ))}
        </div>
        <div className="google-services" role="radiogroup" aria-label="What Kitty may do there">
          <label className="check">
            <input
              type="radio"
              name="google-write"
              disabled={waiting}
              checked={!canWrite}
              onChange={() => setCanWrite(false)}
            />
            <span>Read only</span>
          </label>
          <label className="check">
            <input
              type="radio"
              name="google-write"
              disabled={waiting}
              checked={canWrite}
              onChange={() => setCanWrite(true)}
            />
            <span>Read and write</span>
          </label>
        </div>
        {canWrite && services.includes('drive') && (
          <label className="check">
            <input
              type="checkbox"
              disabled={waiting}
              checked={allFiles}
              onChange={(e) => setAllFiles(e.target.checked)}
            />
            <span>
              Let Kitty change files it didn&apos;t make{' '}
              <span className="muted">Otherwise it can change only files it put in Drive.</span>
            </span>
          </label>
        )}
        <p className="muted">
          {canWrite
            ? 'With this, models you allow can draft and send email, and save files, events and tasks. Sending, inviting, sharing and deleting ask you each time.'
            : 'Kitty asks Google for permission to read these, not to change anything.'}{' '}
          {account && 'Any change here needs a new sign-in. '}
          Your browser opens; leave the permissions ticked there. You have five minutes.
        </p>
      </div>
      {account && !newClient && (
        <button
          type="button"
          className="link"
          disabled={waiting}
          onClick={() => setNewClient(true)}
        >
          Use a new key from Google
        </button>
      )}
      {error && (
        <div className="chat-error" role="alert">
          {error}
        </div>
      )}
      {waiting && (
        <p className="muted" role="status">
          Waiting for you to finish in the browser…
        </p>
      )}
      <div className="modal-actions">
        <button onClick={close}>Cancel</button>
        <button className="primary" disabled={!ready || waiting} onClick={() => void signIn()}>
          {waiting ? 'Waiting…' : 'Sign in with Google'}
        </button>
      </div>
    </Dialog>
  );
}
