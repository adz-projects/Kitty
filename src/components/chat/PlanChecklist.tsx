import { createContext } from 'react';
import type { PlanView } from '@/lib/plan';

/** Each message's plan, as its calls left it (`lib/plan.ts`), when Settings →
    General → "Show task plans" is on; `null` hides the plan tool's calls
    entirely (the default). Provided by `MessageList`. */
export const PlanContext = createContext<Map<string, PlanView> | null>(null);

/** The task plan as a small checklist, under the message that changed it. */
export function PlanChecklist({ plan }: { plan: PlanView }) {
  const current = plan.closed ? -1 : plan.steps.findIndex((s) => !s.done);
  const done = plan.steps.filter((s) => s.done).length;
  const setAside = plan.closed && done < plan.steps.length;
  return (
    <div className="plan-card" role="group" aria-label="Task plan">
      <div className="plan-card-title muted">
        Plan · {done} of {plan.steps.length} done{setAside ? ' · set aside' : ''}
      </div>
      <ol className="plan-steps">
        {plan.steps.map((s, i) => (
          <li
            key={i}
            className={
              s.done ? 'plan-step done' : i === current ? 'plan-step current' : 'plan-step'
            }
          >
            <span className="plan-mark" aria-hidden="true">
              {s.done ? '✓' : i === current ? '›' : '·'}
            </span>
            <span>{s.text}</span>
          </li>
        ))}
      </ol>
    </div>
  );
}
