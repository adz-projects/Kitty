import { useEffect, useState } from 'react';
import { ipc, onModelProgress } from '@/lib/ipc';
import { CURATED_MODELS, type CuratedModel } from '@/lib/curated_models';
import type { DownloadProgress } from '@/lib/types';

/** Fixed per role, so the progress subscription is registered before the
    download starts rather than racing it. */
export const downloadIdFor = (role: CuratedModel['role']) => `wizard-${role}-model`;

/** One curated LiteRT model: its name, size, a Download button, and progress.
 *
 * A card rather than a step, so `SupportModelsStep` can host both the memory
 * model and the desktop summarizer together in one step. */
export function ModelDownloadCard({
  role,
  onInstalledChange,
  onBusyChange,
}: {
  role: CuratedModel['role'];
  /** Lets the hosting step gate "Continue" on what is actually on disk. */
  onInstalledChange?: (installed: boolean) => void;
  /** Lets the hosting step offer "Continue in background" while downloading. */
  onBusyChange?: (busy: boolean) => void;
}) {
  const model = CURATED_MODELS.find((m) => m.role === role);
  const [progress, setProgress] = useState<DownloadProgress | null>(null);
  const [installed, setInstalled] = useState(false);
  const [error, setError] = useState('');
  const [busy, setBusy] = useState(false);
  // A HuggingFace token for a gated repo, held only in memory for this render.
  // Never persisted, never sent anywhere but the one download request.
  const [token, setToken] = useState('');

  const setBusySynced = (next: boolean) => {
    setBusy(next);
    onBusyChange?.(next);
  };

  useEffect(() => {
    const refresh = () => {
      if (!model) return;
      void ipc
        .listLocalModels()
        .then((ms) => {
          const have = ms.some((m) => m.file.toLowerCase() === model.file.toLowerCase());
          setInstalled(have);
          onInstalledChange?.(have);
        })
        .catch(() => {});
    };
    refresh();
    // A progress event is newer than the snapshot below: once one has
    // arrived, a late snapshot must not mark a finished download busy again.
    let heard = false;
    // Pick up an in-flight download if the user navigated back and forth.
    void ipc
      .listDownloads()
      .then((list) => {
        if (heard) return;
        const running = list.find(
          (p) => !p.done && (p.download_id === downloadIdFor(role) || p.model === model?.file)
        );
        if (running) {
          setProgress(running);
          setBusySynced(true);
        }
      })
      .catch(() => {});
    const un = onModelProgress((p) => {
      if (p.download_id !== downloadIdFor(role) && p.model !== model?.file) return;
      heard = true;
      setProgress(p);
      if (p.done) {
        setBusySynced(false);
        if (p.error) setError(p.error);
        else refresh();
      } else {
        setBusySynced(true);
      }
    });
    return () => void un.then((fn) => fn());
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [role]);

  if (!model) {
    return <p className="error">No {role} model is configured — this is a bug, not a setting.</p>;
  }

  const start = async () => {
    setError('');
    setBusySynced(true);
    try {
      await ipc.downloadModel(
        model.repo,
        model.file,
        undefined,
        downloadIdFor(role),
        model.gated ? token.trim() || undefined : undefined
      );
      // Drop the token from memory the moment the request is on its way — it
      // isn't needed again, and the resume path re-prompts if it ever is.
      setToken('');
    } catch (e) {
      setError(String(e));
      setBusySynced(false);
    }
  };

  const pct =
    progress && progress.total ? Math.round((progress.received / progress.total) * 100) : null;

  return (
    <>
      <div className="model-row">
        <div>
          <div className="model-name">{model.label}</div>
          <div className="muted">
            {model.blurb} · {model.size_gb} GB
          </div>
        </div>
        {installed ? (
          <span className="muted">Downloaded</span>
        ) : (
          <button className="primary" disabled={busy} onClick={() => void start()}>
            {busy ? 'Downloading…' : 'Download'}
          </button>
        )}
      </div>

      {model.gated && !installed && (
        <div className="gated-token">
          <label className="muted" htmlFor={`hf-token-${role}`}>
            This model is under the Gemma license. Accept it on the model page, then paste a{' '}
            <a
              href={`https://huggingface.co/${model.repo}`}
              onClick={(e) => {
                e.preventDefault();
                void ipc.openUrl(`https://huggingface.co/${model.repo}`).catch(() => {});
              }}
            >
              HuggingFace access token
            </a>{' '}
            (read scope). It is used only for this download and never stored.
          </label>
          <input
            id={`hf-token-${role}`}
            type="password"
            autoComplete="off"
            placeholder="hf_…"
            value={token}
            disabled={busy}
            onChange={(e) => setToken(e.target.value)}
          />
        </div>
      )}

      {progress && !installed && (
        <div className="pull-row">
          <div className="pull-head">
            <span>{progress.model}</span>
            <span className="muted">{progress.error ?? (pct !== null ? `${pct}%` : '…')}</span>
          </div>
          <div className="progress">
            <div className="progress-bar" style={{ width: pct !== null ? `${pct}%` : '30%' }} />
          </div>
        </div>
      )}

      {error && <p className="error">{error}</p>}
    </>
  );
}
