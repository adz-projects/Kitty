import { beforeEach, describe, expect, it, vi } from 'vitest';

const saved = { value: null as unknown };
const setResumeState = vi.fn().mockResolvedValue(undefined);
let onDeleted: (id: string) => void = () => {};
vi.mock('./ipc', () => ({
  ipc: { getResumeState: () => Promise.resolve(saved.value), setResumeState },
  onSessionDeleted: (cb: (id: string) => void) => {
    onDeleted = cb;
    return Promise.resolve(() => {});
  },
  onSessionsCleared: () => Promise.resolve(() => {}),
}));

type Chat = Record<string, unknown> & { loadSession: ReturnType<typeof vi.fn> };
const loadSession = vi.fn();
const blank = () => ({
  sessionId: null,
  cwd: null,
  title: null,
  messages: [],
  replaying: false,
  creatingSession: false,
  spectating: null,
  sessionProviderId: null,
  sessionModelId: null,
  error: null,
  refreshProvider: vi.fn(),
  loadSession,
});
async function fresh(file: unknown) {
  vi.resetModules();
  vi.clearAllMocks();
  saved.value = file;
  // A store of its own, or an earlier test's subscription would still answer.
  vi.doMock('@/stores/chatStore', async () => {
    const { create } = await import('zustand');
    return { useChatStore: create(() => blank()) };
  });
  const resume = await import('./resume');
  const { useChatStore } = await import('@/stores/chatStore');
  const chat = useChatStore as unknown as {
    getState: () => Chat;
    setState: (p: Record<string, unknown>) => void;
  };
  return { ...resume, chat };
}
/** What the last save wrote, once the pending one is through. */
async function written() {
  await vi.advanceTimersByTimeAsync(1000);
  return setResumeState.mock.lastCall?.[0] as {
    chat: { id: string } | null;
    drafts: Record<string, string>;
  };
}
const last = { id: 's1', cwd: '/c', title: 'Trip', providerId: 'p', modelId: 'm' };

beforeEach(() => void vi.useFakeTimers());

describe('parseResume and withDraft', () => {
  it('takes any file for what it is worth', async () => {
    const { parseResume } = await fresh(null);
    expect(parseResume(null)).toEqual({ chat: null, drafts: {} });
    expect(parseResume({ chat: { id: 3 }, drafts: { a: 1, b: 'x', c: '' } })).toEqual({
      chat: null,
      drafts: { b: 'x' },
    });
    expect(parseResume({ chat: last }).chat).toEqual(last);
  });

  it('drops an emptied draft and the oldest beyond the limit', async () => {
    const { withDraft } = await fresh(null);
    expect(withDraft({ a: 'x' }, 'a', '')).toEqual({});
    let d: Record<string, string> = {};
    for (let i = 0; i < 35; i++) d = withDraft(d, `k${i}`, 'x');
    expect(Object.keys(d)).toHaveLength(30);
    expect(d.k0).toBeUndefined();
    expect(d.k34).toBe('x');
  });
});

describe('restoring the last chat', () => {
  it('shows it as loading at once and opens it when the engine is up', async () => {
    const r = await fresh({ chat: last, drafts: { s1: 'half a thou' } });
    await r.startResume();
    expect(r.chat.getState()).toMatchObject({ replaying: true, title: 'Trip', sessionId: null });
    expect(r.draftFor(r.draftKey(null, r.useResumeStore.getState().restoring))).toBe('half a thou');
    loadSession.mockImplementation((id: string) => {
      r.chat.setState({ sessionId: id, replaying: true });
      r.chat.setState({ messages: [{}], replaying: false });
      return Promise.resolve();
    });
    await r.finishRestore();
    expect(loadSession).toHaveBeenCalledWith('s1', '/c', 'Trip', 'p', 'm');
    expect(r.useResumeStore.getState().restoring).toBeNull();
    expect(r.draftFor('s1')).toBe('half a thou');
  });

  it('gives way to a share or a chat picked meanwhile', async () => {
    const r = await fresh({ chat: last });
    await r.startResume();
    r.chat.setState({ sessionId: null, replaying: false, creatingSession: true, title: null });
    r.chat.setState({ sessionId: 'shared', creatingSession: false });
    await r.finishRestore();
    expect(loadSession).not.toHaveBeenCalled();
    expect((await written()).chat?.id).toBe('shared');
  });

  it('opens a new chat when the last one is gone, keeping what was typed', async () => {
    const r = await fresh({ chat: last, drafts: { s1: 'typed' } });
    await r.startResume();
    loadSession.mockImplementation((id: string) => {
      r.chat.setState({ sessionId: id, replaying: true });
      r.chat.setState({ replaying: false, error: 'not found' });
      return Promise.resolve();
    });
    await r.finishRestore();
    expect(r.chat.getState()).toMatchObject({ sessionId: null, error: null });
    expect(await written()).toEqual({ chat: null, drafts: { new: 'typed' } });
  });

  it('starts on a new chat when that is where the user was', async () => {
    const r = await fresh({ chat: null, drafts: {} });
    await r.startResume();
    expect(r.useResumeStore.getState()).toEqual({ loaded: true, restoring: null });
    expect(r.chat.getState().replaying).toBe(false);
  });
});

describe('drafts', () => {
  it('go along when a new chat gets its id, and not when another is opened', async () => {
    const r = await fresh(null);
    await r.startResume();
    r.rememberDraft('new', 'about this file');
    r.chat.setState({ sessionId: 'a' });
    expect(r.draftFor('a')).toBe('about this file');
    expect(r.draftFor('new')).toBe('');

    r.chat.setState({ sessionId: null });
    r.rememberDraft('new', 'something else');
    r.chat.setState({ sessionId: 'b', replaying: true });
    expect(r.draftFor('b')).toBe('');
    expect(r.draftFor('new')).toBe('something else');
    expect(r.draftFor('a')).toBe('about this file');
  });

  it('are forgotten with a deleted chat', async () => {
    const r = await fresh({ chat: last, drafts: { s1: 'x', s2: 'y' } });
    await r.startResume();
    onDeleted('s1');
    expect(await written()).toEqual({ chat: null, drafts: { s2: 'y' } });
  });

  it('leave the open chat alone while a specialist is watched', async () => {
    const r = await fresh(null);
    await r.startResume();
    r.chat.setState({ sessionId: 'a' });
    r.chat.setState({ sessionId: 'child', spectating: 'critic', replaying: true });
    expect((await written()).chat?.id).toBe('a');
  });
});
