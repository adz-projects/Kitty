import { describe, it, expect, vi, beforeEach } from 'vitest';
import type { ProviderView, SessionInfo } from '@/lib/types';
import type { Message } from './chatStore';

// Store-action tests for the WS8 chat-layer guards. chatStore calls ipc only
// inside actions (its `bindEvents`/subscription surface is never touched
// here), so a small, fully-mocked ipc is enough to exercise the actions.
vi.mock('@/lib/ipc', () => ({
  ipc: {
    newSession: vi.fn(),
    listProviders: vi.fn(),
    sendPrompt: vi.fn(),
    bindWindowSession: vi.fn(),
    deleteSession: vi.fn(),
    loadSession: vi.fn(),
    isSessionBusy: vi.fn(),
    setSessionProvider: vi.fn(),
    cancelPrompt: vi.fn(),
    readFileAny: vi.fn(),
    startCartridge: vi.fn(),
  },
}));

const { ipc } = await import('@/lib/ipc');
const { useChatStore } = await import('./chatStore');
const { useCartridgeStore } = await import('./cartridgeStore');

const info = (sessionId: string, cwd = '/c'): SessionInfo => ({
  session_id: sessionId,
  cwd,
  thinking_effort: null,
  is_default_folder: true,
  provider_id: null,
  model_id: null,
});

beforeEach(() => {
  vi.clearAllMocks();
  useChatStore.setState({
    sessionId: null,
    cwd: null,
    chatDir: null,
    sessionEpoch: 0,
    backgroundSession: null,
    backgroundTurnToast: null,
    title: null,
    thinkingEffort: null,
    creatingSession: false,
    messages: [],
    droppedFiles: [],
    attachments: [],
    pendingImages: [],
    pendingAttachments: [],
    busy: false,
    sessionProviderId: null,
    sessionModelId: null,
    sessionConcluded: false,
    replaying: false,
    error: null,
    errorType: null,
    providerTier: null,
    providerHost: null,
    providerOffline: false,
    checkingConnection: false,
    isTrusted: false,
    model: 'test-model',
    providerName: null,
    warning: null,
    compactionNotice: null,
    stopPhase: null,
    abandonedSession: null,
    loopSuspected: false,
  });
  vi.mocked(ipc.newSession).mockResolvedValue(info('s1'));
  vi.mocked(ipc.listProviders).mockResolvedValue([]);
  vi.mocked(ipc.sendPrompt).mockResolvedValue(undefined);
  vi.mocked(ipc.bindWindowSession).mockRejectedValue(new Error('best-effort'));
  vi.mocked(ipc.isSessionBusy).mockResolvedValue(false);
});

describe('chatStore send in-flight guard', () => {
  it('does not double-submit when send() is called twice in the same tick', async () => {
    const store = useChatStore.getState();
    const p1 = store.send('hello');
    const p2 = store.send('hello'); // same tick, before any await resolves
    await Promise.all([p1, p2]);

    expect(ipc.sendPrompt).toHaveBeenCalledTimes(1);
    // ipc.sendPrompt(sessionId, text, images?, attachedPaths?, documents?, debate) —
    // all undefined here since this test attaches nothing, and not a debate.
    expect(ipc.sendPrompt).toHaveBeenCalledWith(
      's1',
      'hello',
      undefined,
      undefined,
      undefined,
      false,
      false,
      false,
      false
    );
  });

  it('releases the guard so a subsequent turn can send after the first settles', async () => {
    await useChatStore.getState().send('first');
    // A real completion event would clear busy; simulate it so the second
    // send here isn't legitimately blocked by the *busy* gate (the guard must
    // have already been released in the finally).
    useChatStore.setState({ busy: false, messages: [] });
    await useChatStore.getState().send('second');

    expect(ipc.sendPrompt).toHaveBeenCalledTimes(2);
  });
});

describe('chatStore refreshProvider failure reset', () => {
  it('clears a stale isTrusted so the untrusted-provider warning still fires', async () => {
    useChatStore.setState({
      isTrusted: true,
      providerTier: 'remote',
      model: 'm',
      providerName: 'x',
    });
    vi.mocked(ipc.listProviders).mockRejectedValue(new Error('down'));

    await useChatStore.getState().refreshProvider();

    const s = useChatStore.getState();
    expect(s.isTrusted).toBe(false);
    expect(s.providerTier).toBe(null);
    expect(s.model).toBe(null);
  });
});

describe('chatStore forceStop', () => {
  it('releases the composer for the abandoned turn', () => {
    useChatStore.setState({ sessionId: 's1', busy: true, stopPhase: 'forceable' });

    useChatStore.getState().forceStop();

    const s = useChatStore.getState();
    expect(s.busy).toBe(false);
    expect(s.abandonedSession).toBe('s1');
  });
});

describe('chatStore session epoch', () => {
  it('newSession bumps the epoch and clears replaying (New Chat mid-replay)', async () => {
    useChatStore.setState({
      sessionId: 'old',
      cwd: '/old',
      busy: true,
      replaying: true,
      sessionEpoch: 5,
    });

    await useChatStore.getState().newSession();

    const s = useChatStore.getState();
    expect(s.sessionEpoch).toBe(6);
    expect(s.replaying).toBe(false);
    expect(s.sessionId).toBe('s1');
    // The busy session we left is remembered as a background turn.
    expect(s.backgroundSession).toEqual({ sessionId: 'old', cwd: '/old', title: null });
  });

  it('a stale loadSession replay cannot clobber a turn started after New Chat', async () => {
    let resolveLoad!: (v: SessionInfo) => void;
    vi.mocked(ipc.loadSession).mockImplementation(
      () => new Promise<SessionInfo>((res) => (resolveLoad = res))
    );

    // User opens session A (replay hangs open)…
    const loadP = useChatStore.getState().loadSession('A', '/a');
    expect(useChatStore.getState().sessionId).toBe('A');
    const epochA = useChatStore.getState().sessionEpoch;
    // Let the load get as far as the hung replay IPC — after that point every
    // post-await set in loadSession is epoch-guarded, so a New Chat landing
    // now is exactly the race this test exists for.
    await vi.waitFor(() => expect(ipc.loadSession).toHaveBeenCalled());

    // …then clicks New Chat and immediately sends, so the new session is busy.
    await useChatStore.getState().newSession();
    expect(useChatStore.getState().sessionEpoch).toBe(epochA + 1);
    await useChatStore.getState().send('hi');
    expect(useChatStore.getState().busy).toBe(true);

    // The old replay finally completes…
    resolveLoad(info('A', '/a'));
    await loadP;

    const s = useChatStore.getState();
    // …and must NOT have flipped the still-active new turn back to idle.
    expect(s.sessionId).toBe('s1');
    expect(s.busy).toBe(true);
    expect(s.replaying).toBe(false);
  });
});

/** Regression: adoptSession's mid-turn handoff snapshot was gated on an epoch
    captured before loadSession — which itself bumps the epoch, so the gate
    could never pass and the snapshot (the in-progress turn's partial content)
    was silently dropped on every Expand-mid-stream. The gate is now session
    identity. */
describe('chatStore adoptSession handoff snapshot', () => {
  const snapshot: Message[] = [
    {
      id: 'm1',
      role: 'user',
      text: 'hi',
      reasoning: '',
      toolCalls: [],
      streaming: false,
      open: false,
    },
    {
      id: 'm2',
      role: 'assistant',
      text: 'partial answer…',
      reasoning: '',
      toolCalls: [],
      streaming: true,
      open: true,
    },
  ];
  const handoff = {
    session_id: 's1',
    cwd: '/c',
    messages: snapshot,
  };

  it('applies the mid-turn snapshot after the replay', async () => {
    vi.mocked(ipc.loadSession).mockResolvedValue(info('s1'));

    await useChatStore.getState().adoptSession(handoff);

    expect(useChatStore.getState().sessionId).toBe('s1');
    expect(useChatStore.getState().messages).toEqual(snapshot);
  });

  it('skips the snapshot when the window moved on to a new session mid-replay', async () => {
    let resolveLoad!: (v: SessionInfo) => void;
    vi.mocked(ipc.loadSession).mockImplementation(
      () => new Promise<SessionInfo>((res) => (resolveLoad = res))
    );

    const adoptP = useChatStore.getState().adoptSession({ ...handoff, session_id: 'A' });
    expect(useChatStore.getState().sessionId).toBe('A');
    // Let the adoption's replay actually start before the user moves on.
    await vi.waitFor(() => expect(ipc.loadSession).toHaveBeenCalled());

    // User clicks New Chat while the adoption replay is still in flight.
    await useChatStore.getState().newSession();
    resolveLoad(info('A', '/a'));
    await adoptP;

    const s = useChatStore.getState();
    expect(s.sessionId).toBe('s1');
    expect(s.messages).toEqual([]); // the stale snapshot must not land
  });
});

/** Regression: a provider with a blank `base_url` (the local provider ships
    `''`) made `new URL('')` throw inside refreshProvider, dropping the whole
    derivation into the failure shape (model: null, providerHasTools: true,
    providerSupportsVision: false) even though listProviders succeeded. */
describe('chatStore refreshProvider malformed base_url', () => {
  const localProvider: ProviderView = {
    id: 'p1',
    name: 'Local',
    provider_type: 'local',
    base_url: '',
    models: ['local-model'],
    enabled_models: [],
    model_ids: {},
    vision_models: [],
    context_lengths: {},
    info: {
      provider_id: 'p1',
      provider_name: 'Local',
      provider_type: 'openrouter',
      model: 'm',
      card_id: 'p1',
      name: 'm',
      enabled: true,
      vision: false,
      in_catalog: false,
      created: null,
      price_out_per_m: null,
      price_in_per_m: null,
      price_tier: null,
      intelligence: null,
      context_length: null,
    },
    is_trusted: true,
    temperature: null,
    top_p: null,
    top_k: null,
    min_p: null,
    presence_penalty: null,
    frequency_penalty: null,
    max_tokens: null,
    context_length: null,
    supports_vision: true,
    system_prompt: null,
    prompt_idle_timeout_secs: null,
    parallel_slots: null,
    created_at: '',
    setup: { id: 'p1', name: 'Test', provider_id: 'p1', model: 'm', created_at: '' },
    network_tier: 'local',
    has_secret: false,
    active: true,
    accepts_images: null,
    tools_supported: false,
    effort: {
      levels: [],
      can_disable: false,
      source: null,
      source_label: null,
      detected_at: null,
      detecting: false,
    },
  };

  it('derives everything but the host from a blank base_url', async () => {
    vi.mocked(ipc.listProviders).mockResolvedValue([localProvider]);

    await useChatStore.getState().refreshProvider();

    const s = useChatStore.getState();
    expect(s.providerHost).toBe(null); // the one underivable field
    expect(s.model).toBe('local-model');
    expect(s.providerHasTools).toBe(false); // what the card reports
    expect(s.providerSupportsVision).toBe(true);
    expect(s.providerTier).toBe('local');
    expect(s.providerName).toBe('Local');
  });
});

/** Regression: doSend read `droppedFiles` only AFTER ensureSession() — whose
    lazy newSession() optimistically wipes droppedFiles/attachments/
    pendingImages — so the first message of a fresh chat silently lost its
    dropped files, and pasted attachments were lost the same way. */
describe('chatStore first-send attachments survive session creation', () => {
  it('keeps dropped files on the first message of a fresh chat', async () => {
    useChatStore.setState({
      droppedFiles: [{ path: '/f/notes.txt', name: 'notes.txt', is_dir: false, exists: true }],
    });

    await useChatStore.getState().send('hello');

    expect(ipc.sendPrompt).toHaveBeenCalledTimes(1);
    // The typed text alone; the backend lays the paths out around it.
    const [, text, , paths] = vi.mocked(ipc.sendPrompt).mock.calls[0];
    expect(text).toBe('hello');
    expect(paths).toEqual(['/f/notes.txt']);
  });

  it('keeps pasted attachments when a first send lazily creates the session', async () => {
    useChatStore.setState({
      attachments: [{ id: 'a1', label: 'doc.txt', content: 'pasted contents' }],
    });

    await useChatStore.getState().send('go');

    expect(ipc.sendPrompt).toHaveBeenCalledTimes(1);
    const documents = vi.mocked(ipc.sendPrompt).mock.calls[0][4];
    expect(documents).toEqual([{ label: 'doc.txt', content: 'pasted contents', pinned: false }]);
  });

  it('carries the Remember-this pin on a pasted attachment', async () => {
    useChatStore.setState({
      attachments: [{ id: 'a1', label: 'doc.txt', content: 'keep me', pinned: true }],
    });

    await useChatStore.getState().send('go');

    const documents = vi.mocked(ipc.sendPrompt).mock.calls[0][4];
    expect(documents).toEqual([{ label: 'doc.txt', content: 'keep me', pinned: true }]);
  });
});

describe('chatStore /debate', () => {
  it('sends a debate turn with the flag and a debate chip on the bubble', async () => {
    await useChatStore.getState().send('three faculty, three rounds', { debate: true });
    expect(ipc.sendPrompt).toHaveBeenCalledWith(
      's1',
      'three faculty, three rounds',
      undefined,
      undefined,
      undefined,
      true,
      false,
      false,
      false
    );
    const bubble = useChatStore.getState().messages.find((m) => m.role === 'user');
    expect(bubble?.attachedFiles).toEqual([{ name: 'Debate brief', kind: 'debate' }]);
  });

  it('sends a bare /debate, which an ordinary empty message would not', async () => {
    await useChatStore.getState().send('', { debate: true });
    expect(ipc.sendPrompt).toHaveBeenCalledTimes(1);
    expect(useChatStore.getState().messages[0].text).toBe('/debate');
    await useChatStore.getState().send('');
    expect(ipc.sendPrompt).toHaveBeenCalledTimes(1);
  });
});

describe('chatStore cartridge commands', () => {
  const run = {
    id: 'r1',
    session_id: 's1',
    status: 'running' as const,
    cartridge: { id: 'critique', version: '0.3.0', command: 'critique' },
    variant: 'default',
    request: 'r',
    stages: [],
  };

  beforeEach(() => {
    useCartridgeStore.setState({ runs: [] });
    vi.mocked(ipc.startCartridge).mockReset();
    vi.mocked(ipc.sendPrompt).mockClear();
  });

  it('starts a run with the attachments instead of a turn', async () => {
    vi.mocked(ipc.startCartridge).mockResolvedValue(run);
    useChatStore.setState({
      sessionId: 's1',
      cwd: 'C:/c',
      busy: false,
      messages: [],
      attachments: [{ id: 'a', label: 'draft.md', content: 'Text' }],
    });
    await useChatStore.getState().send('fact-check it', { cartridge: 'critique' });
    expect(ipc.sendPrompt).not.toHaveBeenCalled();
    expect(ipc.startCartridge).toHaveBeenCalledWith('s1', {
      command: 'critique',
      text: 'fact-check it',
      documents: [{ label: 'draft.md', content: 'Text', pinned: false }],
      attached_paths: [],
    });
    const s = useChatStore.getState();
    expect(s.busy).toBe(false);
    expect(s.attachments).toEqual([]);
    expect(s.messages[0]).toMatchObject({
      role: 'user',
      text: '/critique fact-check it',
      attachedFiles: [{ name: 'draft.md', kind: 'document' }],
    });
    expect(useCartridgeStore.getState().runs).toEqual([run]);
  });

  it('takes the request back out when the engine refuses it', async () => {
    vi.mocked(ipc.startCartridge).mockRejectedValue('Paste or attach the draft.');
    useChatStore.setState({ sessionId: 's1', cwd: 'C:/c', busy: false, messages: [] });
    await useChatStore.getState().send('please', { cartridge: 'critique' });
    const s = useChatStore.getState();
    expect(s.messages).toEqual([]);
    expect(s.error).toBe('Paste or attach the draft.');
  });

  it('sends nothing with nothing to work on, or while a run is going', async () => {
    useChatStore.setState({ sessionId: 's1', cwd: 'C:/c', busy: false, messages: [] });
    await useChatStore.getState().send('', { cartridge: 'deepresearch' });
    expect(ipc.startCartridge).not.toHaveBeenCalled();

    useCartridgeStore.setState({ runs: [run] });
    await useChatStore.getState().send('hello');
    expect(ipc.sendPrompt).not.toHaveBeenCalled();
  });
});
