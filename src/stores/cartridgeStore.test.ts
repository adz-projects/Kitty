import { beforeEach, describe, expect, it, vi } from 'vitest';
import type { CartridgeRun } from '@/lib/cartridges';

let progress: ((e: unknown) => void) | null = null;
let configChanged: (() => void) | null = null;

vi.mock('@/lib/ipc', () => ({
  ipc: {
    listCartridges: vi.fn(),
    getBraveMcpSearchStatus: vi.fn(),
    listCartridgeRuns: vi.fn(),
    startCartridge: vi.fn(),
    rerunCartridge: vi.fn(),
    cancelCartridgeRun: vi.fn(),
  },
  onCartridgeProgress: vi.fn((cb: (e: unknown) => void) => {
    progress = cb;
    return Promise.resolve(() => {});
  }),
  onConfigChanged: vi.fn((cb: () => void) => {
    configChanged = cb;
    return Promise.resolve(() => {});
  }),
}));

const { ipc } = await import('@/lib/ipc');
const { useCartridgeStore } = await import('./cartridgeStore');
const { CATALOG } = await import('@/lib/cartridges.fixture');

function run(over: Partial<CartridgeRun> = {}): CartridgeRun {
  return {
    id: 'r1',
    session_id: 's1',
    status: 'running',
    cartridge: { id: 'critique', version: '0.3.0', command: 'critique' },
    variant: 'default',
    request: 'q',
    stages: [{ id: 'oneshot', status: 'running' }],
    ...over,
  };
}

const flush = () => new Promise((r) => setTimeout(r, 0));

describe('cartridgeStore', () => {
  beforeEach(() => {
    useCartridgeStore.setState({ catalog: [], runs: [], reloaded: [], braveConfigured: null });
    vi.mocked(ipc.listCartridges).mockResolvedValue(CATALOG);
    vi.mocked(ipc.getBraveMcpSearchStatus).mockResolvedValue({ enabled: true, configured: false });
  });

  it('loads the catalog, follows run reports and refetches on a config change', async () => {
    await useCartridgeStore.getState().init();
    await flush();
    expect(useCartridgeStore.getState().catalog).toEqual(CATALOG);
    expect(useCartridgeStore.getState().braveConfigured).toBe(false);

    progress?.({ run_id: 'r1', session_id: 's1', status: 'running', run: run() });
    progress?.({ run_id: 'r1', session_id: 's1', status: 'done', run: run({ status: 'done' }) });
    expect(useCartridgeStore.getState().runs).toHaveLength(1);
    expect(useCartridgeStore.getState().runs[0].status).toBe('done');
    expect(useCartridgeStore.getState().runs[0].current).toBeNull();

    vi.mocked(ipc.listCartridges).mockResolvedValue([CATALOG[1]]);
    configChanged?.();
    await flush();
    expect(useCartridgeStore.getState().catalog.map((c) => c.id)).toEqual(['deepresearch']);
  });

  it('treats a chat’s finished runs as already shown when it opens', async () => {
    vi.mocked(ipc.listCartridgeRuns).mockResolvedValue([
      run({ id: 'a', status: 'done' }),
      run({ id: 'b' }),
    ]);
    await useCartridgeStore.getState().loadForSession('s1');
    const s = useCartridgeStore.getState();
    expect(s.runs.map((r) => r.id).sort()).toEqual(['a', 'b']);
    expect(s.reloaded).toEqual(['a']);
  });

  it('records the runs it starts and reruns', async () => {
    vi.mocked(ipc.startCartridge).mockResolvedValue(run());
    await useCartridgeStore.getState().start('s1', { command: 'critique', text: '' });
    vi.mocked(ipc.rerunCartridge).mockResolvedValue(run({ id: 'r2', variant: 'factcheck' }));
    await useCartridgeStore.getState().rerun('r1', 'factcheck');
    expect(ipc.rerunCartridge).toHaveBeenCalledWith('r1', 'factcheck');
    expect(useCartridgeStore.getState().runs.map((r) => r.id)).toEqual(['r2', 'r1']);
  });

  it('marks a run reloaded once', () => {
    useCartridgeStore.getState().markReloaded('r1');
    useCartridgeStore.getState().markReloaded('r1');
    expect(useCartridgeStore.getState().reloaded).toEqual(['r1']);
  });
});
