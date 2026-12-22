import { useEffect, useState } from 'react';
import { ipc, onEffortDetected } from '@/lib/ipc';
import { effortSummaryText } from '@/lib/effort';
import { priceHint } from '@/lib/models';
import type { ProviderAccountView, ProviderView, Setup } from '@/lib/types';
import { CopyIcon } from '@/components/icons/CopyIcon';
import { PencilIcon } from '@/components/icons/PencilIcon';
import { StarIcon } from '@/components/icons/StarIcon';
import { TrashIcon } from '@/components/icons/TrashIcon';
import { confirmDialog } from '@/components/shared/ConfirmDialog';
import { Banner } from '@/components/shared/Banner';
import { useRouteStore } from '@/stores/routeStore';
import { SetupForm } from './setups/SetupForm';
import {
  blankSetup,
  checkedModels,
  droppedAt,
  duplicateOf,
  moved,
  setupTitle,
} from './setups/setupUtils';

/** Settings → Models (internally "setups"): what chats run on. Each is a
    checked model with a name, a thinking level, a context length and a system
    prompt; the chat's model menu lists them in this order. */
export function Setups({ highlight }: { highlight: string | null }) {
  const goto = useRouteStore((s) => s.goto);
  const [cards, setCards] = useState<ProviderView[]>([]);
  const [accounts, setAccounts] = useState<ProviderAccountView[]>([]);
  const [editing, setEditing] = useState<Setup | null>(null);
  const [makeDefault, setMakeDefault] = useState(false);
  const [saving, setSaving] = useState(false);
  const [formError, setFormError] = useState('');
  const [settingDefault, setSettingDefault] = useState(false);
  const [needsDefault, setNeedsDefault] = useState(false);
  const [error, setError] = useState('');
  const [notice, setNotice] = useState('');
  const [redetecting, setRedetecting] = useState(false);
  // Drag to reorder: the row being dragged and the gap it would drop into.
  const [drag, setDrag] = useState<{ from: number; gap: number } | null>(null);

  const refresh = () =>
    Promise.all([ipc.listProviders(), ipc.listProviderAccounts(), ipc.getConfig()])
      .then(([c, a, cfg]) => {
        setCards(c);
        setAccounts(a);
        setNeedsDefault(cfg.needs_default_provider);
      })
      .catch((e) => setError(String(e)));
  useEffect(() => void refresh(), []);
  useEffect(() => {
    const unlisten = onEffortDetected(() => void refresh());
    return () => void unlisten.then((u) => u());
  }, []);

  const hasModels = checkedModels(accounts).length > 0;
  const active = cards.find((c) => c.active) ?? null;
  const usable = cards.filter((c) => !c.disabled_reason);

  const save = async () => {
    if (!editing) return;
    setSaving(true);
    setFormError('');
    try {
      const saved = await ipc.upsertSetup(editing);
      if (makeDefault && !editing.id) {
        await ipc.setDefaultProvider(saved.id);
      }
      setEditing(null);
      setMakeDefault(false);
      await refresh();
    } catch (e) {
      setFormError(String(e));
    } finally {
      setSaving(false);
    }
  };

  const onDefault = async (id: string) => {
    if (!id) return;
    setSettingDefault(true);
    setError('');
    try {
      await ipc.setDefaultProvider(id);
      await refresh();
    } catch (e) {
      setError(String(e));
    } finally {
      setSettingDefault(false);
    }
  };

  const onDelete = async (c: ProviderView) => {
    const ok = await confirmDialog({
      title: `Delete "${c.name}"?`,
      message: 'Chats that use it stay readable, but continue only after you choose another model.',
      confirmLabel: 'Delete',
      danger: true,
    });
    if (!ok) return;
    try {
      const next = await ipc.deleteSetup(c.id);
      await refresh();
      if (c.active) {
        const now = await ipc.listProviders();
        const def = now.find((x) => x.id === next);
        setNotice(
          def
            ? `${def.name} is now the default model for new chats.`
            : 'There is no default model now. Add one to start new chats.'
        );
      }
    } catch (e) {
      setError(String(e));
    }
  };

  const reorder = async (order: ProviderView[]) => {
    if (order === cards) return;
    setCards(order);
    try {
      await ipc.reorderSetups(order.map((c) => c.id));
    } catch (e) {
      setError(String(e));
    }
    await refresh();
  };

  /** The gap under the pointer: before or after the row it is over. */
  const gapAt = (x: number, y: number): number | null => {
    const row = document.elementFromPoint(x, y)?.closest<HTMLElement>('[data-setup-index]');
    if (!row) return null;
    const index = Number(row.dataset.setupIndex);
    const rect = row.getBoundingClientRect();
    return y < rect.top + rect.height / 2 ? index : index + 1;
  };

  const redetectAll = async () => {
    setRedetecting(true);
    try {
      await ipc.redetectEffortAll();
    } catch (e) {
      setError(String(e));
    } finally {
      setRedetecting(false);
      await refresh();
    }
  };

  const now = Math.floor(Date.now() / 1000);

  return (
    <section className="settings-section">
      <div className="row" style={{ justifyContent: 'space-between' }}>
        <h1>Models</h1>
        <div className="row">
          {hasModels ? (
            <button
              className="primary"
              onClick={() => {
                setEditing(
                  blankSetup(
                    accounts,
                    cards.map((c) => c.setup)
                  )
                );
                setMakeDefault(false);
                setFormError('');
              }}
            >
              Add model
            </button>
          ) : (
            <button className="primary" onClick={() => goto('settings', { section: 'providers' })}>
              Add a provider
            </button>
          )}
        </div>
      </div>
      <p className="muted">
        The models shown in your chat menu: customize a model&apos;s name, thinking level, context
        size, or system prompt, or duplicate one for a separate persona. Drag ⠿ to reorder.
      </p>
      {error && <div className="chat-error">{error}</div>}
      {notice && (
        <Banner
          tone="ok"
          actions={
            <button className="link" onClick={() => setNotice('')}>
              Dismiss
            </button>
          }
        >
          {notice}
        </Banner>
      )}
      {needsDefault && (
        <Banner tone="warn">
          Your default ran on this device, which Kitty no longer supports. Choose another default
          model below.
        </Banner>
      )}

      {usable.length > 0 && (
        <label className="field default-model-field">
          <span>Default model for new chats</span>
          <select
            value={active?.id ?? ''}
            disabled={settingDefault}
            onChange={(e) => void onDefault(e.target.value)}
            title={active ? setupTitle(active) : undefined}
          >
            {!active && (
              <option value="" disabled>
                Choose a model
              </option>
            )}
            {usable.map((c) => (
              <option key={c.id} value={c.id} title={setupTitle(c)}>
                {c.name}
              </option>
            ))}
          </select>
          <small className="muted">
            {settingDefault ? 'Checking the model…' : 'Chats already open keep their own model.'}
          </small>
        </label>
      )}

      <div className="provider-list">
        {cards.length === 0 && (
          <p className="muted">
            {hasModels ? (
              'No models in your chat menu yet. Click Add model above to add one.'
            ) : (
              <>
                No models yet.{' '}
                <button className="link" onClick={() => goto('settings', { section: 'providers' })}>
                  Connect a provider first →
                </button>
              </>
            )}
          </p>
        )}
        {cards.map((c, i) => {
          const price = priceHint(c.info);
          const level = c.setup.effort;
          const dropClass =
            drag && drag.from !== i && drag.gap === i
              ? ' drop-before'
              : drag && drag.from !== i && drag.gap === i + 1 && i === cards.length - 1
                ? ' drop-after'
                : '';
          return (
            <div
              key={c.id}
              data-setup-index={i}
              className={`provider-row setup-row${highlight === c.id ? ' highlight' : ''}${
                drag?.from === i ? ' dragging' : ''
              }${dropClass}`}
            >
              <span
                className="drag-handle muted"
                role="button"
                tabIndex={0}
                title="Drag to reorder (or use the arrow keys)"
                aria-label={`Reorder ${c.name}`}
                onPointerDown={(e) => {
                  e.preventDefault();
                  e.currentTarget.setPointerCapture(e.pointerId);
                  setDrag({ from: i, gap: i });
                }}
                onPointerMove={(e) => {
                  if (!drag) return;
                  const gap = gapAt(e.clientX, e.clientY);
                  if (gap !== null && gap !== drag.gap) setDrag({ ...drag, gap });
                }}
                onPointerUp={() => {
                  if (!drag) return;
                  const order = droppedAt(cards, drag.from, drag.gap);
                  setDrag(null);
                  void reorder(order);
                }}
                onPointerCancel={() => setDrag(null)}
                onKeyDown={(e) => {
                  const delta = e.key === 'ArrowUp' ? -1 : e.key === 'ArrowDown' ? 1 : 0;
                  if (!delta) return;
                  e.preventDefault();
                  void reorder(moved(cards, i, delta));
                }}
              >
                ⠿
              </span>
              <div className="provider-row-info">
                <div className="provider-name">
                  <span className="provider-name-text">{c.name}</span>
                  {c.active && <span className="status-badge">Default</span>}
                </div>
                <div className="muted provider-url-line" title={price ?? undefined}>
                  {setupTitle(c)}
                  {c.info.price_tier && ` · ${c.info.price_tier}`}
                </div>
                <div className="muted provider-url-line">
                  {[
                    level ? `Thinking: ${level}` : null,
                    c.setup.context_length
                      ? `Context: ${c.setup.context_length.toLocaleString()} tokens`
                      : c.info.context_length || c.disabled_reason
                        ? null
                        : 'Context length unknown: treated as 64,000 tokens. Set it with Edit',
                    c.setup.system_prompt ? 'Own system prompt' : null,
                  ]
                    .filter(Boolean)
                    .join(' · ') || effortSummaryText(c.effort, now)}
                </div>
                {c.disabled_reason === 'model_unavailable' && (
                  <div className="chat-error">
                    Its model is no longer checked under Providers. Edit this model to choose
                    another.
                  </div>
                )}
                {c.disabled_reason === 'unsupported' && (
                  <div className="muted">Its provider type is no longer supported.</div>
                )}
              </div>
              <div className="row provider-row-actions">
                {!c.active && !c.disabled_reason && (
                  <button
                    type="button"
                    className="icon-button"
                    disabled={settingDefault}
                    onClick={() => void onDefault(c.id)}
                    title={`Make ${c.name} the default for new chats`}
                    aria-label={`Set ${c.name} as default`}
                  >
                    <StarIcon filled={false} />
                  </button>
                )}
                {cards.length > 1 && (
                  <>
                    <button
                      type="button"
                      className="icon-button setup-move-btn"
                      disabled={i === 0}
                      onClick={() => void reorder(moved(cards, i, -1))}
                      title={`Move ${c.name} up`}
                      aria-label={`Move ${c.name} up`}
                    >
                      ↑
                    </button>
                    <button
                      type="button"
                      className="icon-button setup-move-btn"
                      disabled={i === cards.length - 1}
                      onClick={() => void reorder(moved(cards, i, 1))}
                      title={`Move ${c.name} down`}
                      aria-label={`Move ${c.name} down`}
                    >
                      ↓
                    </button>
                  </>
                )}
                <button
                  className="icon-button"
                  onClick={() => {
                    setEditing({ ...c.setup });
                    setMakeDefault(false);
                    setFormError('');
                  }}
                  title="Edit"
                  aria-label={`Edit ${c.name}`}
                >
                  <PencilIcon />
                </button>
                <button
                  className="icon-button"
                  onClick={() => {
                    setEditing(duplicateOf(c.setup));
                    setMakeDefault(false);
                    setFormError('');
                  }}
                  title="Duplicate"
                  aria-label={`Duplicate ${c.name}`}
                >
                  <CopyIcon />
                </button>
                <button
                  className="icon-button"
                  onClick={() => void onDelete(c)}
                  title="Delete"
                  aria-label={`Delete ${c.name}`}
                >
                  <TrashIcon />
                </button>
              </div>
            </div>
          );
        })}
      </div>

      {cards.length > 0 && (
        <div className="row" style={{ marginTop: 4 }}>
          <button
            type="button"
            className="link"
            onClick={() => void redetectAll()}
            disabled={redetecting}
            title="Check again which thinking levels each model offers"
          >
            {redetecting ? 'Re-detecting thinking levels…' : 'Re-detect thinking levels'}
          </button>
        </div>
      )}

      {editing && (
        <SetupForm
          setup={editing}
          accounts={accounts}
          makeDefault={makeDefault}
          onMakeDefault={setMakeDefault}
          saveError={formError}
          onChange={setEditing}
          onCancel={() => {
            setEditing(null);
            setFormError('');
          }}
          onSave={() => void save()}
          saving={saving}
        />
      )}
    </section>
  );
}
