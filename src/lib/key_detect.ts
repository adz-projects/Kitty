// "Paste an API key or a server address": work out which service a pasted
// key belongs to, or that the paste is a server address. Pure.
//
// The rule that shapes this: a key is only ever sent to the service it most
// likely belongs to. A prefix that names one service (`sk-ant-`, `sk-or-`,
// `gsk_`) is acted on at once; a prefix several services share (a plain
// `sk-` is OpenAI's, DeepSeek's, Kimi's and Qwen Cloud's) is put to the user,
// with the likeliest suggested, rather than tried against each in turn.

import type { ProviderType } from './types';

export interface KnownService {
  id: string;
  /** What the user sees. */
  label: string;
  providerType: ProviderType;
  /** The endpoint, which for Qwen Cloud depends on the kind of key. */
  baseUrl: (key: string) => string;
  /** Where to get a key. */
  keyUrl?: string;
}

/** Qwen Cloud's Singapore endpoints. Token Plan keys (`sk-sp-`) only work on
    the Token Plan host; pay-as-you-go keys work on DashScope's, which accepts
    a key from any workspace in the region. */
export const QWEN_PAYG_URL = 'https://dashscope-intl.aliyuncs.com/compatible-mode/v1';
export const QWEN_TOKEN_PLAN_URL =
  'https://token-plan.ap-southeast-1.maas.aliyuncs.com/compatible-mode/v1';

const fixed = (url: string) => () => url;

/** Every hosted service Kitty recognizes, in the order the "Which service is
    it from?" list shows them. Anthropic and OpenRouter keys are always
    recognized by prefix, so they are not in that list. */
export const KNOWN_SERVICES: KnownService[] = [
  {
    id: 'openai',
    label: 'OpenAI',
    providerType: 'openai',
    baseUrl: fixed('https://api.openai.com/v1'),
    keyUrl: 'https://platform.openai.com/api-keys',
  },
  {
    id: 'deepseek',
    label: 'DeepSeek',
    providerType: 'custom_openai',
    baseUrl: fixed('https://api.deepseek.com'),
    keyUrl: 'https://platform.deepseek.com/api_keys',
  },
  {
    id: 'kimi',
    label: 'Kimi',
    providerType: 'custom_openai',
    baseUrl: fixed('https://api.moonshot.ai/v1'),
    keyUrl: 'https://platform.moonshot.ai/console/api-keys',
  },
  {
    id: 'qwen',
    label: 'Qwen Cloud',
    providerType: 'custom_openai',
    baseUrl: (key) => (key.startsWith('sk-sp-') ? QWEN_TOKEN_PLAN_URL : QWEN_PAYG_URL),
    keyUrl: 'https://modelstudio.console.alibabacloud.com/',
  },
  {
    id: 'zai',
    label: 'Z.ai',
    providerType: 'custom_openai',
    baseUrl: fixed('https://api.z.ai/api/paas/v4'),
    keyUrl: 'https://z.ai/manage-apikey/apikey-list',
  },
  {
    id: 'groq',
    label: 'Groq',
    providerType: 'custom_openai',
    baseUrl: fixed('https://api.groq.com/openai/v1'),
    keyUrl: 'https://console.groq.com/keys',
  },
  {
    id: 'mistral',
    label: 'Mistral',
    providerType: 'custom_openai',
    baseUrl: fixed('https://api.mistral.ai/v1'),
    keyUrl: 'https://console.mistral.ai/api-keys',
  },
  {
    id: 'xai',
    label: 'xAI',
    providerType: 'custom_openai',
    baseUrl: fixed('https://api.x.ai/v1'),
    keyUrl: 'https://console.x.ai/',
  },
  {
    id: 'fireworks',
    label: 'Fireworks',
    providerType: 'fireworks',
    baseUrl: fixed('https://api.fireworks.ai/inference/v1'),
    keyUrl: 'https://fireworks.ai/account/api-keys',
  },
  {
    id: 'deepinfra',
    label: 'DeepInfra',
    providerType: 'deepinfra',
    baseUrl: fixed('https://api.deepinfra.com/v1/openai'),
    keyUrl: 'https://deepinfra.com/dash/api_keys',
  },
];

const PREFIX_SERVICES: KnownService[] = [
  {
    id: 'anthropic',
    label: 'Anthropic',
    providerType: 'anthropic',
    baseUrl: fixed('https://api.anthropic.com'),
  },
  {
    id: 'openrouter',
    label: 'OpenRouter',
    providerType: 'openrouter',
    baseUrl: fixed('https://openrouter.ai/api/v1'),
  },
];

export function serviceById(id: string): KnownService | undefined {
  return [...KNOWN_SERVICES, ...PREFIX_SERVICES].find((s) => s.id === id);
}

/** Prefixes that name exactly one service. Longest first where they nest. */
const UNIQUE_PREFIXES: [string, string][] = [
  ['sk-ant-', 'anthropic'],
  ['sk-or-', 'openrouter'],
  ['sk-sp-', 'qwen'],
  ['sk-proj-', 'openai'],
  ['sk-svcacct-', 'openai'],
  ['sk-admin-', 'openai'],
  ['gsk_', 'groq'],
  ['xai-', 'xai'],
  ['fw_', 'fireworks'],
];

export type Detection =
  | { kind: 'empty' }
  /** A server the user runs (or any URL): connect to it, key optional. */
  | { kind: 'address'; providerType: 'ollama' | 'custom_openai'; baseUrl: string }
  /** A key whose prefix names one service. */
  | { kind: 'service'; service: KnownService }
  /** A key Kitty cannot place for certain: ask, suggesting `suggested`. */
  | { kind: 'ask'; suggested: string | null; shared: boolean };

const HOST_PORT =
  /^(localhost|\d{1,3}(\.\d{1,3}){3}|\[[0-9a-f:]+\]|[a-z0-9-]+(\.[a-z0-9-]+)*):\d{2,5}(\/\S*)?$/i;

/** Whether `text` reads as a server address rather than a key. */
export function looksLikeAddress(text: string): boolean {
  const t = text.trim();
  if (/^https?:\/\//i.test(t)) return true;
  // A key prefix wins over a host:port reading of the same text.
  if (t.startsWith('sk-') || UNIQUE_PREFIXES.some(([p]) => t.startsWith(p))) return false;
  if (/^localhost(\/|$)/i.test(t)) return true;
  return HOST_PORT.test(t);
}

/** Ollama's own port: its native API names models better than `/v1/models`. */
const OLLAMA_PORT = /:11434(\/|$)/;

export function detectPasted(text: string): Detection {
  const t = text.trim();
  if (!t) return { kind: 'empty' };
  if (looksLikeAddress(t)) {
    const withScheme = /^https?:\/\//i.test(t) ? t : `http://${t}`;
    const base = withScheme.replace(/\/+$/, '');
    if (OLLAMA_PORT.test(base)) {
      return {
        kind: 'address',
        providerType: 'ollama',
        baseUrl: base.replace(/\/v1$/, ''),
      };
    }
    return { kind: 'address', providerType: 'custom_openai', baseUrl: base };
  }
  for (const [prefix, id] of UNIQUE_PREFIXES) {
    if (t.startsWith(prefix)) return { kind: 'service', service: serviceById(id)! };
  }
  if (t.startsWith('sk-')) return { kind: 'ask', suggested: 'openai', shared: true };
  // Zhipu/Z.ai keys are an id and a secret joined by a dot.
  if (/^[0-9a-f]{32}\.[A-Za-z0-9]{8,}$/.test(t))
    return { kind: 'ask', suggested: 'zai', shared: false };
  return { kind: 'ask', suggested: null, shared: false };
}

/** A short name for a server the user typed: "Ollama", "Server at 192.168.1.5". */
export function nameForAddress(providerType: 'ollama' | 'custom_openai', baseUrl: string): string {
  if (providerType === 'ollama') return 'Ollama';
  try {
    const host = new URL(baseUrl).hostname;
    if (host === 'localhost' || host === '127.0.0.1' || host === '[::1]') return 'This computer';
    return `Server at ${host}`;
  } catch {
    return 'Server';
  }
}
