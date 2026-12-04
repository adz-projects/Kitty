import { useEffect, useMemo, useRef, useState } from 'react';
import { modelLabel, modelTitle } from '@/lib/models';
import type { ModelInfo } from '@/lib/types';
import { useEscapeLayer } from '@/hooks/useEscapeLayer';

export interface ModelPickerGroup {
  id: string;
  label: string;
  models: ModelInfo[];
}

/** Filter grouped models by display name, raw model id, or group label. Pure. */
export function filterModelGroups(groups: ModelPickerGroup[], query: string): ModelPickerGroup[] {
  const q = query.trim().toLowerCase();
  if (!q) return groups;
  return groups
    .map((g) => {
      const groupMatch = g.label.toLowerCase().includes(q);
      const models = groupMatch
        ? g.models
        : g.models.filter(
            (m) =>
              m.name.toLowerCase().includes(q) ||
              m.model.toLowerCase().includes(q) ||
              m.provider_name.toLowerCase().includes(q)
          );
      return { ...g, models };
    })
    .filter((g) => g.models.length > 0);
}

/** Split one provider's model list into Checked first, then the remaining
    catalog models — so helper pickers (Summarizer, Learning, Debate) surface
    the user's checked models immediately while still allowing any model. Pure. */
export function splitCheckedGroups(models: ModelInfo[]): ModelPickerGroup[] {
  const checked = models.filter((m) => m.enabled);
  const others = models.filter((m) => !m.enabled);
  const groups: ModelPickerGroup[] = [];
  if (checked.length > 0) groups.push({ id: 'checked', label: 'Checked models', models: checked });
  if (others.length > 0) {
    groups.push({
      id: 'all',
      label: checked.length > 0 ? 'Other models' : 'Models',
      models: others,
    });
  }
  return groups;
}

/** Searchable, grouped model picker that expands inline (so it is never
    clipped by `.modal` overflow and stays IME-safe on Android). */
export function ModelPicker({
  groups,
  value,
  optionKey,
  selected,
  unavailableLabel,
  placeholder = 'Choose a model…',
  disabled = false,
  ariaLabel = 'Choose a model',
  onSelect,
}: {
  groups: ModelPickerGroup[];
  /** Current selection key, matching `optionKey(m)`. */
  value: string;
  optionKey: (m: ModelInfo) => string;
  /** Resolved ModelInfo for the current selection, when available. */
  selected: ModelInfo | null;
  /** Shown when a saved selection is no longer in `groups`. */
  unavailableLabel?: string | null;
  placeholder?: string;
  disabled?: boolean;
  ariaLabel?: string;
  onSelect: (key: string, model: ModelInfo) => void;
}) {
  const [open, setOpen] = useState(false);
  const [query, setQuery] = useState('');
  const rootRef = useRef<HTMLDivElement>(null);
  const searchRef = useRef<HTMLInputElement>(null);

  const filtered = useMemo(() => filterModelGroups(groups, query), [groups, query]);
  const totalCount = useMemo(() => groups.reduce((acc, g) => acc + g.models.length, 0), [groups]);

  // Escape closes the open list, not the dialog it sits in: the picker is
  // the topmost layer while open.
  useEscapeLayer(open, () => setOpen(false));

  useEffect(() => {
    if (!open) return;
    searchRef.current?.focus();
    const onPointerDown = (e: PointerEvent) => {
      if (rootRef.current && !rootRef.current.contains(e.target as Node)) {
        setOpen(false);
      }
    };
    document.addEventListener('pointerdown', onPointerDown);
    return () => document.removeEventListener('pointerdown', onPointerDown);
  }, [open]);

  const pick = (m: ModelInfo) => {
    onSelect(optionKey(m), m);
    setOpen(false);
    setQuery('');
  };

  const triggerText = selected
    ? modelLabel(selected)
    : unavailableLabel
      ? unavailableLabel
      : placeholder;

  return (
    <div ref={rootRef} className="model-picker">
      <button
        type="button"
        className={`model-picker-trigger${!selected && !unavailableLabel ? ' placeholder' : ''}${
          unavailableLabel ? ' unavailable' : ''
        }`}
        disabled={disabled}
        aria-expanded={open}
        aria-label={ariaLabel}
        title={selected ? modelTitle(selected) : undefined}
        onClick={() => {
          setOpen((o) => !o);
          setQuery('');
        }}
      >
        <span className="model-picker-trigger-text">
          <span>{triggerText}</span>
          {selected && groups.length > 1 && (
            <span className="muted model-picker-trigger-provider">{selected.provider_name}</span>
          )}
        </span>
        <span className="model-picker-caret" aria-hidden="true">
          {open ? '▴' : '▾'}
        </span>
      </button>

      {open && (
        <div className="model-picker-panel" role="listbox" aria-label={ariaLabel}>
          {totalCount > 5 && (
            <div className="model-picker-search">
              <input
                ref={searchRef}
                type="search"
                value={query}
                placeholder="Search models…"
                aria-label="Search models"
                onChange={(e) => setQuery(e.target.value)}
                onKeyDown={(e) => {
                  if (e.key === 'Enter') {
                    const first = filtered[0]?.models[0];
                    if (first) {
                      e.preventDefault();
                      pick(first);
                    }
                  }
                }}
              />
            </div>
          )}
          <div className="model-picker-list">
            {filtered.map((g) => (
              <div key={g.id} className="model-picker-group">
                {(groups.length > 1 || g.id === 'checked' || g.id === 'all') && (
                  <div className="model-picker-group-label">{g.label}</div>
                )}
                {g.models.map((m) => {
                  const key = optionKey(m);
                  const active = key === value;
                  return (
                    <button
                      key={key}
                      type="button"
                      role="option"
                      aria-selected={active}
                      className={`model-picker-option${active ? ' active' : ''}`}
                      title={modelTitle(m)}
                      onClick={() => pick(m)}
                    >
                      <span className="model-picker-option-main">
                        <span className="model-picker-option-name">{m.name}</span>
                        {m.name !== m.model && (
                          <span className="model-picker-option-id">{m.model}</span>
                        )}
                      </span>
                      <span className="model-picker-option-meta">
                        {m.vision && <span className="model-vision">vision</span>}
                        {m.price_tier && <span className="price-tier">{m.price_tier}</span>}
                      </span>
                    </button>
                  );
                })}
              </div>
            ))}
            {filtered.length === 0 && (
              <div className="model-picker-empty muted">No models match “{query.trim()}”.</div>
            )}
          </div>
        </div>
      )}
    </div>
  );
}
