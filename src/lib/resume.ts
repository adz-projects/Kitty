// Picking up where the user left off (Android): the chat that was open and what
// was typed but not sent. Android closes an app in the background whenever it
// wants the memory, and Kitty used to come back as a blank new chat with the
// unsent message gone. Saved to a small file by the Rust side
// (`commands/resume.rs`); chat history itself stays in the engine.
//
// The desktop keeps none of this: it can have several chat windows open, and
// nothing closes them behind the user's back.

import { create } from 'zustand';
import { ipc, onSessionDeleted, onSessionsCleared } from './ipc';
import { useChatStore } from '@/stores/chatStore';

/** The draft of a chat the engine hasn't created yet. */
const NEW_CHAT = 'new';
/** Older drafts than these go first. */
const MAX_DRAFTS = 30;
const SAVE_AFTER_MS = 400;

export interface LastChat {
  id: string;
  cwd: string;
  title: string | null;
  providerId: string | null;
  modelId: string | null;
}

export interface ResumeState {
  chat: LastChat | null;
  /** Unsent text by chat id, newest last. */
  drafts: Record<string, string>;
}

/** What the file holds, whatever wrote it. Pure. */
export function parseResume(raw: unknown): ResumeState {
  const o = (raw && typeof raw === 'object' ? raw : {}) as Record<string, unknown>;
  const text = (v: unknown) => (typeof v === 'string' ? v : null);
  const c = (o.chat && typeof o.chat === 'object' ? o.chat : null) as Record<
    string,
    unknown
  > | null;
  const id = c && text(c.id);
  const drafts = Object.entries(
    (o.drafts && typeof o.drafts === 'object' ? o.drafts : {}) as Record<string, unknown>
  ).filter((e): e is [string, string] => typeof e[1] === 'string' && e[1] !== '');
  return {
    chat:
      c && id
        ? {
            id,
            cwd: text(c.cwd) ?? '',
            title: text(c.title),
            providerId: text(c.providerId),
            modelId: text(c.modelId),
          }
        : null,
    drafts: Object.fromEntries(drafts),
  };
}

/** `drafts` with `text` as the newest one under `key` (or none, when empty). */
export function withDraft(
  drafts: Record<string, string>,
  key: string,
  text: string
): Record<string, string> {
  const others = Object.entries(drafts).filter(([k]) => k !== key);
  if (!text) return Object.fromEntries(others);
  const kept = others.slice(-(MAX_DRAFTS - 1));
  return Object.fromEntries([...kept, [key, text]]);
}

interface Resume {
  /** The saved state has been read; until then drafts are not looked up. */
  loaded: boolean;
  /** The chat being brought back, from launch until the engine has it. */
  restoring: LastChat | null;
}

export const useResumeStore = create<Resume>(() => ({ loaded: false, restoring: null }));

let state: ResumeState = { chat: null, drafts: {} };
let started: Promise<void> | null = null;
let timer: ReturnType<typeof setTimeout> | null = null;
let writing: Promise<void> = Promise.resolve();

function save() {
  if (timer) clearTimeout(timer);
  timer = null;
  const snapshot = state;
  // One at a time, so an older state can never land on top of a newer one.
  writing = writing.then(() => ipc.setResumeState(snapshot)).catch(() => {});
}

function saveSoon() {
  // Nothing before the saved state is read, or a launch would erase it.
  if (!useResumeStore.getState().loaded || timer) return;
  timer = setTimeout(save, SAVE_AFTER_MS);
}

/** Which draft the composer is showing: the open chat's, or the one being
    brought back's. */
export function draftKey(sessionId: string | null, restoring: LastChat | null): string {
  return sessionId ?? restoring?.id ?? NEW_CHAT;
}

export const draftFor = (key: string): string => state.drafts[key] ?? '';

export function rememberDraft(key: string, text: string) {
  if (draftFor(key) === text) return;
  state = { ...state, drafts: withDraft(state.drafts, key, text) };
  saveSoon();
}

function forgetChat(id: string) {
  state = {
    chat: state.chat?.id === id ? null : state.chat,
    drafts: withDraft(state.drafts, id, ''),
  };
  saveSoon();
}

/** Read what was saved and follow the open chat from then on. The last chat
    shows as loading at once; `finishRestore` opens it when the engine is up. */
export function startResume(): Promise<void> {
  started ??= start();
  return started;
}

async function start(): Promise<void> {
  useChatStore.subscribe((s, prev) => {
    // The last chat is back, or another one (or a new one) took its place.
    if (useResumeStore.getState().restoring && (s.sessionId || !s.replaying)) {
      useResumeStore.setState({ restoring: null });
    }
    const created = s.sessionId && !prev.sessionId && !s.replaying && !draftFor(s.sessionId);
    if (created && s.sessionId) {
      // The new chat got its id (its first message, or a file attached to
      // it): what is typed in it goes along.
      state = {
        ...state,
        drafts: withDraft(withDraft(state.drafts, NEW_CHAT, ''), s.sessionId, draftFor(NEW_CHAT)),
      };
    }
    if (
      s.sessionId === prev.sessionId &&
      s.title === prev.title &&
      s.cwd === prev.cwd &&
      s.sessionProviderId === prev.sessionProviderId &&
      s.sessionModelId === prev.sessionModelId
    )
      return;
    // Watching a specialist is a visit, not the chat the user is in; and until
    // the last chat is back, it is still the last chat.
    if (s.spectating || (s.replaying && !s.sessionId)) return;
    state = {
      ...state,
      chat: s.sessionId
        ? {
            id: s.sessionId,
            cwd: s.cwd ?? '',
            title: s.title,
            providerId: s.sessionProviderId,
            modelId: s.sessionModelId,
          }
        : null,
    };
    saveSoon();
  });
  // On the way to the background: the process may not get another chance.
  document.addEventListener('visibilitychange', () => {
    if (document.hidden && timer) save();
  });
  void onSessionDeleted(forgetChat);
  void onSessionsCleared(() => {
    const unsent = draftFor(NEW_CHAT);
    state = { chat: null, drafts: unsent ? { [NEW_CHAT]: unsent } : {} };
    saveSoon();
  });

  const saved = parseResume(await ipc.getResumeState().catch(() => null));
  const chat = useChatStore.getState();
  // Whatever was typed or opened in the moment this took wins.
  state = { chat: state.chat ?? saved.chat, drafts: { ...saved.drafts, ...state.drafts } };
  const untouched = !chat.sessionId && !chat.creatingSession && chat.messages.length === 0;
  const restoring = untouched ? saved.chat : null;
  useResumeStore.setState({ loaded: true, restoring });
  if (restoring) useChatStore.setState({ replaying: true, title: restoring.title });
}

/** The engine is up: open the last chat, unless something else took its place
    (a share, a tapped notification, a chat picked from the menu). */
export async function finishRestore(): Promise<void> {
  await started;
  const { restoring } = useResumeStore.getState();
  if (!restoring) return;
  const { id, cwd, title, providerId, modelId } = restoring;
  await useChatStore
    .getState()
    .loadSession(id, cwd, title ?? undefined, providerId ?? undefined, modelId ?? undefined);
  const now = useChatStore.getState();
  if (now.sessionId === id && now.error && now.messages.length === 0) {
    // Gone (deleted elsewhere) or unreadable: a new chat, not an error card
    // about something the user didn't ask for. What was typed stays.
    const typed = draftFor(id);
    forgetChat(id);
    if (typed && !draftFor(NEW_CHAT)) {
      state = { ...state, drafts: withDraft(state.drafts, NEW_CHAT, typed) };
    }
    useChatStore.setState({
      sessionId: null,
      cwd: null,
      chatDir: null,
      title: null,
      error: null,
      errorType: null,
      busy: false,
      replaying: false,
      sessionConcluded: false,
      sessionProviderId: null,
      sessionModelId: null,
      isDefaultFolder: true,
    });
    void now.refreshProvider();
  }
}
