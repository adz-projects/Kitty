import { useEffect, useState } from 'react';
import { ipc } from '@/lib/ipc';
import { confirmDialog } from '@/components/shared/ConfirmDialog';
import { SecretInput } from '@/components/shared/SecretInput';
import { QuickConnect, type QuickConnectChoice } from '@/components/shared/QuickConnect';
import type { ProviderProfile, ProviderType } from '@/lib/types';
import {
  API_KEY_PLACEHOLDER,
  API_KEY_URL,
  CUSTOM_ENDPOINT_PRESETS,
  DEFAULT_URL,
  URL_PLACEHOLDER,
  type CustomEndpointPreset,
} from '@/lib/provider_defaults';
import {
  defaultTrustedFor,
  hasFixedEndpoint,
  initialChecks,
} from '@/components/settings/providers/providerUtils';
import { ErrorDetail } from '@/components/shared/ErrorDetail';

const TYPE_LABEL: Record<ProviderType, string> = {
  anthropic: 'Anthropic (Claude)',
  openai: 'OpenAI (ChatGPT)',
  openrouter: 'OpenRouter',
  fireworks: 'Fireworks',
  deepinfra: 'DeepInfra',
  ollama: 'Ollama (self-hosted)',
  custom_openai: 'Custom (OpenAI-compatible)',
  local: 'On this device',
};

const WIZARD_TYPES: ProviderType[] = [
  'anthropic',
  'openai',
  'openrouter',
  'fireworks',
  'deepinfra',
  'ollama',
  'custom_openai',
];

function blankApiKeyProfile(type: ProviderType): ProviderProfile {
  const baseUrl = DEFAULT_URL[type];
  return {
    id: '',
    name: TYPE_LABEL[type].replace(/ \(.*\)$/, ''),
    provider_type: type,
    base_url: baseUrl,
    models: [],
    enabled_models: [],
    model_ids: {},
    vision_models: [],
    context_lengths: {},
    is_trusted: defaultTrustedFor(type, baseUrl),
    temperature: null,
    top_p: null,
    top_k: null,
    min_p: null,
    presence_penalty: null,
    frequency_penalty: null,
    max_tokens: null,
    context_length: null,
    supports_vision: false,
    system_prompt: null,
    prompt_idle_timeout_secs: null,
    parallel_slots: null,
    created_at: '',
  };
}

function hostOf(url: string): string {
  try {
    return new URL(url).host || url;
  } catch {
    return url;
  }
}

/** Whether the step can save: an editable endpoint needs a non-empty Base URL,
    and hosted endpoints need an API key unless one is already saved (repair
    edits the existing provider). The model list is fetched on Connect. Pure. */
export function canConnect(profile: ProviderProfile, secret: string): boolean {
  if (!hasFixedEndpoint(profile.provider_type) && !profile.base_url.trim()) {
    return false;
  }
  const keyOptional =
    profile.provider_type === 'custom_openai' ||
    profile.provider_type === 'ollama' ||
    profile.id !== '';
  return keyOptional || secret.trim().length > 0;
}

/** The API-key wizard path: pick a provider and paste a key. Connect verifies
    the key & fetches the provider's models in one round-trip, checks them the
    way Settings → Providers does (a short list all, a long one just the
    suggested model) and makes a setup for the suggested model — or one typed
    in — the default.

    In repair it edits the provider of the default model rather than adding
    another one (#63); the key can be left blank to keep the saved one. */
export function ApiKeyStep({
  onBack,
  onNext,
  repair = false,
}: {
  onBack?: () => void;
  onNext: () => void;
  repair?: boolean;
}) {
  const [profile, setProfile] = useState<ProviderProfile>(() => blankApiKeyProfile('anthropic'));
  const [secret, setSecret] = useState('');
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [typedModel, setTypedModel] = useState('');
  const [showManualModel, setShowManualModel] = useState(false);
  // First run opens on "Paste an API key or a server address"; repair edits
  // the saved provider in the full form.
  const [quick, setQuick] = useState(!repair);
  const [quickChosen, setQuickChosen] = useState(false);

  const onQuickChoose = (choice: QuickConnectChoice) => {
    setProfile({ ...blankApiKeyProfile(choice.patch.provider_type), ...choice.patch });
    setSecret(choice.secret);
    setError(null);
    setQuickChosen(true);
  };
  const onQuickClear = () => {
    setProfile(blankApiKeyProfile('anthropic'));
    setSecret('');
    setError(null);
    setQuickChosen(false);
  };

  const set = (patch: Partial<ProviderProfile>) => setProfile((p) => ({ ...p, ...patch }));

  useEffect(() => {
    if (!repair) return;
    void Promise.all([ipc.listProviders(), ipc.listProviderAccounts()])
      .then(([cards, accounts]) => {
        const current = cards.find((p) => p.active && !p.disabled_reason);
        const account = accounts.find((a) => a.id === current?.provider_id);
        if (account) {
          // eslint-disable-next-line @typescript-eslint/no-unused-vars
          const { network_tier, has_secret, requires_key, model_infos, ...stored } = account;
          setProfile(stored);
        }
      })
      .catch(() => {});
  }, [repair]);

  const fixedEndpoint = hasFixedEndpoint(profile.provider_type);
  const needsKey = profile.provider_type !== 'ollama' && profile.provider_type !== 'local';
  const matchedPreset =
    profile.provider_type === 'custom_openai'
      ? CUSTOM_ENDPOINT_PRESETS.find((p) => p.baseUrl === profile.base_url.trim())
      : undefined;
  const keyHelpUrl = API_KEY_URL[profile.provider_type] ?? matchedPreset?.keyUrl;

  const applyPreset = (preset: CustomEndpointPreset) => {
    set({
      name: preset.name,
      base_url: preset.baseUrl,
      is_trusted: preset.trusted,
    });
  };

  const canSave = canConnect(profile, secret);

  const save = async () => {
    // A custom server nobody has vouched for gets the same warning as adding
    // one in Settings (#64).
    if (profile.provider_type === 'custom_openai' && !profile.is_trusted) {
      const ok = await confirmDialog({
        title: 'This server isn’t marked trusted',
        message: `Your chats, pasted documents and tool results will be sent to ${hostOf(profile.base_url)}. Mark it trusted in Settings → Providers if you run it yourself.`,
        confirmLabel: 'Connect anyway',
      });
      if (!ok) return;
    }
    setSaving(true);
    setError(null);
    try {
      const key = secret.trim() ? secret.trim() : null;
      const typed = typedModel.trim();
      // Discover models directly — for every supported provider this validates
      // reachability and the API key in a single round-trip. Only fall back to
      // `testProviderDraft` if discovery fails and the user named a model
      // manually (a server that serves completions without listing `/models`).
      let listed: string[] = [];
      try {
        listed = await ipc.discoverProviderModels(
          profile.provider_type,
          profile.base_url,
          profile.id || null,
          key
        );
      } catch (e) {
        if (!typed) throw e;
        await ipc.testProviderDraft(profile, key);
      }
      const models = typed && !listed.includes(typed) ? [...listed, typed] : listed;
      const suggested =
        typed ||
        (await ipc
          .suggestProviderModel({ ...profile, models, enabled_models: models })
          .catch(() => null));
      const checked = initialChecks(models, profile.enabled_models, suggested);
      const enabled = suggested && !checked.includes(suggested) ? [...checked, suggested] : checked;
      const saved = await ipc.upsertProvider({ ...profile, models, enabled_models: enabled }, key);
      if (suggested) {
        // The provider's first save made a setup for Kitty's own pick; a
        // model typed here gets one of its own. Either becomes the default.
        const setups = await ipc.listProviders();
        const existing = setups.find(
          (c) => c.info.provider_id === saved.id && c.models[0] === suggested
        );
        const id =
          existing?.id ??
          (
            await ipc.upsertSetup({
              id: '',
              name: '',
              provider_id: saved.id,
              model: suggested,
              created_at: '',
            })
          ).id;
        await ipc.setDefaultProvider(id);
      }
      onNext();
    } catch (e) {
      setError(String(e));
    } finally {
      setSaving(false);
    }
  };

  return (
    <section className="wizard-panel">
      <h1>{profile.id ? 'Check your provider' : 'Connect your provider'}</h1>
      <p className="muted">
        Paste an API key from a service you use, or the address of a server you run. Kitty stores
        keys securely on this device and never sends them anywhere except that service.
      </p>

      {quick && (
        <QuickConnect
          inputId="wizard-quick-connect"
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
              disabled={!!profile.id}
              onChange={(e) => {
                const pt = e.target.value as ProviderType;
                setProfile(blankApiKeyProfile(pt));
                setSecret('');
                setError(null);
              }}
            >
              {(
                (profile.id && !WIZARD_TYPES.includes(profile.provider_type)
                  ? [profile.provider_type]
                  : []) as ProviderType[]
              )
                .concat(WIZARD_TYPES)
                .map((t) => (
                  <option key={t} value={t}>
                    {TYPE_LABEL[t]}
                  </option>
                ))}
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

          {!fixedEndpoint && (
            <label className="field">
              <span>Base URL</span>
              <input
                value={profile.base_url}
                placeholder={URL_PLACEHOLDER[profile.provider_type] ?? ''}
                onChange={(e) => set({ base_url: e.target.value })}
              />
              {profile.provider_type === 'custom_openai' && (
                <small className="muted">
                  You can enter host:port — Kitty tries <code>/v1</code> automatically if needed.
                </small>
              )}
            </label>
          )}

          {needsKey && (
            <div className="field">
              <div className="field-label-row">
                <label htmlFor="wizard-api-key">API key</label>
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
                id="wizard-api-key"
                value={secret}
                placeholder={
                  profile.id
                    ? 'Leave blank to keep the saved key'
                    : profile.provider_type === 'custom_openai'
                      ? 'Optional'
                      : (API_KEY_PLACEHOLDER[profile.provider_type] ?? 'API key')
                }
                onChange={setSecret}
                onKeyDown={(e) => {
                  if (e.key === 'Enter' && canSave && !saving) {
                    e.preventDefault();
                    void save();
                  }
                }}
              />
            </div>
          )}
        </>
      )}

      <div>
        <button
          type="button"
          className="disclosure-toggle"
          onClick={() => setShowManualModel((o) => !o)}
        >
          {showManualModel ? '▾' : '▸'} Choose a specific model ID (optional)
        </button>
        {showManualModel ? (
          <label className="field" style={{ marginTop: 6 }}>
            <input
              aria-label="Model ID (optional)"
              value={typedModel}
              placeholder="Leave blank to let Kitty pick a recommended model"
              onChange={(e) => setTypedModel(e.target.value)}
            />
            <small className="muted">
              Kitty fetches the provider&apos;s models and starts you on a strong, sensibly priced
              one. You can switch or add more models anytime in Settings.
            </small>
          </label>
        ) : (
          <p className="muted" style={{ margin: '4px 0 0', fontSize: 'var(--fs-sm)' }}>
            Kitty fetches the provider&apos;s models and picks a strong, sensibly priced default for
            you.
          </p>
        )}
      </div>

      {error && <ErrorDetail summary="Couldn't connect to that provider." raw={error} />}

      <div className="wizard-actions">
        {onBack && <button onClick={onBack}>Back</button>}
        <button
          className="primary"
          disabled={!canSave || saving || (quick && !quickChosen)}
          onClick={() => void save()}
        >
          {saving ? 'Connecting…' : 'Connect'}
        </button>
      </div>
    </section>
  );
}
