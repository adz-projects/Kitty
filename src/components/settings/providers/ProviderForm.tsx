import { useEffect, useMemo, useRef, useState } from 'react';
import { FormScreen, FormSection } from '@/components/shared/FormScreen';
import { SecretInput } from '@/components/shared/SecretInput';
import { QuickConnect, type QuickConnectChoice } from '@/components/shared/QuickConnect';
import type { AccessPolicy, ModelInfo, ProviderProfile, ProviderType, Setup } from '@/lib/types';
import { TrustBadge } from '@/lib/provider_trust';
import { LockIcon } from '@/components/icons/LockIcon';
import { GlobeIcon } from '@/components/icons/GlobeIcon';
import {
  API_KEY_PLACEHOLDER,
  API_KEY_URL,
  CUSTOM_ENDPOINT_PRESETS,
  DEFAULT_URL,
  URL_PLACEHOLDER,
  type CustomEndpointPreset,
} from '@/lib/provider_defaults';
import { ipc } from '@/lib/ipc';
import { accessAt, sameAccess, suggestedFor, withSuggested, type ChosenAccess } from '@/lib/access';
import { modelTitle, priceHint } from '@/lib/models';
import {
  blank,
  canAutoFetchOnSave,
  canSaveProvider,
  CHECK_ALL_CONFIRM_OVER,
  defaultTrustedFor,
  filterChecklistModels,
  hasFixedEndpoint,
  initialChecks,
  isLocal,
  tierOf,
  type ChecklistFilter,
} from './providerUtils';
import { setupsUsing } from '../setups/setupUtils';
import {
  CapabilityRows,
  EngineOutdatedNote,
  SERVERS_HELP,
  ServerRows,
  useAccessOptions,
} from '../access/AccessRows';
import { confirmDialog } from '@/components/shared/ConfirmDialog';
import { isAndroid } from '@/lib/platform';

/** The service's own name, offered as a new provider's name. */
const TYPE_NAME: Partial<Record<ProviderType, string>> = {
  openrouter: 'OpenRouter',
  anthropic: 'Anthropic',
  openai: 'OpenAI',
  fireworks: 'Fireworks',
  deepinfra: 'DeepInfra',
  ollama: 'Ollama',
};

/** A ticked box: check every listed model. */
function CheckAllIcon() {
  return (
    <svg width="16" height="16" viewBox="0 0 16 16" fill="none" aria-hidden="true">
      <rect x="2" y="2" width="12" height="12" rx="2" stroke="currentColor" strokeWidth="1.4" />
      <path
        d="M5 8.2l2 2 4-4.4"
        stroke="currentColor"
        strokeWidth="1.6"
        strokeLinecap="round"
        strokeLinejoin="round"
      />
    </svg>
  );
}

/** An empty box: uncheck every listed model. */
function UncheckAllIcon() {
  return (
    <svg width="16" height="16" viewBox="0 0 16 16" fill="none" aria-hidden="true">
      <rect x="2" y="2" width="12" height="12" rx="2" stroke="currentColor" strokeWidth="1.4" />
    </svg>
  );
}

/** Where an API key actually lives — the OS store differs per platform. */
const SECRET_STORE_NOTE = isAndroid()
  ? 'Encrypted with a key held in Android’s secure keystore, never stored in plain text.'
  : 'Stored in Windows Credential Manager, never on disk.';

export function ProviderForm({
  profile,
  secret,
  setups,
  autoAddToChat,
  onAutoAddToChat,
  saving,
  saveError,
  onChange,
  onSecret,
  onCancel,
  onSave,
}: {
  profile: ProviderProfile;
  secret: string;
  /** Every setup, to mark (and guard) the models they run on. */
  setups: Setup[];
  /** Whether newly checked models automatically get a chat menu entry. */
  autoAddToChat: boolean;
  onAutoAddToChat: (on: boolean) => void;
  saving: boolean;
  saveError: string;
  onChange: (p: ProviderProfile) => void;
  onSecret: (s: string) => void;
  onCancel: () => void;
  onSave: (p: ProviderProfile) => void;
}) {
  const set = (patch: Partial<ProviderProfile>) => onChange({ ...profile, ...patch });
  // The title keeps the name it was opened with while that is being edited.
  const [savedName] = useState(profile.name);
  const local = isLocal(profile.base_url);
  // An Ollama server takes no API key; a custom OpenAI-compatible server may
  // or may not (#64), so its key is optional.
  const needsKey = profile.provider_type !== 'ollama' && profile.provider_type !== 'local';
  const keyOptional = profile.provider_type === 'custom_openai';

  // "Test connection" for existing providers: verifies reachability + key
  // without replacing the user's model checklist.
  const [testing, setTesting] = useState(false);
  const [testResult, setTestResult] = useState<{ ok: boolean; text: string } | null>(null);
  useEffect(() => setTestResult(null), [profile.provider_type, profile.base_url, secret]);
  const testConnection = async () => {
    setTesting(true);
    setTestResult(null);
    try {
      await ipc.testProviderDraft(profile, secret.trim() ? secret : null);
      setTestResult({ ok: true, text: 'Connected.' });
    } catch (e) {
      setTestResult({ ok: false, text: String(e) });
    } finally {
      setTesting(false);
    }
  };

  // What its models may do. A new provider follows the levels its trust
  // suggests until one is changed.
  const accessOptions = useAccessOptions();
  const trusted = local || profile.is_trusted;
  const suggested = accessOptions && suggestedFor(accessOptions, trusted);
  const access = profile.access ?? suggested;
  const chosenAccess = useRef<ChosenAccess>({ policy: profile.access, trusted });
  const chooseAccess = (next: AccessPolicy) => {
    chosenAccess.current = { policy: next, trusted };
    set({ access: next });
  };

  const [advancedOpen, setAdvancedOpen] = useState(false);
  const [manualModelOpen, setManualModelOpen] = useState(false);

  // A new provider starts on "Paste an API key or a server address"; the
  // full form is one click away, and is where an existing provider opens.
  const [quick, setQuick] = useState(() => !profile.id);
  const [quickChosen, setQuickChosen] = useState(false);
  const [pendingFetch, setPendingFetch] = useState(false);

  // Hosted services sit at a fixed, well-known endpoint: no URL field.
  const fixedEndpoint = hasFixedEndpoint(profile.provider_type);

  // The model list: fetched from the provider, then described and ranked
  // against OpenRouter's catalog (`ai_models`), with the price band of each.
  const [fetching, setFetching] = useState(false);
  const [fetchError, setFetchError] = useState<string | null>(null);
  const [described, setDescribed] = useState<ModelInfo[]>([]);
  const [filter, setFilter] = useState('');
  const [chip, setChip] = useState<ChecklistFilter>('all');
  const [typedModel, setTypedModel] = useState('');
  const fetchingRef = useRef(false);
  // The form as last rendered: a fetch resolves after the user may have kept
  // editing (it starts on paste), so its result merges into this, not into
  // the profile captured when it started.
  const latestRef = useRef(profile);
  latestRef.current = profile;

  // Whatever changed the trust (the box, the service, a preset, the address),
  // the levels go with it.
  useEffect(() => {
    if (!accessOptions) return;
    const next = accessAt(chosenAccess.current, accessOptions, trusted);
    if (next !== latestRef.current.access) onChange({ ...latestRef.current, access: next });
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [accessOptions, trusted]);

  const modelList = profile.models.join('\n');
  useEffect(() => {
    let live = true;
    if (profile.models.length === 0) {
      setDescribed([]);
      return;
    }
    // Marks left out, so `vision` below is what the catalog says on its own.
    void ipc
      .describeProviderModels({ ...profile, vision_models: [] })
      .then((list) => live && setDescribed(list))
      .catch(() => live && setDescribed([]));
    return () => {
      live = false;
    };
    // Only a new list (or provider) changes the descriptions.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [modelList, profile.provider_type, profile.base_url]);

  // A different service or key: clear stale fetch errors.
  useEffect(() => setFetchError(null), [profile.provider_type, secret]);
  // …and checking a model answers "check at least one model".
  useEffect(() => {
    if (profile.enabled_models.length > 0) setFetchError(null);
  }, [profile.enabled_models.length]);

  const fetchModels = async (overrideSecret?: string): Promise<ProviderProfile | null> => {
    if (fetchingRef.current) return null;
    const rawSecret = (overrideSecret ?? secret).trim();
    const { provider_type, base_url } = profile;
    fetchingRef.current = true;
    setFetching(true);
    setFetchError(null);
    try {
      const list = await ipc.discoverProviderModels(
        provider_type,
        base_url,
        profile.id || null,
        rawSecret || null
      );
      const suggested = await ipc
        .suggestProviderModel({ ...profile, models: list, enabled_models: list })
        .catch(() => null);
      const latest = latestRef.current;
      // The endpoint changed while fetching: this list belongs to another one.
      if (latest.provider_type !== provider_type || latest.base_url !== base_url) return null;
      // Kept models still listed stay; a hand-typed model the server does
      // not list stays too (it may serve models it does not advertise).
      const typed = latest.models.filter(
        (m) => !list.includes(m) && latest.enabled_models.includes(m)
      );
      const models = [...list, ...typed];
      const updated: ProviderProfile = {
        ...latest,
        models,
        enabled_models: initialChecks(models, latest.enabled_models, suggested),
        vision_models: latest.vision_models.filter((m) => models.includes(m)),
      };
      onChange(updated);
      return updated;
    } catch (e) {
      setFetchError(String(e));
      return null;
    } finally {
      fetchingRef.current = false;
      setFetching(false);
    }
  };

  const addTypedModel = () => {
    const m = typedModel.trim();
    if (!m) return;
    setTypedModel('');
    if (profile.models.includes(m)) {
      if (!profile.enabled_models.includes(m)) {
        set({ enabled_models: [...profile.enabled_models, m] });
      }
      return;
    }
    set({ models: [...profile.models, m], enabled_models: [...profile.enabled_models, m] });
  };

  // Described models in rank order; anything not described yet (the
  // description is a round trip behind) at the end, as its id.
  const ranked = useMemo(() => {
    const known = new Set(described.map((d) => d.model));
    return [
      ...described.filter((d) => profile.models.includes(d.model)),
      ...profile.models
        .filter((m) => !known.has(m))
        .map((m): ModelInfo => ({
          provider_id: profile.id,
          provider_name: profile.name,
          provider_type: profile.provider_type,
          model: m,
          card_id: null,
          name: m,
          enabled: true,
          vision: false,
          in_catalog: false,
          created: null,
          price_out_per_m: null,
          price_in_per_m: null,
          price_tier: null,
          intelligence: null,
          context_length: null,
        })),
    ];
  }, [described, profile.models, profile.id, profile.name, profile.provider_type]);

  const shown = useMemo(
    () =>
      filterChecklistModels(ranked, filter, chip, profile.enabled_models, profile.vision_models),
    [ranked, filter, chip, profile.enabled_models, profile.vision_models]
  );

  const isOn = (model: string) => profile.enabled_models.includes(model);
  const usedBy = (model: string) => (profile.id ? setupsUsing(setups, profile.id, model) : []);
  // Unchecking a model a setup runs on leaves that setup unusable: ask first.
  const confirmUncheck = async (models: string[]) => {
    const names = [...new Set(models.flatMap(usedBy))];
    if (names.length === 0) return true;
    return confirmDialog({
      title: models.length === 1 ? `Uncheck ${models[0]}?` : 'Uncheck models in use?',
      message: `${names.join(', ')} ${names.length === 1 ? 'runs' : 'run'} on ${
        models.length === 1 ? 'it' : 'them'
      }, and can't be used until you choose another model for ${
        names.length === 1 ? 'it' : 'them'
      } under Models.`,
      confirmLabel: 'Uncheck',
    });
  };
  const toggle = async (model: string, on: boolean) => {
    if (!on && !(await confirmUncheck([model]))) return;
    set({
      enabled_models: on
        ? [...profile.enabled_models, model]
        : profile.enabled_models.filter((m) => m !== model),
    });
  };
  // Check / uncheck every model the filter shows (all of them when empty).
  const setAll = async (on: boolean) => {
    const ids = new Set(shown.map((m) => m.model));
    if (on) {
      const adding = [...ids].filter((id) => !isOn(id)).length;
      if (adding > CHECK_ALL_CONFIRM_OVER) {
        const ok = await confirmDialog({
          title: `Check ${adding} models?`,
          message: autoAddToChat
            ? `This will check ${adding} models and add them to your chat model menu. Filter the list first if you only want a few.`
            : `This will check ${adding} models on this provider.`,
          confirmLabel: `Check ${adding}`,
        });
        if (!ok) return;
      }
    } else if (!(await confirmUncheck([...ids].filter(isOn)))) {
      return;
    }
    const rest = profile.enabled_models.filter((m) => !ids.has(m));
    set({ enabled_models: on ? [...rest, ...ids] : rest });
  };
  const markVision = (model: string, on: boolean) =>
    set({
      vision_models: on
        ? [...profile.vision_models, model]
        : profile.vision_models.filter((m) => m !== model),
    });

  const enabledCount = profile.models.filter(isOn).length;
  const visionCount = ranked.filter(
    (m) => m.vision || profile.vision_models.includes(m.model)
  ).length;
  const affordableCount = ranked.filter(
    (m) => m.price_tier === 'free' || m.price_tier === '$'
  ).length;

  // Find a matching custom preset so its "Get an API key" link can be offered.
  const matchedPreset =
    profile.provider_type === 'custom_openai'
      ? CUSTOM_ENDPOINT_PRESETS.find((p) => p.baseUrl === profile.base_url.trim())
      : undefined;
  const keyHelpUrl = API_KEY_URL[profile.provider_type] ?? matchedPreset?.keyUrl;

  const applyPreset = (preset: CustomEndpointPreset) => {
    const knownNames = new Set([
      '',
      ...Object.values(TYPE_NAME),
      ...CUSTOM_ENDPOINT_PRESETS.map((p) => p.name),
    ]);
    set({
      name: knownNames.has(profile.name) ? preset.name : profile.name,
      base_url: preset.baseUrl,
      is_trusted: preset.trusted,
      models: [],
      enabled_models: [],
      vision_models: [],
    });
    setChip('all');
  };

  // A choice lands in the parent's state first; the fetch runs on the render
  // that carries it (and waits for a fetch still running for an earlier one).
  useEffect(() => {
    if (!pendingFetch || fetching) return;
    setPendingFetch(false);
    void fetchModels();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [pendingFetch, fetching, profile.provider_type, profile.base_url, secret]);

  const onQuickChoose = (choice: QuickConnectChoice) => {
    onChange({
      ...profile,
      ...choice.patch,
      models: [],
      enabled_models: [],
      vision_models: [],
    });
    onSecret(choice.secret);
    setChip('all');
    setFilter('');
    setQuickChosen(true);
    setPendingFetch(true);
  };

  const onQuickClear = () => {
    onChange({ ...blank(), name: '' });
    onSecret('');
    setQuickChosen(false);
    setPendingFetch(false);
    setFetchError(null);
  };

  const canSaveDirect = canSaveProvider(profile);
  const canFetchAndSave = canAutoFetchOnSave(profile, secret);
  const canSubmit = (canSaveDirect || canFetchAndSave) && !saving && !fetching;

  const handleSave = async () => {
    if (canSaveDirect) {
      onSave(profile);
      return;
    }
    if (canFetchAndSave) {
      const updated = await fetchModels();
      if (!updated) return;
      if (canSaveProvider(updated)) {
        onSave(updated);
      } else {
        // A long list with no suggestion starts with nothing checked.
        setFetchError('Check at least one model below, then Save.');
      }
    }
  };

  return (
    <FormScreen
      title={profile.id ? `Edit ${savedName || 'provider'}` : 'Add provider'}
      onClose={onCancel}
      actions={
        <>
          {saveError && (
            <div className="chat-error" role="alert">
              {saveError}
            </div>
          )}
          <div className="row">
            <button className="primary" onClick={() => void handleSave()} disabled={!canSubmit}>
              {saving
                ? 'Saving…'
                : fetching
                  ? 'Connecting…'
                  : !canSaveDirect && canFetchAndSave
                    ? 'Connect & Save'
                    : 'Save'}
            </button>
            <button onClick={onCancel} disabled={saving}>
              Cancel
            </button>
          </div>
        </>
      }
    >
      <FormSection
        title="Connection"
        help={
          quick
            ? 'Paste an API key or a server address, and Kitty works out the rest.'
            : 'The service or server the models run on, and the key to reach it.'
        }
      >
        {quick && (
          <QuickConnect
            inputId="provider-quick-connect"
            onChoose={onQuickChoose}
            onClear={onQuickClear}
            onManual={() => setQuick(false)}
          />
        )}
        {!quick && (
          <>
            <label className="field">
              <span>Provider</span>
              <select
                value={profile.provider_type}
                onChange={(e) => {
                  const pt = e.target.value as ProviderType;
                  const knownNames = new Set([
                    '',
                    ...Object.values(TYPE_NAME),
                    ...CUSTOM_ENDPOINT_PRESETS.map((p) => p.name),
                  ]);
                  const followName = knownNames.has(profile.name);
                  const nextUrl = DEFAULT_URL[pt];
                  set({
                    provider_type: pt,
                    base_url: nextUrl,
                    name: followName ? (TYPE_NAME[pt] ?? '') : profile.name,
                    is_trusted: defaultTrustedFor(pt, nextUrl),
                    models: [],
                    enabled_models: [],
                    vision_models: [],
                  });
                  setChip('all');
                  setFilter('');
                }}
              >
                {/* Retired (decision #65): only shown so an old card still says
              what it is; it can't be chosen for a new one. */}
                {profile.provider_type === 'local' && (
                  <option value="local" disabled>
                    On this device (no longer supported)
                  </option>
                )}
                <option value="openrouter">OpenRouter</option>
                <option value="anthropic">Anthropic</option>
                <option value="openai">OpenAI</option>
                <option value="fireworks">Fireworks</option>
                <option value="deepinfra">DeepInfra</option>
                <option value="ollama">Ollama (self-hosted)</option>
                <option value="custom_openai">Custom (OpenAI-compatible)</option>
              </select>
            </label>

            {profile.provider_type === 'custom_openai' && !profile.id && (
              <div className="field">
                <span>Quick presets</span>
                <div className="preset-chip-row">
                  {CUSTOM_ENDPOINT_PRESETS.map((preset) => (
                    <button
                      key={preset.id}
                      type="button"
                      className={`filter-chip${matchedPreset?.id === preset.id ? ' active' : ''}`}
                      onClick={() => applyPreset(preset)}
                    >
                      {preset.label}
                    </button>
                  ))}
                </div>
              </div>
            )}

            {/* Hosted services sit at fixed, well-known endpoints the user never
          needs to see or edit. Still shown for local/ollama/custom_openai,
          which genuinely need an editable endpoint. */}
            {!fixedEndpoint && (
              <label className="field">
                <span>Base URL</span>
                <input
                  value={profile.base_url}
                  placeholder={URL_PLACEHOLDER[profile.provider_type] ?? ''}
                  onChange={(e) => set({ base_url: e.target.value })}
                />
                <small className="muted trust-note">
                  <TrustBadge tier={tierOf(profile.base_url)} isTrusted={profile.is_trusted} />
                  {profile.provider_type === 'custom_openai' &&
                    ' · You can enter host:port — Kitty tries /v1 automatically if needed.'}
                </small>
                {tierOf(profile.base_url) === 'personal' && (
                  <small className="muted">
                    This is a Tailscale address, so one URL works both at home and away: Kitty
                    automatically tries a direct LAN connection first when you&rsquo;re on the same
                    network as the server, and falls back to routing over Tailscale otherwise — no
                    need to switch URLs manually.
                  </small>
                )}
              </label>
            )}

            {needsKey && (
              <div className="field">
                <div className="field-label-row">
                  <label htmlFor="provider-api-key">
                    API key{' '}
                    {profile.id
                      ? '(leave blank to keep)'
                      : keyOptional
                        ? '(optional — only if your server needs one)'
                        : ''}
                  </label>
                  {keyHelpUrl && (
                    <a
                      href={keyHelpUrl}
                      className="field-help-link"
                      onClick={(e) => {
                        e.preventDefault();
                        void ipc.openUrl(keyHelpUrl).catch(() => {});
                      }}
                    >
                      Get an API key ↗
                    </a>
                  )}
                </div>
                <SecretInput
                  id="provider-api-key"
                  value={secret}
                  placeholder={
                    profile.id
                      ? 'Leave blank to keep the saved key'
                      : keyOptional
                        ? 'Optional'
                        : (API_KEY_PLACEHOLDER[profile.provider_type] ?? 'API key')
                  }
                  onChange={onSecret}
                  onPaste={(e) => {
                    const pasted = e.clipboardData.getData('text').trim();
                    if (
                      pasted &&
                      profile.models.length === 0 &&
                      (fixedEndpoint || profile.base_url.trim())
                    ) {
                      // Auto-fetch on paste so users immediately see ranked models.
                      setTimeout(() => void fetchModels(pasted), 0);
                    }
                  }}
                  onKeyDown={(e) => {
                    if (e.key === 'Enter' && profile.models.length === 0 && secret.trim()) {
                      e.preventDefault();
                      void fetchModels();
                    }
                  }}
                />
                <small className="muted">{SECRET_STORE_NOTE}</small>
              </div>
            )}
          </>
        )}

        {(!quick || quickChosen) && (
          <>
            <label className="field">
              <span>Name</span>
              <input
                value={profile.name}
                placeholder={TYPE_NAME[profile.provider_type] ?? 'Display name'}
                onChange={(e) => set({ name: e.target.value })}
              />
            </label>
            {profile.id && (
              <div className="row">
                <button type="button" onClick={() => void testConnection()} disabled={testing}>
                  {testing ? 'Testing…' : 'Test connection'}
                </button>
                {testResult && (
                  <small className={testResult.ok ? 'muted' : 'error'} role="status">
                    {testResult.text}
                  </small>
                )}
              </div>
            )}
          </>
        )}
      </FormSection>

      {(!quick || quickChosen) && (
        <>
          <FormSection
            title="Models"
            help="Check the ones you want to choose from. Each becomes an entry in the chat's model menu."
          >
            <div className="field">
              <div className="model-list-head">
                <span>
                  Models
                  {profile.models.length > 0 && (
                    <span className="muted">
                      {' '}
                      — {enabledCount} of {profile.models.length} checked
                    </span>
                  )}
                </span>
                <button
                  type="button"
                  onClick={() => void fetchModels()}
                  disabled={
                    fetching ||
                    (!fixedEndpoint && !profile.base_url.trim()) ||
                    (needsKey && !keyOptional && !secret.trim() && !profile.id)
                  }
                >
                  {fetching
                    ? 'Fetching…'
                    : profile.models.length
                      ? 'Refresh list'
                      : needsKey && !keyOptional
                        ? 'Fetch models'
                        : 'Fetch models'}
                </button>
              </div>
              {fetchError && (
                <small className="chat-error" role="alert">
                  {fetchError}
                </small>
              )}
              {profile.models.length === 0 ? (
                <small className="muted">
                  Click <strong>Connect &amp; Save</strong> to connect and start with Kitty&apos;s
                  recommended model, or click <strong>Fetch models</strong> to choose specific ones
                  now.
                </small>
              ) : (
                <>
                  <div className="row model-list-tools">
                    <input
                      type="search"
                      aria-label="Filter models"
                      placeholder="Filter models"
                      value={filter}
                      onChange={(e) => setFilter(e.target.value)}
                    />
                    <button
                      type="button"
                      className="icon-button"
                      onClick={() => void setAll(true)}
                      aria-label={
                        filter.trim() || chip !== 'all'
                          ? 'Check all shown models'
                          : 'Check all models'
                      }
                      title={
                        filter.trim() || chip !== 'all'
                          ? 'Check all shown models'
                          : 'Check all models'
                      }
                    >
                      <CheckAllIcon />
                    </button>
                    <button
                      type="button"
                      className="icon-button"
                      onClick={() => void setAll(false)}
                      aria-label={
                        filter.trim() || chip !== 'all'
                          ? 'Uncheck all shown models'
                          : 'Uncheck all models'
                      }
                      title={
                        filter.trim() || chip !== 'all'
                          ? 'Uncheck all shown models'
                          : 'Uncheck all models'
                      }
                    >
                      <UncheckAllIcon />
                    </button>
                  </div>
                  {profile.models.length > 5 && (
                    <div
                      className="filter-chip-row"
                      role="group"
                      aria-label="Filter models by category"
                    >
                      <button
                        type="button"
                        className={`filter-chip${chip === 'all' ? ' active' : ''}`}
                        onClick={() => setChip('all')}
                      >
                        All ({profile.models.length})
                      </button>
                      <button
                        type="button"
                        className={`filter-chip${chip === 'checked' ? ' active' : ''}`}
                        onClick={() => setChip('checked')}
                      >
                        Checked ({enabledCount})
                      </button>
                      {visionCount > 0 && (
                        <button
                          type="button"
                          className={`filter-chip${chip === 'vision' ? ' active' : ''}`}
                          onClick={() => setChip('vision')}
                        >
                          Vision ({visionCount})
                        </button>
                      )}
                      {affordableCount > 0 && (
                        <button
                          type="button"
                          className={`filter-chip${chip === 'affordable' ? ' active' : ''}`}
                          onClick={() => setChip('affordable')}
                        >
                          Free / $ ({affordableCount})
                        </button>
                      )}
                    </div>
                  )}
                  <ul className="model-checklist" aria-label="Checked models">
                    {shown.map((m) => {
                      const id = `prov-model-${m.model}`;
                      const checked = isOn(m.model);
                      const marked = profile.vision_models.includes(m.model);
                      return (
                        <li key={m.model}>
                          <input
                            id={id}
                            type="checkbox"
                            checked={checked}
                            onChange={(e) => void toggle(m.model, e.target.checked)}
                          />
                          <label htmlFor={id} className="model-name" title={modelTitle(m)}>
                            {m.name}
                            {m.name !== m.model && <span className="model-id">{m.model}</span>}
                          </label>
                          {usedBy(m.model).length > 0 && (
                            <span
                              className="model-used-by"
                              title={`In chat menu as ${usedBy(m.model).join(', ')}`}
                            >
                              in menu
                            </span>
                          )}
                          {m.price_tier && (
                            <span className="price-tier" title={priceHint(m) ?? undefined}>
                              {m.price_tier}
                            </span>
                          )}
                          {m.vision ? (
                            <span className="model-vision" title="This model reads images">
                              vision
                            </span>
                          ) : !m.in_catalog && checked ? (
                            <label className="vision-mark" title="Mark if this model reads images">
                              <input
                                type="checkbox"
                                checked={marked}
                                onChange={(e) => markVision(m.model, e.target.checked)}
                              />{' '}
                              vision
                            </label>
                          ) : null}
                        </li>
                      );
                    })}
                    {shown.length === 0 && <li className="muted">No model matches the filter.</li>}
                  </ul>
                  <small className="muted">
                    Ordered by intelligence and how recent each model is. $ is up to $3 per million
                    output tokens, $$ up to $8, $$$ more.
                  </small>
                </>
              )}

              {!fixedEndpoint ? (
                <div className="row model-list-tools">
                  <input
                    aria-label="Add a model by name"
                    placeholder="Add a model by ID (optional)"
                    value={typedModel}
                    onChange={(e) => setTypedModel(e.target.value)}
                    onKeyDown={(e) => {
                      if (e.key === 'Enter') {
                        e.preventDefault();
                        addTypedModel();
                      }
                    }}
                  />
                  <button type="button" onClick={addTypedModel} disabled={!typedModel.trim()}>
                    Add
                  </button>
                </div>
              ) : (
                <div className="manual-model-fallback">
                  <button
                    type="button"
                    className="disclosure-toggle"
                    onClick={() => setManualModelOpen((o) => !o)}
                  >
                    {manualModelOpen ? '▾' : '▸'} Add a model ID manually
                    <span className="label-extra"> (fine-tuned or unlisted)</span>
                  </button>
                  {manualModelOpen && (
                    <div className="row model-list-tools">
                      <input
                        aria-label="Add a model by ID"
                        placeholder="Exact model ID"
                        value={typedModel}
                        onChange={(e) => setTypedModel(e.target.value)}
                        onKeyDown={(e) => {
                          if (e.key === 'Enter') {
                            e.preventDefault();
                            addTypedModel();
                          }
                        }}
                      />
                      <button type="button" onClick={addTypedModel} disabled={!typedModel.trim()}>
                        Add
                      </button>
                    </div>
                  )}
                </div>
              )}
            </div>

            <label className="check">
              <input
                type="checkbox"
                checked={autoAddToChat}
                onChange={(e) => onAutoAddToChat(e.target.checked)}
              />
              <span>Add newly checked models to the chat menu</span>
            </label>
          </FormSection>

          <FormSection
            title="Trust"
            help="Whether you know who runs it. Kitty warns before a chat's files or history go to a provider you don't trust, and suggests stricter permissions for it."
          >
            {local ? (
              <p className="muted trust-note">
                <LockIcon /> It runs on this device, so it is always trusted.
              </p>
            ) : (
              <label className="check">
                <input
                  type="checkbox"
                  checked={profile.is_trusted}
                  onChange={(e) => set({ is_trusted: e.target.checked })}
                />
                <span>
                  <GlobeIcon /> I trust this provider
                </span>
              </label>
            )}
            {accessOptions && <EngineOutdatedNote options={accessOptions} />}
            {access &&
              suggested &&
              accessOptions &&
              !sameAccess(access, suggested, accessOptions) && (
                <div className="form-note">
                  <span className="muted">
                    The permissions below differ from what Kitty suggests for{' '}
                    {trusted ? 'a trusted' : 'an untrusted'} provider.
                  </span>
                  <button
                    type="button"
                    className="link"
                    onClick={() => chooseAccess(withSuggested(access, suggested, accessOptions))}
                  >
                    Use the suggested ones
                  </button>
                </div>
              )}
          </FormSection>

          {accessOptions && access && (
            <>
              {accessOptions.groups.map((g, i) => (
                <FormSection
                  key={g.id}
                  title={g.title}
                  help={
                    <>
                      {g.help}
                      {i === 0 && (
                        <>
                          {' '}
                          <strong>On</strong> runs without asking, <strong>Ask</strong> checks with
                          you first, and <strong>Off</strong> refuses. Your keys, Kitty&apos;s own
                          files and commands that look dangerous always ask.
                        </>
                      )}
                    </>
                  }
                >
                  <CapabilityRows
                    group={g.id}
                    options={accessOptions}
                    value={access}
                    onChange={chooseAccess}
                  />
                </FormSection>
              ))}
              <FormSection title="MCP servers" help={SERVERS_HELP}>
                <ServerRows options={accessOptions} value={access} onChange={chooseAccess} />
              </FormSection>
            </>
          )}

          <FormSection title="Advanced" help="Most providers need none of this.">
            <button
              type="button"
              className="disclosure-toggle"
              onClick={() => setAdvancedOpen((o) => !o)}
            >
              {advancedOpen ? '▾ Hide' : '▸ Show'} advanced settings
            </button>
            {/* Explicit conditional render, not native <details> collapse — this
          WebView2/Chromium build doesn't actually hide non-open <details>
          content (confirmed live: even a bare, class-free <details> child
          stays visible while closed), so visibility can't be left to CSS. */}
            {advancedOpen && (
              <div className="provider-advanced-body">
                <label className="field">
                  <span>Can these models use tools?</span>
                  <select
                    value={
                      profile.supports_tools == null
                        ? 'auto'
                        : profile.supports_tools
                          ? 'yes'
                          : 'no'
                    }
                    onChange={(e) =>
                      set({
                        supports_tools: e.target.value === 'auto' ? null : e.target.value === 'yes',
                      })
                    }
                  >
                    <option value="auto">Detect automatically</option>
                    <option value="yes">Yes</option>
                    <option value="no">No</option>
                  </select>
                  <small className="muted">
                    Decides whether dropped files are handed over as paths (a model with tools opens
                    them itself) or pasted into the message. Kitty detects it for known models; set
                    it for a self-hosted or renamed one.
                  </small>
                </label>
                <label className="field">
                  <span>Response timeout (seconds, optional — default 300)</span>
                  <input
                    type="number"
                    min={30}
                    step={30}
                    value={profile.prompt_idle_timeout_secs ?? ''}
                    placeholder="300"
                    onChange={(e) =>
                      set({
                        prompt_idle_timeout_secs: e.target.value ? Number(e.target.value) : null,
                      })
                    }
                  />
                  <small className="muted">
                    How long Kitty waits before giving up on a reply. Raise it for slow or
                    Tailscale-hosted models; lower it if a stall usually means it&rsquo;s stuck.
                  </small>
                </label>

                <label className="field">
                  <span>Parallel slots (optional — for llama-server prompt-cache pinning)</span>
                  <input
                    type="number"
                    min={1}
                    step={1}
                    value={profile.parallel_slots ?? ''}
                    placeholder="Not set — no slot pinning"
                    onChange={(e) =>
                      set({
                        parallel_slots: e.target.value ? Number(e.target.value) : null,
                      })
                    }
                  />
                  <small className="muted">
                    Must exactly match this llama-server&rsquo;s own <code>--parallel</code>/
                    <code>-np</code> value — pins each session to one KV-cache slot so the prompt
                    cache actually hits. Leave unset for Ollama or anything else.
                  </small>
                </label>
              </div>
            )}
          </FormSection>
        </>
      )}
    </FormScreen>
  );
}
