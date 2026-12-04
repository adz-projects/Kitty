import type { ProviderType } from './types';
import { KNOWN_SERVICES } from './key_detect';

/** Default base URL per provider type. Shared by Settings → Providers'
    "Add Provider" form and the wizard's API-key step, so both read the same
    source of truth. */
export const DEFAULT_URL: Record<ProviderType, string> = {
  // The in-process engine has no URL — ProviderForm still shows the field for
  // it (only local/ollama/custom_openai do; every model-picker-flow type
  // hides it — see `hasFixedEndpoint` — since those are fixed, well-known
  // endpoints the user never needs to see), so this stays an empty,
  // editable default rather than a value that would look meaningful.
  local: '',
  ollama: 'http://localhost:11434',
  openrouter: 'https://openrouter.ai/api/v1',
  anthropic: 'https://api.anthropic.com',
  openai: 'https://api.openai.com/v1',
  fireworks: 'https://api.fireworks.ai/inference/v1',
  deepinfra: 'https://api.deepinfra.com/v1/openai',
  custom_openai: '',
};

/** Well-known hosted providers trusted by default in both the wizard and
    Settings → Providers so users don't face an "unverified third party" prompt
    for a first-party API key they deliberately pasted. */
export const FIRST_PARTY_TYPES: ProviderType[] = [
  'openrouter',
  'anthropic',
  'openai',
  'fireworks',
  'deepinfra',
];

export function isFirstPartyProvider(type: ProviderType): boolean {
  return FIRST_PARTY_TYPES.includes(type);
}

/** Direct links to each hosted provider's API-key console. */
export const API_KEY_URL: Partial<Record<ProviderType, string>> = {
  anthropic: 'https://console.anthropic.com/settings/keys',
  openai: 'https://platform.openai.com/api-keys',
  openrouter: 'https://openrouter.ai/keys',
  fireworks: 'https://fireworks.ai/account/api-keys',
  deepinfra: 'https://deepinfra.com/dash/api_keys',
};

/** Recognizable key-format hint per hosted provider. */
export const API_KEY_PLACEHOLDER: Partial<Record<ProviderType, string>> = {
  anthropic: 'sk-ant-…',
  openai: 'sk-…',
  openrouter: 'sk-or-…',
  fireworks: 'fw_…',
  deepinfra: 'API key',
};

/** Example base URL for editable-endpoint provider types. */
export const URL_PLACEHOLDER: Partial<Record<ProviderType, string>> = {
  ollama: 'http://localhost:11434',
  custom_openai: 'http://localhost:11434/v1 or https://api.example.com/v1',
};

/** One-click presets under Custom (OpenAI-compatible) so users don't have to
    hunt down base URLs for popular local servers or OpenAI-compatible hosts. */
export interface CustomEndpointPreset {
  id: string;
  label: string;
  name: string;
  baseUrl: string;
  trusted: boolean;
  keyUrl?: string;
}

export const CUSTOM_ENDPOINT_PRESETS: CustomEndpointPreset[] = [
  {
    id: 'lmstudio',
    label: 'LM Studio',
    name: 'LM Studio',
    baseUrl: 'http://localhost:1234/v1',
    trusted: true,
  },
  {
    id: 'llama_server',
    label: 'llama-server',
    name: 'llama-server',
    baseUrl: 'http://127.0.0.1:8080/v1',
    trusted: true,
  },
  // The hosted OpenAI-compatible services "Paste an API key" knows, from the
  // same list, so the two never disagree on an address. No Google Gemini:
  // its OpenAI-compatible API is not where the engine sends chat.
  ...KNOWN_SERVICES.filter((s) => s.providerType === 'custom_openai').map((s) => ({
    id: s.id,
    label: s.label,
    name: s.label,
    baseUrl: s.baseUrl(''),
    trusted: true,
    keyUrl: s.keyUrl,
  })),
];
