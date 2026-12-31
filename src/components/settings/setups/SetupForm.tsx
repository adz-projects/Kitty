import { useEffect, useMemo, useState } from 'react';
import { FormScreen } from '@/components/shared/FormScreen';
import { ModelPicker } from '@/components/shared/ModelPicker';
import { ipc } from '@/lib/ipc';
import { strictCount } from '@/lib/access';
import type { ModelInfo, ProviderAccountView, Setup, ThinkingEffort } from '@/lib/types';
import { ctxLabel, detentsFor, nearestCtxIndex } from '../providers/providerUtils';
import {
  CapabilityRows,
  EngineOutdatedNote,
  ServerRows,
  useAccessOptions,
} from '../access/AccessRows';
import { checkedModels, hasCustomSetupOptions, modelKey, splitModelKey } from './setupUtils';

/** Add or edit a model preset (internally a setup): a checked model of a
    provider, with a name, a default thinking level, an optional context
    length, an optional system prompt and whether specialists may run on it. */
export function SetupForm({
  setup,
  accounts,
  makeDefault,
  onMakeDefault,
  saveError,
  onChange,
  onCancel,
  onSave,
  saving,
}: {
  setup: Setup;
  accounts: ProviderAccountView[];
  makeDefault?: boolean;
  onMakeDefault?: (on: boolean) => void;
  saveError?: string;
  onChange: (s: Setup) => void;
  onCancel: () => void;
  onSave: () => void;
  saving: boolean;
}) {
  const set = (patch: Partial<Setup>) => onChange({ ...setup, ...patch });
  const groups = useMemo(() => checkedModels(accounts), [accounts]);
  const pickerGroups = useMemo(
    () =>
      groups.map((g) => ({
        id: g.providerId,
        label: g.provider,
        models: g.models,
      })),
    [groups]
  );
  const info: ModelInfo | null = useMemo(
    () =>
      groups
        .flatMap((g) => g.models)
        .find((m) => m.provider_id === setup.provider_id && m.model === setup.model) ?? null,
    [groups, setup.provider_id, setup.model]
  );
  const provider = accounts.find((a) => a.id === setup.provider_id) ?? null;
  const unavailable = !!setup.model && !info;

  const [customizeOpen, setCustomizeOpen] = useState(() => hasCustomSetupOptions(setup));

  // The model's thinking levels, detected on demand.
  const [effort, setEffort] = useState<ThinkingEffort | null>(null);
  const [effortLoading, setEffortLoading] = useState(false);
  useEffect(() => {
    let live = true;
    setEffort(null);
    if (!setup.provider_id || !setup.model) return;
    setEffortLoading(true);
    void ipc
      .getModelEffort(setup.provider_id, setup.model)
      .then((e) => live && setEffort(e))
      .catch(() => live && setEffort(null))
      .finally(() => live && setEffortLoading(false));
    return () => {
      live = false;
    };
  }, [setup.provider_id, setup.model]);

  const pickModel = (key: string) => {
    const { providerId, model } = splitModelKey(key);
    const next = groups
      .flatMap((g) => g.models)
      .find((m) => m.provider_id === providerId && m.model === model);
    // A name the user has not changed follows the model.
    const followName = !setup.name.trim() || setup.name === info?.name;
    set({
      provider_id: providerId,
      model,
      name: followName ? (next?.name ?? model) : setup.name,
      // Another model has another ladder (and another window).
      effort: null,
      context_length: null,
      // And another provider other limits to be stricter than.
      access: providerId === setup.provider_id ? setup.access : null,
    });
  };

  const accessOptions = useAccessOptions();
  const [accessOpen, setAccessOpen] = useState(() => strictCount(setup.access) > 0);
  const stricterOn = strictCount(setup.access);
  const accessRows = accessOptions &&
    provider?.access && {
      options: accessOptions,
      value: setup.access ?? { levels: {}, servers: {} },
      limit: provider.access,
      onChange: (access: NonNullable<Setup['access']>) =>
        set({ access: strictCount(access) > 0 ? access : null }),
    };

  // The provider's own detected window first: the catalog's is a hosted maximum.
  const detected = provider?.context_lengths[setup.model] ?? info?.context_length ?? null;
  const detents = detentsFor(detected);
  const canSave = !!setup.provider_id && !!setup.model && !unavailable && !saving;

  return (
    <FormScreen title={setup.id ? 'Edit model' : 'Add model'} onClose={onCancel}>
      <div className="field">
        <span>Model</span>
        <ModelPicker
          groups={pickerGroups}
          value={setup.model ? modelKey(setup.provider_id, setup.model) : ''}
          optionKey={(m) => modelKey(m.provider_id, m.model)}
          selected={info}
          unavailableLabel={unavailable ? `${setup.model} (no longer checked)` : null}
          placeholder="Choose a model"
          ariaLabel="Model"
          onSelect={(key) => pickModel(key)}
        />
        <small className="muted">
          {unavailable
            ? 'This model is no longer checked in its provider. Choose another, or check it again under Providers.'
            : 'The models checked under Providers, best first. $ is up to $3 per million output tokens, $$ up to $8, $$$ more.'}
          {setup.id && !unavailable && ' Chats already using it keep the model they started on.'}
        </small>
      </div>

      <label className="field">
        <span>Name</span>
        <input
          value={setup.name}
          placeholder={info?.name ?? 'A name for the model menu'}
          onChange={(e) => set({ name: e.target.value })}
        />
      </label>

      <label className="field">
        <span>Thinking level</span>
        <select
          value={setup.effort ?? ''}
          disabled={!effort}
          onChange={(e) => set({ effort: e.target.value || null })}
        >
          <option value="">
            {effort
              ? `Model default (${effort.options.find((o) => o.value === effort.current_value)?.name ?? effort.current_value})`
              : 'Model default'}
          </option>
          {effort?.options.map((o) => (
            <option key={o.value} value={o.value}>
              {o.name}
            </option>
          ))}
        </select>
        <small className="muted">
          {effortLoading
            ? 'Checking which levels this model offers…'
            : !setup.model
              ? 'Choose a model first.'
              : effort
                ? 'Where a new chat starts. Change it turn by turn beside the model menu.'
                : 'Kitty found no thinking levels it can set on this model.'}
        </small>
      </label>

      {!setup.id && onMakeDefault && (
        <label className="check">
          <input
            type="checkbox"
            checked={Boolean(makeDefault)}
            onChange={(e) => onMakeDefault(e.target.checked)}
          />
          <span>Set as default for new chats</span>
        </label>
      )}

      <button
        type="button"
        className="disclosure-toggle"
        onClick={() => setCustomizeOpen((o) => !o)}
      >
        {customizeOpen ? '▾' : '▸'} Customize
        <span className="label-extra"> (context length, system prompt, specialists)</span>
      </button>

      {customizeOpen && (
        <div className="provider-advanced-body">
          <div className="field param-slider">
            <label className="check">
              <input
                type="checkbox"
                checked={setup.context_length != null}
                onChange={(e) =>
                  set({ context_length: e.target.checked ? (detected ?? 32768) : null })
                }
              />
              <span>Set the context length</span>
            </label>
            {setup.context_length != null ? (
              <div className="row">
                <input
                  type="range"
                  min={0}
                  max={detents.length - 1}
                  step={1}
                  value={nearestCtxIndex(detents, setup.context_length)}
                  onChange={(e) => set({ context_length: detents[Number(e.target.value)] })}
                />
                <span className="status-badge">{ctxLabel(setup.context_length)}</span>
              </div>
            ) : null}
            <small className="muted">
              {detected
                ? `Detected for this model: ${ctxLabel(detected)} tokens.`
                : 'Kitty detects the window when the model is first used.'}{' '}
              Set a smaller one to keep long chats cheaper.
            </small>
          </div>

          <label className="field">
            <span>System prompt</span>
            <textarea
              rows={6}
              value={setup.system_prompt ?? ''}
              placeholder="Kitty's built-in prompt"
              onChange={(e) => set({ system_prompt: e.target.value || null })}
            />
            <small className="muted">
              Leave empty for Kitty&apos;s built-in prompt. A change reaches new chats; a chat keeps
              the prompt it started with, so its prompt cache keeps working.
            </small>
          </label>

          <label className="field">
            <span>Use for specialists</span>
            <select
              value={setup.subagent_role ?? 'allowed'}
              onChange={(e) =>
                set({ subagent_role: e.target.value === 'allowed' ? null : e.target.value })
              }
            >
              <option value="allowed">If it is the best available</option>
              <option value="preferred">Prefer this model</option>
              <option value="never">Never</option>
            </select>
            <small className="muted">
              Whether specialists may run on it. A cheap, fast model is usually the one to prefer.
            </small>
          </label>
        </div>
      )}

      {accessOptions && accessRows && provider && (
        <>
          <button
            type="button"
            className="disclosure-toggle"
            aria-expanded={accessOpen}
            onClick={() => setAccessOpen((o) => !o)}
          >
            {accessOpen ? '▾' : '▸'} Permissions
            <span className="label-extra">
              {' '}
              {stricterOn > 0
                ? `(stricter than ${provider.name} on ${stricterOn})`
                : `(the same as ${provider.name})`}
            </span>
          </button>
          {accessOpen && (
            <div className="provider-advanced-body">
              <small className="muted">
                It can do what {provider.name} allows, which you set under Providers. Here you can
                hold this one back further.
              </small>
              <EngineOutdatedNote options={accessOptions} />
              {accessOptions.groups.map((g) => (
                <CapabilityRows key={g.id} group={g.id} {...accessRows} />
              ))}
              {!!accessOptions.servers?.length && (
                <div className="field">
                  <span>MCP servers</span>
                  <ServerRows {...accessRows} />
                </div>
              )}
              {stricterOn > 0 && (
                <button type="button" className="link" onClick={() => set({ access: null })}>
                  Use the same permissions as {provider.name}
                </button>
              )}
            </div>
          )}
        </>
      )}

      {saveError && (
        <div className="chat-error" role="alert">
          {saveError}
        </div>
      )}

      <div className="row">
        <button className="primary" onClick={onSave} disabled={!canSave}>
          {saving ? 'Saving…' : 'Save'}
        </button>
        <button onClick={onCancel} disabled={saving}>
          Cancel
        </button>
      </div>
    </FormScreen>
  );
}
