// `/schedule`: parsing the command, and the checked plan the card shows.
// The checking itself is Rust's (`bigtiny::schedule::plan_view`), so what the
// card shows is what saving accepts.

/** The tool whose call is a scheduled task waiting for the user. */
export const SCHEDULE_TOOL = 'propose_schedule';

/** The tool whose call is a change to an existing task. */
export const SCHEDULE_CHANGE_TOOL = 'propose_schedule_change';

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
  /** `null`: it runs once, or on its calendar rule. */
  interval_secs: number | null;
  /** Its calendar rule (5-field crontab, local time), when it has one. */
  cron: string | null;
  /** When it runs, in words. */
  when: string;
  /** Its next few runs, in words. */
  next_runs: string[];
  folder: string | null;
  /** Empty: it can be saved as it stands. */
  problems: string[];
}

/** What approving a plan saved (`bigtiny::schedule::Saved`). */
export interface ScheduleSaved {
  id: string;
  name: string;
  when: string;
  /** The chat a test run started in, when one was asked for. */
  run_session_id?: string;
  /** Why the test run did not start. */
  run_error?: string;
}

/** A proposed change to an existing task (`bigtiny::schedule::ChangeView`):
    the task as it is, and for an update only what changes. */
export interface ScheduleChangeView {
  task_id: string;
  task_name: string;
  action: 'update' | 'pause' | 'resume' | 'delete' | string;
  summary: string | null;
  enabled: boolean;
  before_when: string;
  before_instructions: string;
  before_folder: string | null;
  name: string | null;
  instructions: string | null;
  folder: string | null;
  when: string | null;
  next_runs: string[];
  problems: string[];
}

/** The change card's title and its Approve button, by action. */
export function changeLabels(action: string): { title: string; approve: string } {
  switch (action) {
    case 'pause':
      return { title: 'Pause scheduled task', approve: 'Approve and pause' };
    case 'resume':
      return { title: 'Resume scheduled task', approve: 'Approve and resume' };
    case 'delete':
      return { title: 'Delete scheduled task', approve: 'Approve and delete' };
    default:
      return { title: 'Change scheduled task', approve: 'Approve the change' };
  }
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
