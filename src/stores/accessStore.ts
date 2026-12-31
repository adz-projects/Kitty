import { create } from 'zustand';
import { ipc } from '@/lib/ipc';
import type { SessionAccess } from '@/lib/types';

/** The chat not started yet, which will be on the default setup. */
const NEW_CHAT = '';

interface AccessState {
  /** What limits each chat this window has shown, as last read. */
  bySession: Record<string, SessionAccess>;
  /** Read it again; `null` for a chat not started yet. */
  refresh: (sessionId: string | null) => Promise<void>;
  /** Give a chat full access, or take it back. Throws when the engine could
      not be told, with the shown state put right again. */
  setFull: (sessionId: string, full: boolean) => Promise<void>;
}

/** Per-chat access: the ⋯ menu's switch, the badge that says it is on, and
    whether the folder controls work. The engine session holds the state. */
export const useAccessStore = create<AccessState>((set, get) => ({
  bySession: {},
  refresh: async (sessionId) => {
    try {
      const access = await ipc.getSessionAccess(sessionId);
      set((s) => ({ bySession: { ...s.bySession, [sessionId ?? NEW_CHAT]: access } }));
    } catch {
      // Unknown: the controls stay as they were, and the engine decides.
    }
  },
  setFull: async (sessionId, full) => {
    try {
      await ipc.setSessionFullAccess(sessionId, full);
    } finally {
      await get().refresh(sessionId);
    }
  },
}));

/** Whether a chat (`null`: one not started yet) may be pointed at another
    folder. Assumed so until known: the attempt is refused with a reason. */
export const mayUseFolders = (
  state: Pick<AccessState, 'bySession'>,
  sessionId: string | null
): boolean => state.bySession[sessionId ?? NEW_CHAT]?.working_folder ?? true;
