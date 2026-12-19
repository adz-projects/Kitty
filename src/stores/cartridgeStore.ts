import { create } from 'zustand';
import { ipc, onCartridgeProgress, onConfigChanged } from '@/lib/ipc';
import {
  isLiveRun,
  upsertRun,
  type CartridgeInfo,
  type CartridgeRun,
  type CartridgeRunStatus,
} from '@/lib/cartridges';

/** What starting a run sends, besides the chat. */
export interface CartridgeStart {
  command: string;
  text: string;
  documents?: { label: string; content: string; pinned?: boolean }[];
  attached_paths?: string[];
  variant?: string | null;
}

interface CartridgeState {
  /** The engine's commands; empty until it has answered. */
  catalog: CartridgeInfo[];
  /** Runs this window has heard about, newest first. */
  runs: CartridgeRun[];
  /** Finished runs whose deliverable this window has reloaded its chat for. */
  reloaded: string[];
  /** Whether a Brave key is set: the card's notice for web runs. */
  braveConfigured: boolean | null;
  init: () => Promise<void>;
  loadCatalog: () => Promise<void>;
  /** Load a chat's runs (on opening it). */
  loadForSession: (sessionId: string) => Promise<void>;
  start: (sessionId: string, args: CartridgeStart) => Promise<CartridgeRun>;
  rerun: (runId: string, variant?: string | null) => Promise<CartridgeRun>;
  cancel: (runId: string) => Promise<void>;
  markReloaded: (runId: string) => void;
}

let subscribed = false;
let catalogLoading: Promise<void> | null = null;

type SetState = (fn: (s: CartridgeState) => Partial<CartridgeState>) => void;

/** Follow the engine's run reports, and refetch the catalog when the
    configuration changes (a registered cartridge, the web tools, a Brave
    key). */
async function subscribe(set: SetState, get: () => CartridgeState): Promise<void> {
  await onCartridgeProgress((e) => {
    // A report without its run (never sent by the engine today) still
    // moves the status on.
    const run: CartridgeRun = e.run ?? {
      id: e.run_id,
      session_id: e.session_id ?? '',
      status: e.status as CartridgeRunStatus,
      cartridge: { id: '', version: '', command: '' },
      variant: '',
      request: '',
      stages: [],
    };
    set((s) => ({ runs: upsertRun(s.runs, { ...run, current: run.current ?? null }) }));
  });
  await onConfigChanged(() => {
    catalogLoading = null;
    void get().loadCatalog();
  });
}

export const useCartridgeStore = create<CartridgeState>((set, get) => ({
  catalog: [],
  runs: [],
  reloaded: [],
  braveConfigured: null,

  init: async () => {
    if (subscribed) return;
    subscribed = true;
    void get().loadCatalog();
    try {
      await subscribe(set, get);
    } catch (e) {
      subscribed = false;
      console.warn('cartridge events unavailable', e);
    }
  },

  loadCatalog: () => {
    if (catalogLoading) return catalogLoading;
    catalogLoading = (async () => {
      try {
        const [catalog, brave] = await Promise.all([
          ipc.listCartridges(),
          ipc.getBraveMcpSearchStatus().catch(() => null),
        ]);
        set({
          catalog: catalog ?? [],
          braveConfigured: brave ? brave.enabled && brave.configured : null,
        });
      } catch (e) {
        // The engine may not be up yet: the composer asks again later.
        console.warn('listCartridges failed', e);
        catalogLoading = null;
      }
    })();
    return catalogLoading;
  },

  loadForSession: async (sessionId) => {
    try {
      const runs = await ipc.listCartridgeRuns(sessionId);
      // Opening the chat already shows every deliverable posted so far.
      const done = runs.filter((r) => !isLiveRun(r.status)).map((r) => r.id);
      set((s) => ({
        runs: runs.reduceRight(upsertRun, s.runs),
        reloaded: Array.from(new Set([...s.reloaded, ...done])),
      }));
    } catch (e) {
      console.warn('listCartridgeRuns failed', e);
    }
  },

  start: async (sessionId, args) => {
    const run = await ipc.startCartridge(sessionId, args);
    set((s) => ({ runs: upsertRun(s.runs, run) }));
    return run;
  },

  rerun: async (runId, variant) => {
    const run = await ipc.rerunCartridge(runId, variant);
    set((s) => ({ runs: upsertRun(s.runs, run) }));
    return run;
  },

  cancel: async (runId) => {
    try {
      const run = await ipc.cancelCartridgeRun(runId);
      set((s) => ({ runs: upsertRun(s.runs, run) }));
    } catch (e) {
      console.warn('cancelCartridgeRun failed', e);
    }
  },

  markReloaded: (runId) => {
    if (get().reloaded.includes(runId)) return;
    set((s) => ({ reloaded: [...s.reloaded, runId] }));
  },
}));
