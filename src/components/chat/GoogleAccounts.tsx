import { useEffect, useState } from 'react';
import { ipc, onConfigChanged } from '@/lib/ipc';
import { chatAccountsChoice, googleSummary, type GoogleChatAccount } from '@/lib/google';
import { Dialog } from '@/components/shared/Dialog';
import { useChatStore } from '@/stores/chatStore';
import { useGoogleChatStore } from '@/stores/googleChatStore';

const NONE: GoogleChatAccount[] = [];

/** The open chat's accounts: none while it has no id, or they are not known. */
const useChatAccounts = () => {
  const sessionId = useChatStore((s) => s.sessionId);
  return useGoogleChatStore((s) => (sessionId && s.bySession[sessionId]) || NONE);
};

/** Keep the open chat's accounts current: read when the chat or its provider
    changes, and when a provider or Google itself is set up differently. */
export function useGoogleChatSync() {
  const sessionId = useChatStore((s) => s.sessionId);
  const providerId = useChatStore((s) => s.sessionProviderId);
  const refresh = useGoogleChatStore((s) => s.refresh);
  useEffect(() => {
    if (!sessionId) return;
    void refresh(sessionId);
    const config = onConfigChanged(() => void refresh(sessionId));
    return () => void config.then((off) => off());
  }, [sessionId, providerId, refresh]);
}

/** Says, beside the model's name, that a chat is kept from some accounts. */
export function GoogleAccountsBadge() {
  const accounts = useChatAccounts();
  if (accounts.every((a) => a.on)) return null;
  return (
    <span
      className="status-badge"
      title="This chat uses only some of your Google accounts. Change it in the ⋯ menu."
    >
      Google: {googleSummary(accounts)}
    </span>
  );
}

/** The ⋯ menu's line for the Google accounts this chat may use. Shown only
    when its provider may use one. */
export function GoogleAccountsItem({
  onOpen,
}: {
  onOpen: (accounts: GoogleChatAccount[]) => void;
}) {
  const accounts = useChatAccounts();
  if (accounts.length === 0) return null;
  return (
    <button
      className="status-badge"
      role="menuitem"
      onClick={() => onOpen(accounts)}
      title="Choose which of your Google accounts this chat may use"
    >
      Google: {googleSummary(accounts)}…
    </button>
  );
}

/** Keep one chat to some of the accounts its provider may use. */
export function GoogleAccountsDialog({
  sessionId,
  accounts,
  onClose,
}: {
  sessionId: string;
  accounts: GoogleChatAccount[];
  onClose: () => void;
}) {
  const [chosen, setChosen] = useState(accounts);
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState('');
  const save = async () => {
    setSaving(true);
    setError('');
    try {
      await ipc.setGoogleChatAccounts(sessionId, chatAccountsChoice(chosen));
      await useGoogleChatStore.getState().refresh(sessionId);
      onClose();
    } catch (e) {
      setError(`Could not change this chat: ${String(e)}`);
      setSaving(false);
    }
  };
  return (
    <Dialog title="Google in this chat" onClose={onClose}>
      <p className="muted">
        This chat can use only the accounts ticked here, from its next message on. What it has
        already read stays in it.
      </p>
      <div className="google-services" role="group" aria-label="Accounts">
        {chosen.map((a) => (
          <label key={a.id} className="check">
            <input
              type="checkbox"
              checked={a.on}
              disabled={saving}
              onChange={(e) => {
                const on = e.target.checked;
                setChosen((all) => all.map((x) => (x.id === a.id ? { ...x, on } : x)));
              }}
            />
            <span>
              {a.name} <span className="muted">{a.email}</span>
            </span>
          </label>
        ))}
      </div>
      {error && <p className="error">{error}</p>}
      <div className="modal-actions">
        <button onClick={onClose} disabled={saving}>
          Cancel
        </button>
        <button className="primary" onClick={() => void save()} disabled={saving}>
          {saving ? 'Saving…' : 'Save'}
        </button>
      </div>
    </Dialog>
  );
}
