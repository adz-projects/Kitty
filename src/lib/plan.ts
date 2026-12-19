import type { ToolCall } from '@/stores/chat/types';

/** The engine's task-plan tool (`BigTinyV2/daemon/src/plan/`). A model writes
    its steps once and marks them done; the engine reminds it of the current
    step when it drifts. Its calls are hidden from the chat unless Settings →
    General → "Show task plans" is on, which shows them as a checklist. */
export const PLAN_TOOL = 'plan';

/** The engine's limits (`plan::MAX_STEPS`, `plan::MAX_STEP_CHARS`). */
const MAX_STEPS = 12;
const MAX_STEP_CHARS = 120;

export interface PlanStep {
  text: string;
  done: boolean;
}

export interface PlanView {
  steps: PlanStep[];
  /** Dropped, or every step done. */
  closed: boolean;
}

export function isPlanToolCall(call: ToolCall): boolean {
  return call.toolName === PLAN_TOOL;
}

/** The engine's `plan::clean_step`: one line, its numbering removed, capped. */
function cleanStep(text: string): string {
  const oneLine = text.split(/\s+/).filter(Boolean).join(' ');
  const trimmed = oneLine.replace(/^[\d.)\- ]+/, '').trim();
  const base = trimmed || oneLine.trim();
  return [...base].length <= MAX_STEP_CHARS
    ? base
    : [...base].slice(0, MAX_STEP_CHARS - 1).join('') + '…';
}

function asObject(v: unknown): Record<string, unknown> | null {
  if (typeof v === 'string') {
    try {
      return asObject(JSON.parse(v));
    } catch {
      return null;
    }
  }
  return v && typeof v === 'object' && !Array.isArray(v) ? (v as Record<string, unknown>) : null;
}

/** Whether the tool refused the call (`{"ok": false, ...}`): nothing changed. */
function refused(output: unknown): boolean {
  const o = asObject(output);
  if (o) return o.ok === false;
  return typeof output === 'string' && output.includes('"ok":false');
}

/** The plan after one call, by the same rules the engine applies. */
export function applyPlanCall(
  plan: PlanView | null,
  input: unknown,
  output: unknown
): PlanView | null {
  const args = asObject(input);
  if (!args || refused(output)) return plan;
  const action = String(args.action ?? '')
    .trim()
    .toLowerCase();
  const steps = Array.isArray(args.steps)
    ? args.steps
        .filter((s): s is string => typeof s === 'string')
        .map(cleanStep)
        .filter(Boolean)
        .slice(0, MAX_STEPS)
    : [];
  switch (action) {
    case 'set':
      return steps.length
        ? { steps: steps.map((text) => ({ text, done: false })), closed: false }
        : plan;
    case 'done': {
      if (!plan || plan.closed) return plan;
      const n =
        typeof args.step === 'number' ? args.step - 1 : plan.steps.findIndex((s) => !s.done);
      if (n < 0 || n >= plan.steps.length) return plan;
      const next = plan.steps.map((s, i) => (i === n ? { ...s, done: true } : s));
      return { steps: next, closed: next.every((s) => s.done) };
    }
    case 'revise': {
      if (!plan || plan.closed || !steps.length) return plan;
      const kept = plan.steps.filter((s) => s.done);
      const added = steps.slice(0, MAX_STEPS - kept.length).map((text) => ({ text, done: false }));
      return { steps: [...kept, ...added], closed: false };
    }
    case 'drop':
      return plan && !plan.closed ? { ...plan, closed: true } : plan;
    default:
      return plan;
  }
}

/** For each message that called the plan tool, the plan as its calls left
    it, worked out over the whole chat in order. */
export function planViews(
  messages: readonly { id: string; toolCalls: readonly ToolCall[] }[]
): Map<string, PlanView> {
  const out = new Map<string, PlanView>();
  let plan: PlanView | null = null;
  for (const m of messages) {
    const calls = m.toolCalls.filter(isPlanToolCall);
    if (!calls.length) continue;
    for (const c of calls) plan = applyPlanCall(plan, c.input, c.output);
    if (plan) out.set(m.id, plan);
  }
  return out;
}
