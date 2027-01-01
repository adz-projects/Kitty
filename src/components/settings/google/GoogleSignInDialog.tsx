import { useEffect, useRef, useState } from 'react';
import { ipc } from '@/lib/ipc';
import { isAndroid } from '@/lib/platform';
import { Dialog } from '@/components/shared/Dialog';
import {
  canChangeAny,
  GOOGLE_PHONE_REDIRECT,
  GOOGLE_SERVICES,
  googleSetupPage,
  serviceLabel,
  signInBlocked,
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
  /** With the account's id once it is connected, and what did not answer if
      that is known by then. */
  onClose: (connected: string | null, problems?: GoogleProblem[]) => void;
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
  const [done, setDone] = useState<string | null>(null);
  /** `null` while the services are being asked. */
  const [problems, setProblems] = useState<GoogleProblem[] | null>(null);
  const [checkError, setCheckError] = useState('');
  const [fileDeleted, setFileDeleted] = useState(false);
  const [copied, setCopied] = useState(false);
  const [cancelling, setCancelling] = useState(false);
  const cancelled = useRef(false);
  const inBrowser = useRef(false);
  /** Closed, by the user or with the page: nothing more is reported. */
  const over = useRef(false);
  const writes = canWrite && canChangeAny(services);

  // Leaving Settings is a cancel too.
  useEffect(() => {
    over.current = false;
    return () => {
      over.current = true;
      if (inBrowser.current) void ipc.googleCancelSignIn().catch(() => {});
    };
  }, []);

  const finish = (connected: string | null, found?: GoogleProblem[]) => {
    if (over.current) return;
    over.current = true;
    onClose(connected, found);
  };

  useEffect(() => {
    if (!copied) return;
    const timer = window.setTimeout(() => setCopied(false), 2000);
    return () => window.clearTimeout(timer);
  }, [copied]);

  const copyAddress = async () => {
    setError('');
    try {
      await navigator.clipboard.writeText(GOOGLE_PHONE_REDIRECT);
      setCopied(true);
    } catch {
      setError('It could not be copied. Press and hold the address to copy it yourself.');
    }
  };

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

  const signIn = async () => {
    setError('');
    setWaiting(true);
    inBrowser.current = true;
    cancelled.current = false;
    let id: string;
    try {
      id = await ipc.googleSignIn({
        account: account?.id ?? null,
        name: name.trim(),
        services,
        can_write: writes,
        all_files: writes && allFiles && services.includes('drive'),
        use_client_file: newClient,
      });
    } catch (e) {
      if (cancelled.current) finish(null);
      else setError(String(e));
      return;
    } finally {
      inBrowser.current = false;
      setWaiting(false);
      setCancelling(false);
    }
    if (over.current) return;
    // Also when the user cancelled a moment too late: it is connected now.
    setDone(id);
    try {
      setProblems(await ipc.googleCheckAccount(id));
    } catch (e) {
      setCheckError(String(e));
    }
  };

  const close = () => {
    if (!waiting) return finish(done, problems ?? undefined);
    // `signIn` closes this once it hears that the wait is over.
    cancelled.current = true;
    setCancelling(true);
    ipc.googleCancelSignIn().catch(() => finish(null));
  };

  if (done) {
    return (
      <Dialog title="Connected" onClose={close}>
        {checkError ? (
          <p>The account is connected. Its services could not be checked: {checkError}</p>
        ) : problems === null ? (
          <p role="status">The account is connected. Checking that its services answer…</p>
        ) : problems.length === 0 ? (
          <p>Every service you chose answers.</p>
        ) : (
          <>
            <p>The account is connected, but these do not answer yet:</p>
            <ul>
              {problems.map((p) => (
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

  const blocked = signInBlocked({ name, services, needsFile: newClient && file === null });
  const step = (n: number, text: string) => (newClient ? `${n}. ${text}` : text);
  return (
    <Dialog
      title={account ? `Access to “${account.name}”` : 'Add a Google account'}
      onClose={close}
      blocking={cancelling}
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
                <code>{GOOGLE_PHONE_REDIRECT}</code> before you continue.{' '}
                <button
                  type="button"
                  className="link"
                  disabled={waiting}
                  onClick={() => void copyAddress()}
                >
                  {copied ? 'Copied' : 'Copy'}
                </button>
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
            placeholder="e.g. Personal or Work"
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
        {canChangeAny(services) && (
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
        )}
        {writes && services.includes('drive') && (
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
          {writes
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
      {account && newClient && (
        <button
          type="button"
          className="link"
          disabled={waiting}
          onClick={() => setNewClient(false)}
        >
          Keep the key this account has
        </button>
      )}
      {error && (
        <div className="chat-error" role="alert">
          {error}
        </div>
      )}
      {waiting && (
        <p className="muted" role="status">
          Waiting for you to finish in the browser…{' '}
          <button
            type="button"
            className="link"
            disabled={cancelling}
            onClick={() => void attempt(ipc.googleReopenSignIn)}
          >
            Open Google&apos;s page again
          </button>
        </p>
      )}
      {!waiting && blocked && <p className="muted">{blocked}</p>}
      <div className="modal-actions">
        <button onClick={close} disabled={cancelling}>
          {cancelling ? 'Cancelling…' : 'Cancel'}
        </button>
        <button
          className="primary"
          disabled={blocked !== null || waiting}
          onClick={() => void signIn()}
        >
          {waiting ? 'Waiting…' : 'Sign in with Google'}
        </button>
      </div>
    </Dialog>
  );
}
