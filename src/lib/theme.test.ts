import { describe, it, expect } from 'vitest';
import { clampFontScale, resolveThemeName, resolveThemeStyle, SYSTEM_THEME } from './theme';

/** D16: `system` is not a third stylesheet, it resolves to one of the two
    built-ins. Everything else — including a user's own CSS file — must pass
    through untouched, or dropping a theme named anything clever would break
    it. */
describe('resolveThemeName', () => {
  it('follows the OS preference when set to system', () => {
    expect(resolveThemeName(SYSTEM_THEME, true)).toBe('dark');
    expect(resolveThemeName(SYSTEM_THEME, false)).toBe('light');
  });

  it('leaves a pinned theme alone regardless of the OS preference', () => {
    for (const prefersDark of [true, false]) {
      expect(resolveThemeName('dark', prefersDark)).toBe('dark');
      expect(resolveThemeName('light', prefersDark)).toBe('light');
      expect(resolveThemeName('my-custom-theme', prefersDark)).toBe('my-custom-theme');
    }
  });

  it('treats "default" as an alias of "light" (pre-rename config/DOM values)', () => {
    for (const prefersDark of [true, false]) {
      expect(resolveThemeName('default', prefersDark)).toBe('light');
    }
  });

  /// The reserved name is compared exactly. A user theme file called
  /// `System.css` must not be hijacked by the OS-following behaviour.
  it('reserves only the exact name', () => {
    expect(resolveThemeName('System', true)).toBe('System');
    expect(resolveThemeName('systemic', true)).toBe('systemic');
  });
});

describe('resolveThemeStyle', () => {
  it('recognizes classic, modern, and cli and falls back to classic', () => {
    expect(resolveThemeStyle('classic')).toBe('classic');
    expect(resolveThemeStyle('modern')).toBe('modern');
    expect(resolveThemeStyle('cli')).toBe('cli');
    expect(resolveThemeStyle(undefined)).toBe('classic');
    expect(resolveThemeStyle(null)).toBe('classic');
    expect(resolveThemeStyle('unknown')).toBe('classic');
  });
});

describe('clampFontScale', () => {
  it('clamps extreme or invalid scales safely', () => {
    expect(clampFontScale(1)).toBe(1);
    expect(clampFontScale(1.3)).toBe(1.3);
    expect(clampFontScale(0.2)).toBe(0.75);
    expect(clampFontScale(5)).toBe(2);
    expect(clampFontScale(Number.NaN)).toBe(1);
  });
});
