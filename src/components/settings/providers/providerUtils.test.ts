import { describe, it, expect } from 'vitest';
import type { ModelInfo } from '@/lib/types';
import {
  blank,
  canAutoFetchOnSave,
  canSaveProvider,
  defaultTrustedFor,
  filterChecklistModels,
  hasFixedEndpoint,
  initialChecks,
} from './providerUtils';

describe('hasFixedEndpoint', () => {
  it('is false for local/custom_openai/ollama — they need an editable URL', () => {
    expect(hasFixedEndpoint('local')).toBe(false);
    expect(hasFixedEndpoint('custom_openai')).toBe(false);
    expect(hasFixedEndpoint('ollama')).toBe(false);
  });

  it('is true for every hosted service', () => {
    for (const t of ['openrouter', 'anthropic', 'openai', 'fireworks', 'deepinfra'] as const) {
      expect(hasFixedEndpoint(t)).toBe(true);
    }
  });
});

describe('defaultTrustedFor', () => {
  it('trusts first-party hosted providers and loopback servers by default', () => {
    expect(blank().is_trusted).toBe(true);
    expect(defaultTrustedFor('anthropic', 'https://api.anthropic.com')).toBe(true);
    expect(defaultTrustedFor('openai', 'https://api.openai.com/v1')).toBe(true);
    expect(defaultTrustedFor('openrouter', 'https://openrouter.ai/api/v1')).toBe(true);
    expect(defaultTrustedFor('fireworks', 'https://api.fireworks.ai/inference/v1')).toBe(true);
    expect(defaultTrustedFor('deepinfra', 'https://api.deepinfra.com/v1/openai')).toBe(true);
    expect(defaultTrustedFor('ollama', 'http://localhost:11434')).toBe(true);
    expect(defaultTrustedFor('custom_openai', 'https://unverified.example.com/v1')).toBe(false);
  });
});

describe('canSaveProvider', () => {
  it('needs at least one checked, listed model', () => {
    expect(canSaveProvider({ models: [], enabled_models: [] })).toBe(false);
    expect(canSaveProvider({ models: ['a', 'b'], enabled_models: [] })).toBe(false);
    expect(canSaveProvider({ models: ['a', 'b'], enabled_models: ['gone'] })).toBe(false);
    expect(canSaveProvider({ models: ['a', 'b'], enabled_models: ['b'] })).toBe(true);
  });
});

describe('canAutoFetchOnSave', () => {
  it('allows one-click connect & save once credentials or endpoint are filled', () => {
    expect(
      canAutoFetchOnSave(
        { id: '', provider_type: 'anthropic', base_url: 'https://api.anthropic.com', models: [] },
        ''
      )
    ).toBe(false);
    expect(
      canAutoFetchOnSave(
        { id: '', provider_type: 'anthropic', base_url: 'https://api.anthropic.com', models: [] },
        'sk-ant-1'
      )
    ).toBe(true);
    expect(
      canAutoFetchOnSave({ id: '', provider_type: 'custom_openai', base_url: '', models: [] }, '')
    ).toBe(false);
    expect(
      canAutoFetchOnSave(
        { id: '', provider_type: 'custom_openai', base_url: 'http://localhost:8080', models: [] },
        ''
      )
    ).toBe(true);
    expect(
      canAutoFetchOnSave(
        { id: '', provider_type: 'ollama', base_url: 'http://localhost:11434', models: [] },
        ''
      )
    ).toBe(true);
  });
});

describe('filterChecklistModels', () => {
  const mk = (
    model: string,
    name: string,
    vision: boolean,
    price_tier: ModelInfo['price_tier']
  ): ModelInfo => ({
    provider_id: 'p',
    provider_name: 'P',
    provider_type: 'openrouter',
    model,
    card_id: null,
    name,
    enabled: false,
    vision,
    in_catalog: true,
    created: null,
    price_out_per_m: null,
    price_in_per_m: null,
    price_tier,
    intelligence: null,
    context_length: null,
  });

  const list = [
    mk('a/cheap-vis', 'Cheap Vision', true, '$'),
    mk('b/free-text', 'Free Text', false, 'free'),
    mk('c/pricey', 'Pricey Frontier', true, '$$$'),
  ];

  it('filters by quick chip and query', () => {
    expect(
      filterChecklistModels(list, '', 'checked', ['b/free-text'], []).map((m) => m.model)
    ).toEqual(['b/free-text']);
    expect(filterChecklistModels(list, '', 'vision', [], []).map((m) => m.model)).toEqual([
      'a/cheap-vis',
      'c/pricey',
    ]);
    expect(filterChecklistModels(list, '', 'affordable', [], []).map((m) => m.model)).toEqual([
      'a/cheap-vis',
      'b/free-text',
    ]);
    expect(filterChecklistModels(list, 'frontier', 'vision', [], []).map((m) => m.model)).toEqual([
      'c/pricey',
    ]);
  });
});

describe('initialChecks', () => {
  const many = Array.from({ length: 30 }, (_, i) => `m${i}`);

  it('checks every model of a short list', () => {
    expect(initialChecks(['a', 'b'], [], null)).toEqual(['a', 'b']);
  });

  it('checks only the suggested model of a long list', () => {
    expect(initialChecks(many, [], 'm7')).toEqual(['m7']);
    expect(initialChecks(many, [], null)).toEqual([]);
    expect(initialChecks(many, [], 'not-listed')).toEqual([]);
  });

  it('keeps what was checked and is still listed', () => {
    expect(initialChecks(many, ['m3', 'gone'], 'm7')).toEqual(['m3']);
    expect(initialChecks(['a', 'b'], ['b'], null)).toEqual(['b']);
  });
});
