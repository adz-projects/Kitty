import { describe, it, expect } from 'vitest';
import { androidSteps, desktopSteps, repairStepIndex } from './WizardView';
import { canConnect } from './ApiKeyStep';
import type { ProviderProfile } from '@/lib/types';

/** Desktop folds the optional local helper downloads (memory embedder +
    summarizer) into one `support` step, keeping the wizard to 4 steps. */
describe('desktopSteps', () => {
  it('runs Connect, Configure, Kitty’s models, and Done in order', () => {
    expect(desktopSteps().map((s) => s.id)).toEqual(['apikey', 'configure', 'support', 'done']);
  });

  it('never offers the retired local-vs-API-key fork or local chat download', () => {
    const ids = desktopSteps().map((s) => s.id as string);
    expect(ids).not.toContain('path');
    expect(ids).not.toContain('model');
  });

  it('starts with connecting a provider', () => {
    expect(desktopSteps()[0].id).toBe('apikey');
  });
});

/** Android has no path fork either: chat never runs locally there (D18), so
    the flow is connecting a provider, optional memory model, and Done. */
describe('androidSteps', () => {
  it('connects a provider first, then optional support models, then done', () => {
    expect(androidSteps().map((s) => s.id)).toEqual(['apikey', 'support', 'done']);
  });

  it('never offers the retired local-vs-API-key fork', () => {
    expect(androidSteps().some((s) => (s.id as string) === 'path')).toBe(false);
  });

  it('drops the desktop-only configure step', () => {
    expect(androidSteps().some((s) => s.id === 'configure')).toBe(false);
  });
});

describe('repairStepIndex', () => {
  it('opens repair at the step that fixes what is broken', () => {
    const steps = desktopSteps();
    const at = (b: Parameters<typeof repairStepIndex>[1]) => steps[repairStepIndex(steps, b)].id;
    expect(at('provider')).toBe('apikey');
    expect(at('models')).toBe('support');
    expect(at('engine')).toBe('done');
    expect(at(null)).toBe('apikey');
    expect(androidSteps()[repairStepIndex(androidSteps(), 'models')].id).toBe('support');
  });
});

describe('canConnect', () => {
  const profile = (over: Partial<ProviderProfile>) =>
    ({
      id: '',
      provider_type: 'openai',
      base_url: 'https://api.openai.com/v1',
      models: ['gpt'],
      ...over,
    }) as ProviderProfile;

  it('needs a key only when the endpoint does and none is saved', () => {
    expect(canConnect(profile({}), '')).toBe(false);
    expect(canConnect(profile({}), 'sk-1')).toBe(true);
    expect(
      canConnect(profile({ provider_type: 'custom_openai', base_url: 'http://localhost:8080' }), '')
    ).toBe(true);
    expect(
      canConnect(profile({ provider_type: 'ollama', base_url: 'http://localhost:11434' }), '')
    ).toBe(true);
    expect(canConnect(profile({ id: 'p1' }), '')).toBe(true);
    // The model list is fetched on Connect, so no model is needed up front.
    expect(canConnect(profile({ models: [] }), 'sk-1')).toBe(true);
  });

  it('requires a non-empty base URL for editable endpoints', () => {
    expect(canConnect(profile({ provider_type: 'custom_openai', base_url: '' }), '')).toBe(false);
    expect(canConnect(profile({ provider_type: 'custom_openai', base_url: '   ' }), 'sk-1')).toBe(
      false
    );
    expect(canConnect(profile({ provider_type: 'ollama', base_url: '' }), '')).toBe(false);
  });
});
