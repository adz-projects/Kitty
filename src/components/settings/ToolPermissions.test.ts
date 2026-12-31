import { describe, expect, it } from 'vitest';
import type { AllowRule } from '@/lib/types';
import { groupRules, ruleScope } from './ToolPermissions';

describe('ruleScope', () => {
  it('names a tool-wide rule', () => {
    expect(ruleScope({ tool_name: 'lean_file_write', args_pattern: null })).toBe(
      'every use of lean_file_write'
    );
  });

  it('reads the command prefix back out of a shell rule', () => {
    // The pattern `approvals::always_scope` builds for `git status`.
    const pattern = String.raw`"command":"git status(?:"|\s|\\[nt])`;
    expect(ruleScope({ tool_name: 'shell', args_pattern: pattern })).toBe(
      'commands starting “git status”'
    );
    const escaped = String.raw`"command":"npm run\-build(?:"|\s|\\[nt])`;
    expect(ruleScope({ tool_name: 'shell', args_pattern: escaped })).toBe(
      'commands starting “npm run-build”'
    );
    const current = String.raw`"command":"git status(?:"|(?:\s|\\[nt])(?:[^"&|;<>\`$%\\\n\r]|\\\\)*(?:"$|"[^a-zA-Z]|$))`;
    expect(ruleScope({ tool_name: 'shell', args_pattern: current })).toBe(
      'commands starting “git status”'
    );
  });

  it('falls back to the raw pattern', () => {
    expect(ruleScope({ tool_name: 'x', args_pattern: 'odd' })).toBe('odd');
  });
});

describe('groupRules', () => {
  const rule = (id: number, scope: string | null) =>
    ({ id, tool_name: 't', args_pattern: null, scope }) as AllowRule;
  const rules = [rule(1, null), rule(2, 'gone'), rule(3, 'b'), rule(4, 'a'), rule(5, 'b')];

  it('puts each provider together, and what belongs to none last', () => {
    const groups = groupRules(rules, { a: 'Zed', b: 'Alpha' });
    expect(groups.map((g) => [g.title, g.rules.map((r) => r.id)])).toEqual([
      ['Alpha', [3, 5]],
      ['Zed', [4]],
      ['A provider you removed', [2]],
      ['From before permissions were per provider', [1]],
    ]);
  });

  it('does not call a provider removed before the names are known', () => {
    expect(groupRules(rules, null).map((g) => g.title)).not.toContain('A provider you removed');
  });
});
