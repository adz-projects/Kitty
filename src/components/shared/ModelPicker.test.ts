import { describe, expect, it } from 'vitest';
import type { ModelInfo } from '@/lib/types';
import { filterModelGroups, splitCheckedGroups } from './ModelPicker';

function info(model: string, name: string, enabled: boolean, provider = 'OpenRouter'): ModelInfo {
  return {
    provider_id: 'p1',
    provider_name: provider,
    provider_type: 'openrouter',
    model,
    card_id: null,
    name,
    enabled,
    vision: false,
    in_catalog: true,
    created: null,
    price_out_per_m: null,
    price_in_per_m: null,
    price_tier: '$',
    intelligence: null,
    context_length: null,
  };
}

describe('ModelPicker helpers', () => {
  it('filters groups by display name, model id, or group label', () => {
    const groups = [
      {
        id: 'a',
        label: 'Anthropic',
        models: [
          info('claude-sonnet-5', 'Claude Sonnet 5', true, 'Anthropic'),
          info('claude-haiku-5', 'Claude Haiku 5', true, 'Anthropic'),
        ],
      },
      {
        id: 'o',
        label: 'OpenAI',
        models: [info('gpt-5', 'GPT-5', true, 'OpenAI')],
      },
    ];
    expect(filterModelGroups(groups, '')).toEqual(groups);
    expect(filterModelGroups(groups, 'haiku')[0].models.map((m) => m.model)).toEqual([
      'claude-haiku-5',
    ]);
    expect(filterModelGroups(groups, 'openai').map((g) => g.id)).toEqual(['o']);
    expect(filterModelGroups(groups, 'nonexistent')).toEqual([]);
  });

  it('splits checked models ahead of unchecked models', () => {
    const list = [info('a', 'A', false), info('b', 'B', true), info('c', 'C', false)];
    const split = splitCheckedGroups(list);
    expect(split.map((g) => g.id)).toEqual(['checked', 'all']);
    expect(split[0].models.map((m) => m.model)).toEqual(['b']);
    expect(split[1].models.map((m) => m.model)).toEqual(['a', 'c']);
  });
});
