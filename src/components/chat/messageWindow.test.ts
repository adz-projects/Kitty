import { describe, expect, it } from 'vitest';
import { firstShown, NEWEST_FIRST, wantsOlder } from './messageWindow';

const chat = (n: number, from = 0) => Array.from({ length: n }, (_, i) => ({ id: `m${from + i}` }));

describe('firstShown', () => {
  it('opens a long chat at its newest messages, and a short one whole', () => {
    expect(firstShown(chat(100), null)).toBe(100 - NEWEST_FIRST);
    expect(firstShown(chat(5), null)).toBe(0);
    expect(firstShown([], null)).toBe(0);
  });

  it('keeps the oldest one shown while a reply adds messages', () => {
    expect(firstShown(chat(100), 'm88')).toBe(88);
    expect(firstShown(chat(104), 'm88')).toBe(88);
  });

  it('starts over from the end when another chat is opened', () => {
    expect(firstShown(chat(60, 1000), 'm88')).toBe(60 - NEWEST_FIRST);
  });
});

describe('wantsOlder', () => {
  it('asks near the top only, and only while something is missing', () => {
    expect(wantsOlder(20, 100, 700)).toBe(true);
    expect(wantsOlder(20, 5000, 700)).toBe(false);
    expect(wantsOlder(0, 0, 700)).toBe(false);
  });
});
