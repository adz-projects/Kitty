import { describe, expect, it } from 'vitest';
import {
  durationText,
  isSnoozed,
  offerText,
  pendingCount,
  progressText,
  reachablePercent,
  SNOOZE_MS,
} from './MemoryMigrationBanner';
import type { MemoryMigration } from '@/lib/ipc';

const status = (over: Partial<MemoryMigration> = {}): MemoryMigration => ({
  live_space: 'litert:embeddinggemma-2-text-270m',
  chunks_pending: 1228,
  claims_pending: 8003,
  needed: true,
  running: false,
  migrated: 0,
  started_with: 0,
  estimate_seconds: 2100,
  last_error: null,
  ...over,
});

describe('durationText', () => {
  it('rounds to minutes, at least one', () => {
    expect(durationText(10)).toBe('about a minute');
    expect(durationText(95)).toBe('about 2 minutes');
    expect(durationText(2100)).toBe('about 35 minutes');
  });

  it('speaks in hours past sixty minutes', () => {
    expect(durationText(3600)).toBe('about 1 hour');
    expect(durationText(4800)).toBe('about 1 hour 20 minutes');
    expect(durationText(2 * 3600 + 58 * 60)).toBe('about 3 hours');
  });
});

describe('offerText', () => {
  it('counts the items and gives the estimate', () => {
    const text = offerText(status());
    expect(text).toContain(pendingCount(status()).toLocaleString());
    expect(text).toContain('about 35 minutes');
  });

  it('says so when there is no estimate', () => {
    expect(offerText(status({ estimate_seconds: null }))).toContain('could not estimate');
  });
});

describe('progressText', () => {
  it('shows done of total and the time left', () => {
    const text = progressText(
      status({ running: true, migrated: 1200, started_with: 9231, estimate_seconds: 1800 })
    );
    expect(text).toContain(`${(1200).toLocaleString()} of ${(9231).toLocaleString()}`);
    expect(text).toContain('about 30 minutes left');
  });
});

describe('isSnoozed', () => {
  const now = 1_000_000;
  it('holds until the stored time', () => {
    expect(isSnoozed(String(now + SNOOZE_MS), now)).toBe(true);
    expect(isSnoozed(String(now - 1), now)).toBe(false);
  });

  it('is off when nothing or nonsense is stored', () => {
    expect(isSnoozed(null, now)).toBe(false);
    expect(isSnoozed('soon', now)).toBe(false);
  });
});

describe('reachablePercent', () => {
  it('is the share not waiting to move, rounded down', () => {
    expect(reachablePercent(10000, status({ chunks_pending: 0, claims_pending: 8100 }))).toBe(19);
    expect(reachablePercent(1000, status({ chunks_pending: 0, claims_pending: 1 }))).toBe(99);
    expect(reachablePercent(1000, status({ chunks_pending: 0, claims_pending: 0 }))).toBe(100);
  });

  it('treats an empty store as fully reachable', () => {
    expect(reachablePercent(0, status())).toBe(100);
  });
});
