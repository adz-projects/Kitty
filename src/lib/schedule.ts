// `/schedule`: parsing the command, and the checked plan the card shows.
// The checking itself is Rust's (`bigtiny::schedule::plan_view`), so what the
// card shows is what saving accepts.

/** The tool whose call is a scheduled task waiting for the user. */
export const SCHEDULE_TOOL = 'propose_schedule';

/** A leading `/schedule`: what the user asked for after it (possibly
    empty), or `null` when the text is not the command. Whole word, so
    "/scheduled" is a message. */
export function parseScheduleCommand(text: string): string | null {
  const m = /^\/schedule(?:\s+([\s\S]*))?$/.exec(text.trim());
  if (!m) return null;
  return (m[1] ?? '').trim();
}

/** A proposed task, checked (`bigtiny::schedule::PlanView`). */
export interface SchedulePlanView {
  name: string;
  instructions: string;
  summary: string | null;
  /** RFC 3339, local offset. */
  first_run: string | null;
  /** `null`: it runs once. */
  interval_secs: number | null;
  /** When it runs, in words. */
  when: string;
  folder: string | null;
  /** Empty: it can be saved as it stands. */
  problems: string[];
}

/** The setup a new task should run on: the chat's own when it is one of the
    usable setups, else the default when it runs (`''`). */
export function defaultSetup(chatProviderId: string | null, usable: string[]): string {
  return chatProviderId && usable.includes(chatProviderId) ? chatProviderId : '';
}

/** What the revision box starts with when a plan cannot be saved: the
    problems, for the model to fix. */
export function problemsNote(problems: string[]): string {
  return problems.length ? `Please fix: ${problems.join(' ')}` : '';
}
