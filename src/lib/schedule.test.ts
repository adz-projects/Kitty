import { describe, expect, it } from 'vitest';
import { changeLabels, defaultSetup, parseScheduleCommand, problemsNote } from './schedule';

describe('parseScheduleCommand', () => {
  it('takes what follows the command', () => {
    expect(parseScheduleCommand('/schedule every Friday at noon, sort my downloads')).toBe(
      'every Friday at noon, sort my downloads'
    );
    expect(parseScheduleCommand('  /schedule\nnext Monday at 7am  ')).toBe('next Monday at 7am');
  });

  it('is empty for the bare command and null for anything else', () => {
    expect(parseScheduleCommand('/schedule')).toBe('');
    expect(parseScheduleCommand('/scheduled tasks')).toBeNull();
    expect(parseScheduleCommand('please /schedule this')).toBeNull();
  });
});

describe('defaultSetup', () => {
  it("uses the chat's setup only when it is usable", () => {
    expect(defaultSetup('a', ['a', 'b'])).toBe('a');
    expect(defaultSetup('gone', ['a'])).toBe('');
    expect(defaultSetup(null, ['a'])).toBe('');
  });
});

describe('problemsNote', () => {
  it('asks for the problems to be fixed', () => {
    expect(problemsNote([])).toBe('');
    expect(problemsNote(['It has no name.', 'It is in the past.'])).toBe(
      'Please fix: It has no name. It is in the past.'
    );
  });
});

describe('changeLabels', () => {
  it('names each kind of change', () => {
    expect(changeLabels('pause').approve).toBe('Approve and pause');
    expect(changeLabels('resume').title).toBe('Resume scheduled task');
    expect(changeLabels('delete').approve).toBe('Approve and delete');
    expect(changeLabels('update').title).toBe('Change scheduled task');
    expect(changeLabels('').approve).toBe('Approve the change');
  });
});
