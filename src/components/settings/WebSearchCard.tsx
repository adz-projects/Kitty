import { useEffect, useState, type ReactNode } from 'react';
import { ipc } from '@/lib/ipc';
import { SecretInput } from '@/components/shared/SecretInput';

/** One service's box: what it is for, where to get the key, the box itself,
    and Remove once something is saved. */
function ServiceRow({
  id,
  label,
  why,
  link,
  busy,
  canSave,
  saved,
  error,
  onSave,
  onRemove,
  children,
}: {
  id: string;
  label: string;
  why: string;
  link?: { text: string; url: string };
  busy: boolean;
  canSave: boolean;
  saved: boolean;
  error: string;
  onSave: () => void;
  onRemove: () => void;
  children: ReactNode;
}) {
  return (
    <form
      className="web-service"
      onSubmit={(e) => {
        e.preventDefault();
        if (canSave && !busy) onSave();
      }}
    >
      <div className="field-label-row">
        <label htmlFor={id}>{label}</label>
        {link && (
          <a
            href={link.url}
            className="field-help-link"
            onClick={(e) => {
              e.preventDefault();
              void ipc.openUrl(link.url).catch(() => {});
            }}
          >
            {link.text} ↗
          </a>
        )}
      </div>
      <span className="muted ext-card-desc">{why}</span>
      <div className="web-service-entry">
        {children}
        <button type="submit" className="primary" disabled={busy || !canSave}>
          {busy ? 'Saving…' : 'Save'}
        </button>
        {saved && (
          <button type="button" disabled={busy} onClick={onRemove}>
            Remove
          </button>
        )}
      </div>
      {error && (
        <div className="chat-error" role="alert">
          {error}
        </div>
      )}
    </form>
  );
}

/** A search service's key. It is never read back, only whether there is one.
    "On" needs both the setting and a stored key: they live in different
    stores and can drift apart, and entering a key again sets both. */
function KeyRow({
  id,
  label,
  why,
  link,
  placeholder,
  getStatus,
  saveKey,
  remove,
}: {
  id: string;
  label: string;
  why: string;
  link: { text: string; url: string };
  placeholder: string;
  getStatus: () => Promise<{ enabled: boolean; configured: boolean }>;
  saveKey: (key: string) => Promise<void>;
  remove: () => Promise<void>;
}) {
  const [saved, setSaved] = useState(false);
  const [key, setKey] = useState('');
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState('');

  const load = () =>
    getStatus()
      .then((s) => setSaved(s.enabled && s.configured))
      .catch((e) => setError(String(e)));
  // eslint-disable-next-line react-hooks/exhaustive-deps
  useEffect(() => void load(), []);

  const run = async (change: () => Promise<void>) => {
    setBusy(true);
    setError('');
    try {
      await change();
      setKey('');
    } catch (e) {
      setError(String(e));
    }
    await load();
    setBusy(false);
  };

  return (
    <ServiceRow
      id={id}
      label={label}
      why={why}
      link={link}
      busy={busy}
      canSave={!!key.trim()}
      saved={saved}
      error={error}
      onSave={() => void run(() => saveKey(key.trim()))}
      onRemove={() => void run(remove)}
    >
      <SecretInput
        id={id}
        value={key}
        disabled={busy}
        placeholder={saved ? 'Key saved. Paste another to replace it.' : placeholder}
        onChange={setKey}
      />
    </ServiceRow>
  );
}

/** The contact sent to Wikipedia with each search. Optional, and empty by
    default: it is the user's to give. */
function WikipediaRow() {
  const [saved, setSaved] = useState('');
  const [draft, setDraft] = useState('');
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState('');

  useEffect(() => {
    void ipc
      .getWebContact()
      .then((c) => {
        setSaved(c);
        setDraft(c);
      })
      .catch((e) => setError(String(e)));
  }, []);

  const save = async (value: string) => {
    setBusy(true);
    setError('');
    try {
      const stored = await ipc.setWebContact(value);
      setSaved(stored);
      setDraft(stored);
    } catch (e) {
      setError(String(e));
    } finally {
      setBusy(false);
    }
  };

  return (
    <ServiceRow
      id="web-wikipedia-contact"
      label="Contact for Wikipedia"
      why="Allows 200 searches a minute instead of 10. Wikipedia sees it with each search."
      busy={busy}
      canSave={draft.trim() !== saved}
      saved={!!saved}
      error={error}
      onSave={() => void save(draft)}
      onRemove={() => void save('')}
    >
      <input
        id="web-wikipedia-contact"
        type="text"
        value={draft}
        disabled={busy}
        spellCheck={false}
        autoComplete="off"
        placeholder="Email or web address"
        onChange={(e) => setDraft(e.target.value)}
      />
    </ServiceRow>
  );
}

/** Web search and reading (the bundled `kitty-web` server), with the services
    it can use. None is needed: without a key it searches Firecrawl's free
    allowance and Wikipedia. */
export function WebSearchCard({
  health,
  onChange,
}: {
  /** The server's connection state, when it has something to say. */
  health: ReactNode;
  onChange: () => void;
}) {
  const [enabled, setEnabled] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState('');

  useEffect(() => {
    void ipc
      .getKittyWebEnabled()
      .then(setEnabled)
      .catch((e) => setError(String(e)));
  }, []);

  const toggle = async (next: boolean) => {
    setBusy(true);
    setError('');
    try {
      await ipc.setKittyWebEnabled(next);
      setEnabled(next);
    } catch (e) {
      // Saved, but the engine may not have taken it: show what is saved.
      setError(String(e));
      setEnabled(await ipc.getKittyWebEnabled().catch(() => next));
    } finally {
      setBusy(false);
      onChange();
    }
  };

  return (
    <div className="ext-card">
      <label className="ext-card-head">
        <span className="ext-card-name">Search the Web</span>
        <input
          type="checkbox"
          checked={enabled}
          disabled={busy}
          onChange={(ev) => void toggle(ev.target.checked)}
        />
      </label>
      <span className="muted ext-card-desc">
        Lets the agent search the web and read pages. Everything below is optional.
      </span>
      {health}
      {error && <div className="chat-error">{error}</div>}
      {enabled && (
        <>
          <KeyRow
            id="web-brave-key"
            label="Brave key"
            why="Adds Brave’s results and uses them first."
            link={{ text: 'Get a key', url: 'https://api-dashboard.search.brave.com/app/keys' }}
            placeholder="Brave Search API key"
            getStatus={ipc.getBraveMcpSearchStatus}
            saveKey={ipc.setBraveMcpSearchApiKey}
            remove={() => ipc.setBraveMcpSearchEnabled(false)}
          />
          <KeyRow
            id="web-firecrawl-key"
            label="Firecrawl key"
            why="More than 5 results a search, and no daily limit. The key is free."
            link={{ text: 'Get a key', url: 'https://www.firecrawl.dev/app/api-keys' }}
            placeholder="fc-…"
            getStatus={ipc.getFirecrawlSearchStatus}
            saveKey={ipc.setFirecrawlSearchApiKey}
            remove={() => ipc.setFirecrawlSearchEnabled(false)}
          />
          <WikipediaRow />
        </>
      )}
    </div>
  );
}
