import { describe, expect, it } from 'vitest';
import {
  detectPasted,
  looksLikeAddress,
  nameForAddress,
  QWEN_PAYG_URL,
  QWEN_TOKEN_PLAN_URL,
  serviceById,
} from './key_detect';

const serviceOf = (text: string) => {
  const d = detectPasted(text);
  return d.kind === 'service' ? d.service.id : d.kind;
};

describe('detectPasted', () => {
  it('acts on a prefix that names one service', () => {
    expect(serviceOf('sk-ant-api03-abc')).toBe('anthropic');
    expect(serviceOf('sk-or-v1-abc')).toBe('openrouter');
    expect(serviceOf('sk-proj-abc')).toBe('openai');
    expect(serviceOf('gsk_abc')).toBe('groq');
    expect(serviceOf('xai-abc')).toBe('xai');
    expect(serviceOf('fw_abc')).toBe('fireworks');
    expect(serviceOf('sk-sp-abc')).toBe('qwen');
  });

  it('asks about a plain sk- key, suggesting OpenAI, instead of trying it anywhere', () => {
    expect(detectPasted('sk-abc123')).toEqual({ kind: 'ask', suggested: 'openai', shared: true });
  });

  it('suggests Z.ai for an id.secret key and nothing for an unknown one', () => {
    const zai = `${'a'.repeat(32)}.AbCdEfGh12345678`;
    expect(detectPasted(zai)).toMatchObject({ kind: 'ask', suggested: 'zai' });
    expect(detectPasted('0123456789abcdef0123')).toMatchObject({ kind: 'ask', suggested: null });
  });

  it('treats a server address as a server, Ollama by its port', () => {
    expect(detectPasted('192.168.1.5:8080')).toEqual({
      kind: 'address',
      providerType: 'custom_openai',
      baseUrl: 'http://192.168.1.5:8080',
    });
    expect(detectPasted('http://localhost:11434/v1/')).toEqual({
      kind: 'address',
      providerType: 'ollama',
      baseUrl: 'http://localhost:11434',
    });
    expect(detectPasted('https://llm.example.com/v1')).toMatchObject({
      kind: 'address',
      baseUrl: 'https://llm.example.com/v1',
    });
  });

  it('is empty for whitespace', () => {
    expect(detectPasted('   ')).toEqual({ kind: 'empty' });
  });
});

describe('looksLikeAddress', () => {
  it('does not mistake keys for addresses', () => {
    expect(looksLikeAddress('sk-abc:123')).toBe(false);
    expect(looksLikeAddress('gsk_abc')).toBe(false);
    expect(looksLikeAddress('box.tailnet.ts.net:8080')).toBe(true);
    expect(looksLikeAddress('localhost')).toBe(true);
  });
});

describe('Qwen Cloud', () => {
  it('picks the Token Plan host for a Token Plan key, else pay-as-you-go', () => {
    const qwen = serviceById('qwen')!;
    expect(qwen.baseUrl('sk-sp-abc')).toBe(QWEN_TOKEN_PLAN_URL);
    expect(qwen.baseUrl('sk-abc')).toBe(QWEN_PAYG_URL);
  });
});

describe('nameForAddress', () => {
  it('names a server by its host', () => {
    expect(nameForAddress('ollama', 'http://localhost:11434')).toBe('Ollama');
    expect(nameForAddress('custom_openai', 'http://127.0.0.1:8080')).toBe('This computer');
    expect(nameForAddress('custom_openai', 'http://192.168.1.5:8080')).toBe(
      'Server at 192.168.1.5'
    );
  });
});
