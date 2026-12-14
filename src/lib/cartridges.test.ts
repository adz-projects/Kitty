import { describe, expect, it } from 'vitest';
import {
  cartridgeHint,
  cartridgeSlashCommands,
  formatDuration,
  hasLiveRun,
  isStalled,
  otherVariants,
  parseCartridgeCommand,
  runDelivering,
  runForSession,
  runStatusLine,
  stageLabel,
  STALL_MS,
  upsertRun,
  usesWebSearch,
  type CartridgeRun,
} from './cartridges';
import { CATALOG, CRITIQUE, DEEP_RESEARCH } from './cartridges.fixture';

function run(over: Partial<CartridgeRun> = {}): CartridgeRun {
  return {
    id: 'r1',
    session_id: 's1',
    status: 'running',
    cartridge: { id: 'deepresearch', version: '0.4.0', command: 'deepresearch' },
    variant: 'multishot',
    request: 'q',
    stages: [
      { id: 'wave1', status: 'done' },
      { id: 'wave2', status: 'running' },
      { id: 'write', status: 'pending' },
    ],
    ...over,
  };
}

describe('the command list', () => {
  it('offers every cartridge the app has not replaced', () => {
    const shadowed = { ...CRITIQUE, shadowed: true };
    expect(cartridgeSlashCommands([shadowed, DEEP_RESEARCH]).map((c) => c.name)).toEqual([
      'deepresearch',
    ]);
    expect(cartridgeSlashCommands(CATALOG)[0]).toMatchObject({
      name: 'critique',
      args: CRITIQUE.command.hint,
      takesText: true,
    });
  });

  it('parses a whole command word, case aside', () => {
    expect(parseCartridgeCommand('/critique fact-check it', CATALOG)).toEqual({
      cartridge: CRITIQUE,
      text: 'fact-check it',
    });
    expect(parseCartridgeCommand('  /DeepResearch\nwhy? ', CATALOG)?.text).toBe('why?');
    expect(parseCartridgeCommand('/critique', CATALOG)?.text).toBe('');
    expect(parseCartridgeCommand('/critiques', CATALOG)).toBeNull();
    expect(parseCartridgeCommand('please /critique', CATALOG)).toBeNull();
    expect(parseCartridgeCommand('/critique', [])).toBeNull();
  });

  it('hints at what the command takes and how to ask for the other variant', () => {
    const hint = cartridgeHint(CRITIQUE);
    expect(hint).toContain('Attach or paste the draft.');
    expect(hint).toContain('“fact-check”');
    expect(cartridgeHint(DEEP_RESEARCH)).toContain('“multishot”');
    expect(cartridgeHint(DEEP_RESEARCH)).not.toContain('draft');
  });
});

describe('a run', () => {
  it('shows the chat its live run, else its newest', () => {
    const done = run({ id: 'old', status: 'done' });
    const live = run({ id: 'new' });
    expect(runForSession([done, live], 's1')?.id).toBe('new');
    expect(runForSession([done], 's1')?.id).toBe('old');
    expect(runForSession([done], 's2')).toBeNull();
    expect(runForSession([done], null)).toBeNull();
    expect(hasLiveRun([done, live], 's1')).toBe(true);
    expect(hasLiveRun([done], 's1')).toBe(false);
  });

  it('merges an update by id, a new run first', () => {
    const a = run({ id: 'a' });
    const b = run({ id: 'b' });
    const list = upsertRun([a], b);
    expect(list.map((r) => r.id)).toEqual(['b', 'a']);
    expect(upsertRun(list, { ...a, status: 'done' })[1].status).toBe('done');
  });

  it('knows the variants it could run again as, and whether it searches', () => {
    expect(otherVariants(run(), CATALOG)).toEqual(['oneshot']);
    expect(
      otherVariants(run({ variants: ['oneshot', 'multishot'], variant: 'oneshot' }), [])
    ).toEqual(['multishot']);
    expect(usesWebSearch(run(), CATALOG)).toBe(true);
    const critique = run({
      cartridge: { id: 'critique', version: '0.3.0', command: 'critique' },
      variant: 'default',
    });
    expect(usesWebSearch(critique, CATALOG)).toBe(false);
    expect(usesWebSearch({ ...critique, variant: 'factcheck' }, CATALOG)).toBe(true);
  });

  it('finds the run whose deliverable an answer is', () => {
    const done = run({ status: 'done', deliverable: 'The report.\n' });
    expect(runDelivering([done], 'The report.')?.id).toBe('r1');
    expect(runDelivering([done], 'Something else')).toBeNull();
    expect(runDelivering([{ ...done, status: 'failed' }], 'The report.')).toBeNull();
    expect(runDelivering([done], '  ')).toBeNull();
  });

  it('is stalled only while live and silent past the threshold', () => {
    const now = 1_000_000;
    const current = {
      stage: 'wave2',
      session_id: 'c',
      step: 1,
      tool_calls: 0,
      tools: [],
      text: '',
      started_ms: now - STALL_MS - 5000,
      last_activity_ms: now - STALL_MS - 1,
    };
    expect(isStalled(run({ current }), now)).toBe(true);
    expect(isStalled(run({ current: { ...current, last_activity_ms: now } }), now)).toBe(false);
    expect(isStalled(run({ current, status: 'done' }), now)).toBe(false);
  });

  it('says where it is in a line', () => {
    const current = {
      stage: 'wave2',
      session_id: 'c',
      step: 2,
      tool_calls: 3,
      tools: [{ call_id: '1', name: 'lean_web_search', status: 'running' }],
      text: '',
      started_ms: 0,
      last_activity_ms: 0,
    };
    expect(runStatusLine(run({ current }))).toBe('Wave 2 (2 of 3): lean_web_search');
    expect(runStatusLine(run({ current: { ...current, tools: [], text: 'So' } }))).toBe(
      'Wave 2 (2 of 3): writing'
    );
    expect(runStatusLine(run())).toBe('Starting…');
    expect(runStatusLine(run({ status: 'done', output_path: 'C:/o.md' }))).toBe(
      'Done. Saved to C:/o.md'
    );
    expect(runStatusLine(run({ status: 'failed', error: 'timed out' }))).toBe('Failed: timed out');
  });

  it('labels stages and durations', () => {
    expect(stageLabel('wave1')).toBe('Wave 1');
    expect(stageLabel('oneshot')).toBe('Oneshot');
    expect(formatDuration(12_400)).toBe('12s');
    expect(formatDuration(185_000)).toBe('3m 05s');
    expect(formatDuration(3_720_000)).toBe('1h 02m');
  });
});
