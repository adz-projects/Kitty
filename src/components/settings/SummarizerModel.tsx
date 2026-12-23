import { useEffect, useMemo, useState } from 'react';
import { ipc } from '@/lib/ipc';
import { isAndroid } from '@/lib/platform';
import type { ProviderAccountView, SummarizerModelSetting, SummarizerRun } from '@/lib/types';
import { ModelPicker, splitCheckedGroups } from '@/components/shared/ModelPicker';
import { confirmDialog } from '@/components/shared/ConfirmDialog';
import { humanBytes } from '@/lib/bytes';

type Kind = SummarizerModelSetting['kind'];
type Status = Awaited<ReturnType<typeof ipc.getSummarizerStatus>>;
type Removable = Status['removable'][number];

/** Whether two choices are the same (for the Save button). Exported for testing. */
export function sameSummarizerModel(a: SummarizerModelSetting, b: SummarizerModelSetting): boolean {
  if (a.kind !== b.kind) return false;
  if (a.kind === 'provider' && b.kind === 'provider') {
    return a.provider_id === b.provider_id && a.model === b.model;
  }
  return true;
}

/** What the local summarizer last ran on, in words. Exported for testing. */
export function summarizerRunText(run: SummarizerRun): string {
  if (run.device) {
    return run.mode === 'gpu_dflash2'
      ? `Last ran on the graphics card (${run.device}), at full speed.`
      : `Last ran on the graphics card (${run.device}).`;
  }
  return run.gpu_found
    ? 'Last ran on the processor: the graphics card had too little memory free, or did not work with it. It is tried again.'
    : 'Last ran on the processor: no graphics card it can use was found.';
}

/** Settings → Helper Models → Summarizing: which model folds long chats and
    writes chat titles. Mirrors `config::providers::summarizer`. On Android,
    where no local model runs, the choice is the chat's own model or one a
    provider lists. */
export function SummarizerModel() {
  const [saved, setSaved] = useState<SummarizerModelSetting>({ kind: 'local' });
  const [draft, setDraft] = useState<SummarizerModelSetting>({ kind: 'local' });
  const [accounts, setAccounts] = useState<ProviderAccountView[]>([]);
  const [status, setStatus] = useState<Status | null>(null);
  const [run, setRun] = useState<SummarizerRun | null>(null);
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
    if (!isAndroid()) {
      void ipc
        .getSummarizerRun()
        .then(setRun)
        .catch(() => {});
    }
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

  const removeLegacy = async (m: Removable) => {
    const ok = await confirmDialog({
      title: `Remove ${m.label.replace(/^The /, 'the ')}?`,
      message: `A newer model now summarizes your chats, so this one is no longer used. Removing it frees ${humanBytes(m.size_bytes)}. It is no longer offered for download.`,
      confirmLabel: 'Remove',
      danger: true,
    });
    if (!ok) return;
    try {
      await ipc.deleteLocalModel(m.file);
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
      {!android && status?.using_legacy && (
        <p className="muted" style={{ margin: 0 }}>
          {status.using_legacy} is in use until the new LFM3 is downloaded. The new one is smaller
          (1.3 GB) and several times faster; download it under Models above.
        </p>
      )}
      {!android && saved.kind === 'local' && status?.model_installed && run && (
        <p className="muted" style={{ margin: 0 }}>
          {summarizerRunText(run)}
        </p>
      )}
      {!android &&
        status?.removable.map((m) => (
          <p key={m.file} className="muted" style={{ margin: 0 }}>
            {m.label} is still on disk but no longer used.{' '}
            <button className="link" onClick={() => void removeLegacy(m)}>
              Remove it ({humanBytes(m.size_bytes)})
            </button>
          </p>
        ))}
    </>
  );
}
