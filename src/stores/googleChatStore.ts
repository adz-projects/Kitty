import { create } from 'zustand';
import { ipc } from '@/lib/ipc';
import type { GoogleChatAccount } from '@/lib/google';

interface GoogleChatState {
  /** The Google accounts each chat's provider may use, as last read. */
  bySession: Record<string, GoogleChatAccount[]>;
  refresh: (sessionId: string) => Promise<void>;
}

/** The latest read of each chat: an earlier one may answer after it. */
const latest = new Map<string, number>();

/** Which Google accounts a chat may use: the ⋯ menu's line, and the mark
    beside the model's name when the chat is kept from some. Read when a chat
    opens rather than when its menu does, so the menu opens at its full size.
    The engine session holds the choice. */
export const useGoogleChatStore = create<GoogleChatState>((set) => ({
  bySession: {},
  refresh: async (sessionId) => {
    const turn = (latest.get(sessionId) ?? 0) + 1;
    latest.set(sessionId, turn);
    try {
      const accounts = await ipc.googleChatAccounts(sessionId);
      if (latest.get(sessionId) !== turn) return;
      set((s) => ({ bySession: { ...s.bySession, [sessionId]: accounts } }));
    } catch {
      // Not known: what was last read stays, and the engine keeps to the limits.
    }
  },
}));
