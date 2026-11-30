import { describe, expect, it } from 'vitest';
import { sameSummarizerModel } from './SummarizerModel';

describe('sameSummarizerModel', () => {
  it('compares kinds, and a provider choice by provider and model', () => {
    expect(sameSummarizerModel({ kind: 'local' }, { kind: 'local' })).toBe(true);
    expect(sameSummarizerModel({ kind: 'local' }, { kind: 'chat' })).toBe(false);
    const p = { kind: 'provider' as const, provider_id: 'or', model: 'small' };
    expect(sameSummarizerModel(p, { ...p })).toBe(true);
    expect(sameSummarizerModel(p, { ...p, model: 'big' })).toBe(false);
  });
});
