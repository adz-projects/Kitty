import { useEffect, useRef, useState, type Dispatch, type SetStateAction } from 'react';
import { isAndroid } from '@/lib/platform';
import { draftFor, draftKey, rememberDraft, useResumeStore } from '@/lib/resume';
import { useChatStore } from '@/stores/chatStore';

/** The composer's text. On Android each chat keeps its own unsent text, which
    also survives the app being closed (`lib/resume.ts`); on the desktop it is
    plain state. `onSwap` runs when another chat's text takes its place. */
export function useDraftText(onSwap: () => void): [string, Dispatch<SetStateAction<string>>] {
  const android = isAndroid();
  const sessionId = useChatStore((s) => s.sessionId);
  const loaded = useResumeStore((s) => s.loaded);
  const restoring = useResumeStore((s) => s.restoring);
  const key = draftKey(sessionId, restoring);
  const [text, setText] = useState(() => (android ? draftFor(key) : ''));
  const shown = useRef({ key, loaded });
  const latest = useRef(text);
  latest.current = text;
  const swap = useRef(onSwap);
  swap.current = onSwap;
  // From the start when the first render already has a draft.
  const swapped = useRef(text !== '');

  useEffect(() => {
    if (!android) return;
    const before = shown.current;
    if (before.key === key && before.loaded === loaded) return;
    shown.current = { key, loaded };
    // Typed before the saved drafts were read: it stays, as this chat's.
    if (!before.loaded && loaded && latest.current) {
      rememberDraft(key, latest.current);
      return;
    }
    const draft = draftFor(key);
    if (draft === latest.current) return;
    swapped.current = true;
    setText(draft);
  }, [android, key, loaded]);

  useEffect(() => {
    // Once the new text is on the page: its size is what `onSwap` is for.
    if (swapped.current) swap.current();
    swapped.current = false;
    // Only for the chat whose text this is: on a switch the effect above
    // replaces the text first.
    if (android && shown.current.key === key && useResumeStore.getState().loaded) {
      rememberDraft(key, text);
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [android, text]);

  return [text, setText];
}
