import { describe, expect, it } from 'vitest';
import { applyPlanCall, planViews, type PlanView } from './plan';
import type { ToolCall } from '@/stores/chat/types';

const call = (input: unknown, output: unknown = 'ok'): ToolCall => ({
  id: Math.random().toString(36),
  title: 'plan',
  status: 'completed',
  toolName: 'plan',
  input,
  output,
});

describe('applyPlanCall', () => {
  it('follows set, done, revise and drop the way the engine does', () => {
    let p: PlanView | null = applyPlanCall(
      null,
      { action: 'set', steps: ['1. Read', 'Draft', 'Save'] },
      'ok'
    );
    expect(p?.steps.map((s) => s.text)).toEqual(['Read', 'Draft', 'Save']);
    p = applyPlanCall(p, { action: 'done' }, 'ok');
    expect(p?.steps[0].done).toBe(true);
    p = applyPlanCall(
      p,
      JSON.stringify({ action: 'revise', steps: ['Draft shorter', 'Save'] }),
      'ok'
    );
    expect(p?.steps.map((s) => [s.text, s.done])).toEqual([
      ['Read', true],
      ['Draft shorter', false],
      ['Save', false],
    ]);
    p = applyPlanCall(p, { action: 'done', step: 3 }, 'ok');
    p = applyPlanCall(p, { action: 'done' }, 'ok');
    expect(p?.closed).toBe(true);
    // A finished plan can be given another step; a dropped one stays dropped.
    const more = applyPlanCall(p, { action: 'revise', steps: ['Check it'] }, 'ok');
    expect(more?.steps.map((s) => s.done)).toEqual([true, true, true, false]);
    expect(more?.closed).toBe(false);
    const dropped = applyPlanCall(
      { steps: [{ text: 'a', done: false }], closed: false },
      { action: 'drop' },
      'ok'
    );
    expect(dropped?.closed).toBe(true);
    expect(applyPlanCall(dropped, { action: 'revise', steps: ['b'] }, 'ok')).toBe(dropped);
  });

  it('ignores a call the tool refused', () => {
    const p: PlanView = { steps: [{ text: 'a', done: false }], closed: false };
    expect(
      applyPlanCall(p, { action: 'done', step: 9 }, '{"ok":false,"error":"the plan has no step 9"}')
    ).toBe(p);
  });
});

describe('planViews', () => {
  it('carries the plan across messages', () => {
    const views = planViews([
      { id: 'a', toolCalls: [call({ action: 'set', steps: ['x', 'y'] })] },
      { id: 'b', toolCalls: [] },
      { id: 'c', toolCalls: [call({ action: 'done' })] },
    ]);
    expect(views.has('b')).toBe(false);
    expect(views.get('a')?.steps.filter((s) => s.done)).toHaveLength(0);
    expect(views.get('c')?.steps.map((s) => s.done)).toEqual([true, false]);
  });
});
