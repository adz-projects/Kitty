import { describe, expect, it } from 'vitest';
import { sameSummarizerModel, summarizerRunText } from './SummarizerModel';

describe('sameSummarizerModel', () => {
  it('compares kinds, and a provider choice by provider and model', () => {
    expect(sameSummarizerModel({ kind: 'local' }, { kind: 'local' })).toBe(true);
    expect(sameSummarizerModel({ kind: 'local' }, { kind: 'chat' })).toBe(false);
    const p = { kind: 'provider' as const, provider_id: 'or', model: 'small' };
    expect(sameSummarizerModel(p, { ...p })).toBe(true);
    expect(sameSummarizerModel(p, { ...p, model: 'big' })).toBe(false);
  });
});

describe('summarizerRunText', () => {
  it('names the card, and says why the processor was used', () => {
    const on = (mode: 'gpu_dflash2' | 'gpu' | 'cpu', device: string | null, gpu_found: boolean) =>
      summarizerRunText({ mode, device, gpu_found });
    expect(on('gpu_dflash2', 'RTX 4060', true)).toContain('RTX 4060');
    expect(on('gpu_dflash2', 'RTX 4060', true)).toContain('full speed');
    expect(on('gpu', 'RTX 4060', true)).not.toContain('full speed');
    expect(on('cpu', null, true)).toContain('too little memory');
    expect(on('cpu', null, false)).toContain('no graphics card');
  });
});
