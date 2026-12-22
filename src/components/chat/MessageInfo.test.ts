import { describe, it, expect } from 'vitest';
import { formatCacheHitRate, formatChatUsage } from './MessageInfo';
import type { Message } from '@/stores/chatStore';
import type { ChatUsage } from '@/lib/types';

function msg(partial: Partial<Message>): Message {
  return partial as Message;
}

describe('formatCacheHitRate', () => {
  it('computes hit rate as the cached share of total input tokens', () => {
    // inputTokens is normalized to *total* prompt size (see
    // usage_map_from_anthropic) — 890 of 1242 read from cache.
    const s = formatCacheHitRate(msg({ inputTokens: 1242, cacheReadTokens: 890 }));
    expect(s).toMatch(/^72% hit rate/);
    expect(s).toContain('890 read');
    expect(s).toContain('of 1242');
  });

  it('includes the written (cache-creation) count only when present', () => {
    const withCreation = formatCacheHitRate(
      msg({ inputTokens: 1242, cacheReadTokens: 890, cacheCreationTokens: 340 })
    );
    expect(withCreation).toContain('340 written');

    const withoutCreation = formatCacheHitRate(msg({ inputTokens: 1242, cacheReadTokens: 890 }));
    expect(withoutCreation).not.toContain('written');
  });

  it('reports 0% when nothing was read from cache', () => {
    const s = formatCacheHitRate(msg({ inputTokens: 500, cacheCreationTokens: 500 }));
    expect(s).toMatch(/^0% hit rate/);
  });

  it('does not fabricate a "of 0" hit rate when inputTokens is missing', () => {
    // Cache tokens can be reported without inputTokens (partial provider
    // report) — a "0% hit rate (… of 0)" line is meaningless, say n/a.
    const s = formatCacheHitRate(msg({ cacheReadTokens: 0 }));
    expect(s).not.toMatch(/0%/);
    expect(s).toMatch(/n\/a/);
    expect(formatCacheHitRate(msg({ cacheReadTokens: 540 }))).toMatch(/540 read \(n\/a total\)/);
  });
});

describe('formatChatUsage', () => {
  const usage = (partial: Partial<ChatUsage>): ChatUsage => ({
    calls: 4,
    prompt_tokens: 40_000,
    completion_tokens: 900,
    cache_read_tokens: 27_000,
    cache_reported_prompt_tokens: 30_000,
    cost_usd: 0.0125,
    estimated_calls: 0,
    unpriced_calls: 0,
    ...partial,
  });

  it('gives the cached share of the calls that reported one, and the cost', () => {
    expect(formatChatUsage(usage({}))).toBe('4 model calls · 90% of input from cache · $0.0125');
    expect(formatChatUsage(usage({ cost_usd: 1.5, estimated_calls: 1 }))).toContain('about $1.50');
  });

  it('says nothing about a price or cache nobody reported', () => {
    expect(
      formatChatUsage(
        usage({ calls: 1, unpriced_calls: 1, cost_usd: 0, cache_reported_prompt_tokens: 0 })
      )
    ).toBe('1 model call');
    expect(formatChatUsage(usage({ unpriced_calls: 1 }))).toContain('1 with no known price');
  });
});
