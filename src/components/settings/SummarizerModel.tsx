import { useEffect, useMemo, useState } from 'react';
import { ipc } from '@/lib/ipc';
import { isAndroid } from '@/lib/platform';
import type { ProviderAccountView, SummarizerModelSetting } from '@/lib/types';
import { ModelPicker, splitCheckedGroups } from '@/components/shared/ModelPicker';
import { confirmDialog } from '@/components/shared/ConfirmDialog';

type Kind = SummarizerModelSetting['kind'];
type Status = Awaited<ReturnType<typeof ipc.getSummarizerStatus>>;

/** Whether two choices are the same (for the Save button). Exported for testing. */
export function sameSummarizerModel(a: SummarizerModelSetting, b: SummarizerModelSetting): boolean {
  if (a.kind !== b.kind) return false;
  if (a.kind === 'provider' && b.kind === 'provider') {
    return a.provider_id === b.provider_id && a.model === b.model;
  }
  return true;
}

/** The previous local summarizer, removable once LFM3 is in use. */
const LEGACY_FILE = 'gemma-4-E2B-it.litertlm';

/** Settings → Helper Models → Summarizing: which model folds long chats and
    writes chat titles. Mirrors `config::providers::summarizer`. On Android,
    where no local model runs, the choice is the chat's own model or one a
    provider lists. */
export function SummarizerModel() {
  const [saved, setSaved] = useState<SummarizerModelSetting>({ kind: 'local' });
  const [draft, setDraft] = useState<SummarizerModelSetting>({ kind: 'local' });
  const [accounts, setAccounts] = useState<ProviderAccountView[]>([]);
  const [status, setStatus] = useState<Status | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState('');
  const android = isAndroid();

  const refreshStatus = () =>
    void ipc
      .getSummarizerStatus()
      .then(setStatus)
      .catch(() => setStatus(null));

  useEffect(() => {
    void ipc
      .getSummarizerModel()
      .then((c) => {
        setSaved(c);
        setDraft(c);
      })
      .catch((e) => setError(String(e)));
    void ipc
      .listProviderAccounts()
      .then(setAccounts)
      .catch(() => {});
    refreshStatus();
  }, []);

  const setKind = (kind: Kind) => {
    if (kind === 'provider') setDraft({ kind, provider_id: '', model: '' });
    else setDraft({ kind });
  };

  const save = async () => {
    setBusy(true);
    try {
      const next = await ipc.setSummarizerModel(draft);
      setSaved(next);
      setDraft(next);
      setError('');
      refreshStatus();
    } catch (e) {
      setError(String(e));
    } finally {
      setBusy(false);
    }
  };

  const removeLegacy = async () => {
    const ok = await confirmDialog({
      title: 'Remove Gemma 4 E2B?',
      message:
        'LFM3 now summarizes your chats, so the previous model is no longer used. Removing it frees about 2.6 GB. It can be downloaded again, but it is no longer offered.',
      confirmLabel: 'Remove',
      danger: true,
    });
    if (!ok) return;
    try {
      await ipc.deleteLocalModel(LEGACY_FILE);
      refreshStatus();
    } catch (e) {
      setError(String(e));
    }
  };

  const account =
    draft.kind === 'provider' ? accounts.find((a) => a.id === draft.provider_id) : undefined;
  // One list per account, not per render: a fresh array would re-run the
  // picker's filtering on every keystroke elsewhere in this panel.
  const pickerGroups = useMemo(
    () => (account ? splitCheckedGroups(account.model_infos) : []),
    [account]
  );
  const incomplete = draft.kind === 'provider' && (!draft.provider_id || !draft.model);
  const dirty = !sameSummarizerModel(draft, saved);
  // On Android "local" and "chat" are the same thing: there is no local model.
  const chatChecked = draft.kind === 'chat' || (android && draft.kind === 'local');
  const usingLegacy = status?.local_file?.toLowerCase() === LEGACY_FILE.toLowerCase();

  return (
    <>
      <div className="settings-subhead">
        <h2>Summarizing</h2>
        <p className="muted">
          What folds a long chat&apos;s older messages into a summary, and writes chat titles. If
          the choice fails, the next one in line takes over rather than stopping.
        </p>
      </div>
      {error && <div className="chat-error">{error}</div>}
      <div className="mem-setting-list">
        {!android && (
          <label className="check">
            <input
              type="radio"
              name="summarizer-model"
              checked={draft.kind === 'local'}
              disabled={busy}
              onChange={() => setKind('local')}
            />
            <span>This computer (private, no API cost), else the chat&apos;s own model</span>
          </label>
        )}
        <label className="check">
          <input
            type="radio"
            name="summarizer-model"
            checked={chatChecked}
            disabled={busy}
            onChange={() => setKind(android ? 'local' : 'chat')}
          />
          <span>
            The chat&apos;s own model
            {!android && <> (keeps this computer&apos;s CPU and GPU free)</>}
          </span>
        </label>
        <label className="check">
          <input
            type="radio"
            name="summarizer-model"
            checked={draft.kind === 'provider'}
            disabled={busy}
            onChange={() => setKind('provider')}
          />
          <span>A specific model</span>
        </label>
        {draft.kind === 'provider' && (
          <>
            <div className="mem-suboptions row">
              <select
                value={draft.provider_id}
                disabled={busy}
                onChange={(e) =>
                  setDraft({ kind: 'provider', provider_id: e.target.value, model: '' })
                }
              >
                <option value="">Provider…</option>
                {accounts.map((a) => (
                  <option key={a.id} value={a.id}>
                    {a.name}
                  </option>
                ))}
              </select>
              <div style={{ flex: 1, minWidth: 200 }}>
                <ModelPicker
                  groups={pickerGroups}
                  value={draft.model}
                  optionKey={(m) => m.model}
                  selected={account?.model_infos.find((m) => m.model === draft.model) ?? null}
                  unavailableLabel={
                    draft.model &&
                    account &&
                    !account.model_infos.some((m) => m.model === draft.model)
                      ? draft.model
                      : null
                  }
                  placeholder="Model…"
                  disabled={busy || !account}
                  ariaLabel="Summarizer model"
                  onSelect={(model) =>
                    setDraft({
                      kind: 'provider',
                      provider_id: draft.provider_id,
                      model,
                    })
                  }
                />
              </div>
            </div>
            <p className="muted" style={{ margin: 0 }}>
              Every chat&apos;s older messages are sent to this provider to be summarized, whichever
              provider the chat itself uses.
            </p>
          </>
        )}
      </div>
      {dirty && (
        <div className="row">
          <button className="primary" disabled={busy || incomplete} onClick={() => void save()}>
            Save
          </button>
        </div>
      )}
      {!android && status && saved.kind === 'local' && !status.model_installed && (
        <p className="muted" style={{ margin: 0 }}>
          LFM3 isn&apos;t downloaded yet, so the chat&apos;s own model summarizes until it is.
          Download it under Models above.
        </p>
      )}
      {!android && status && usingLegacy && (
        <p className="muted" style={{ margin: 0 }}>
          Using Gemma 4 E2B until LFM3 is downloaded. LFM3 is smaller (1.8 GB) and summarizes
          reliably; download it under Models above.
        </p>
      )}
      {!android && status?.legacy_removable && (
        <p className="muted" style={{ margin: 0 }}>
          Gemma 4 E2B is still on disk but no longer used.{' '}
          <button className="link" onClick={() => void removeLegacy()}>
            Remove it (2.6 GB)
          </button>
        </p>
      )}
    </>
  );
}
