import {
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
  type MutableRefObject,
} from 'react';
import { useVirtualizer } from '@tanstack/react-virtual';
import { MessageItem, messageHasThinkingBox } from './MessageItem';
import { ThinkingIndicator, type ProgressStage } from './ThinkingIndicator';
import type { Message } from '@/stores/chatStore';
import { useFindStore } from '@/stores/findStore';
import { isAndroid } from '@/lib/platform';
import { KittyIcon } from '@/components/icons/KittyIcon';
import { ipc, onConfigChanged } from '@/lib/ipc';
import { planViews } from '@/lib/plan';
import { firstShown, OLDER_STEP, wantsOlder } from './messageWindow';

/** Settings → General → "Show task plans", kept current. */
function useShowTaskPlans(): boolean {
  const [show, setShow] = useState(false);
  useEffect(() => {
    let live = true;
    const load = () =>
      void ipc
        .getConfig()
        .then((c) => live && setShow(Boolean(c.show_task_plans)))
        .catch(() => {});
    load();
    const un = onConfigChanged(load);
    return () => {
      live = false;
      void un.then((f) => f());
    };
  }, []);
  return show;
}

// Below this many messages we render plainly (the well-tested path); beyond it
// we virtualize so a 500+ message session scrolls smoothly (Phase 8).
const VIRTUALIZE_THRESHOLD = 200;

// How close to the bottom (px) still counts as "at the bottom" for
// auto-scroll purposes — a streaming reply grows the scroll height every
// few tokens, so an exact `=== ` check would drop stickiness on the very
// next delta.
const BOTTOM_EPSILON = 48;
const SCROLL_BTN_THRESHOLD = 180;

function dismissKeyboardOnUpwardScroll(
  el: HTMLDivElement,
  lastScrollTopRef: MutableRefObject<number>,
  touchActive: boolean
) {
  const top = el.scrollTop;
  const delta = top - lastScrollTopRef.current;
  lastScrollTopRef.current = top;
  if (!isAndroid() || !touchActive || delta >= -6) return;
  const active = document.activeElement;
  if (active instanceof HTMLTextAreaElement || active instanceof HTMLInputElement) {
    active.blur();
  }
}

/** The shared scroll-container element (ref) and a snapshot of its scrollTop
    carried across the PlainList<->VirtualList switch (WS8). Both lists receive
    them so crossing VIRTUALIZE_THRESHOLD mid-stream doesn't lose the user's
    scroll position (or, if they were at the bottom, yank them somewhere) when
    one component unmounts and the other mounts in its place. */
export interface ScrollCarry {
  scrollRef: MutableRefObject<HTMLDivElement | null>;
  savedScrollRef: MutableRefObject<number | null>;
}

export function MessageList({
  messages,
  empty,
  stage,
}: {
  messages: Message[];
  empty: string;
  stage: ProgressStage | null;
}) {
  const scrollRef = useRef<HTMLDivElement>(null);
  const savedScrollRef = useRef<number | null>(null);
  const carry: ScrollCarry = { scrollRef, savedScrollRef };
  // While the find bar is open every message is rendered, so every match is
  // in the page to be found and scrolled to (`FindBar`).
  const finding = useFindStore((s) => s.open);
  const showPlans = useShowTaskPlans();
  const plans = useMemo(() => (showPlans ? planViews(messages) : null), [showPlans, messages]);
  // Android builds a chat from its end, and older messages as they are
  // scrolled to, at any length.
  const android = isAndroid();
  return messages.length > VIRTUALIZE_THRESHOLD && !finding && !android ? (
    <VirtualList messages={messages} stage={stage} carry={carry} plans={plans} />
  ) : (
    <PlainList
      messages={messages}
      empty={empty}
      stage={stage}
      carry={carry}
      plans={plans}
      fromEnd={android}
      finding={finding}
    />
  );
}

/** Snapshot current scrollTop before unmount and restore it on mount, so the
    PlainList<->VirtualList switch preserves position. Runs its cleanup on
    unmount and its restore on the first mount only ([] deps). */
function useScrollCarry(
  { scrollRef, savedScrollRef }: ScrollCarry,
  stickToBottomRef: MutableRefObject<boolean>
) {
  useEffect(() => {
    const el = scrollRef.current;
    if (el && savedScrollRef.current != null) {
      el.scrollTop = savedScrollRef.current;
      savedScrollRef.current = null;
      // Re-derive stickiness from the restored position, not the fresh `true`
      // default — else the next auto-scroll yanks a scrolled-up reader down.
      stickToBottomRef.current = el.scrollHeight - el.scrollTop - el.clientHeight <= BOTTOM_EPSILON;
    }
    // Snapshot the element for the cleanup — by the time the cleanup runs
    // (component type switch), `scrollRef.current` may point elsewhere.
    const elForCleanup = scrollRef.current;
    return () => {
      if (elForCleanup) savedScrollRef.current = elForCleanup.scrollTop;
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);
}

function PlainList({
  messages,
  empty,
  stage,
  carry,
  plans,
  fromEnd,
  finding,
}: {
  messages: Message[];
  empty: string;
  stage: ProgressStage | null;
  carry: ScrollCarry;
  plans: ReturnType<typeof planViews> | null;
  /** Render the newest messages first and older ones as the user nears them.
      Reading a message's markdown is most of the cost of opening a chat, and
      a phone spent seconds on messages nobody had scrolled to. */
  fromEnd: boolean;
  finding: boolean;
}) {
  const { scrollRef } = carry;
  // The oldest message on the page, by id: messages are only ever added at the
  // end, or the whole chat is replaced, which starts over from its end.
  const [oldestId, setOldestId] = useState<string | null>(null);
  // Finding needs the whole chat on the page, and what it found stays there.
  const start = fromEnd && !finding ? firstShown(messages, oldestId) : 0;
  // Pinned once per chat, so a streaming reply doesn't push messages out at
  // the top while they are being read.
  const startId = messages[start]?.id ?? null;
  if (fromEnd && startId !== oldestId) setOldestId(startId);
  // Only auto-scroll on new content if the user was already at (or near)
  // the bottom — otherwise a streaming reply keeps yanking them back down
  // every time they scroll up to reread something.
  const stickToBottomRef = useRef(true);
  const lastScrollTopRef = useRef(0);
  const touchActiveRef = useRef(false);
  const [showScrollBottom, setShowScrollBottom] = useState(false);
  useScrollCarry(carry, stickToBottomRef);
  const handleScroll = () => {
    const el = scrollRef.current;
    if (!el) return;
    const wentUp = el.scrollTop < lastScrollTopRef.current - 1;
    dismissKeyboardOnUpwardScroll(el, lastScrollTopRef, touchActiveRef.current);
    const dist = el.scrollHeight - el.scrollTop - el.clientHeight;
    // Leaving the bottom takes a scroll up. The distance alone also grows when
    // a message that has just come into view turns out taller than guessed.
    if (dist <= BOTTOM_EPSILON) stickToBottomRef.current = true;
    else if (wentUp) stickToBottomRef.current = false;
    setShowScrollBottom(
      messages.length > 0 && !stickToBottomRef.current && dist > SCROLL_BTN_THRESHOLD
    );
    showOlder(el);
  };
  // Bring in the next few older messages when the top of the page is near.
  // Where the reader was is remembered as the distance from the bottom, the
  // one end that adding messages at the top doesn't move.
  const beforeOlder = useRef<{ start: number; fromBottom: number } | null>(null);
  const showOlder = (el: HTMLDivElement) => {
    if (beforeOlder.current || !wantsOlder(start, el.scrollTop, el.clientHeight)) return;
    beforeOlder.current = { start, fromBottom: el.scrollHeight - el.scrollTop };
    setOldestId(messages[Math.max(0, start - OLDER_STEP)].id);
  };
  useLayoutEffect(() => {
    const el = scrollRef.current;
    const before = beforeOlder.current;
    beforeOlder.current = null;
    if (!el || !before || before.start === start) return;
    // The browser keeps the reader's place by itself except at the very top.
    // Setting the position regardless would stop a flick in its tracks.
    const want = el.scrollHeight - before.fromBottom;
    if (!stickToBottomRef.current && el.scrollTop <= 1 && want > 1) el.scrollTop = want;
  }, [start, startId, scrollRef]);
  useEffect(() => {
    const el = scrollRef.current;
    if (el && stickToBottomRef.current) el.scrollTop = el.scrollHeight;
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [messages, start]);
  // Short messages may not fill the screen, which then has nothing to scroll:
  // go on until there is a page to spare above.
  useEffect(() => {
    const el = scrollRef.current;
    if (el && start > 0 && el.clientHeight > 0) showOlder(el);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [startId]);
  useEffect(() => {
    const el = scrollRef.current;
    if (!el || typeof ResizeObserver === 'undefined') return;
    const ro = new ResizeObserver(() => {
      if (stickToBottomRef.current) el.scrollTop = el.scrollHeight;
    });
    ro.observe(el);
    // A message coming into view gets its real height in place of the guess
    // (`content-visibility`): follow the bottom down.
    const settle = () => {
      if (stickToBottomRef.current) el.scrollTop = el.scrollHeight;
    };
    el.addEventListener('contentvisibilityautostatechange', settle, true);
    return () => {
      ro.disconnect();
      el.removeEventListener('contentvisibilityautostatechange', settle, true);
    };
  }, [scrollRef]);
  const scrollToBottom = () => {
    const el = scrollRef.current;
    if (!el) return;
    stickToBottomRef.current = true;
    setShowScrollBottom(false);
    el.scrollTo({ top: el.scrollHeight, behavior: 'smooth' });
  };
  const last = messages[messages.length - 1];
  const stageInLastTurn = Boolean(stage && last && messageHasThinkingBox(last));
  return (
    <div className="message-list-wrap">
      <div
        className={`message-list${messages.length === 0 ? ' empty' : ''}${finding ? ' finding' : ''}`}
        ref={scrollRef}
        onScroll={handleScroll}
        onTouchStart={() => {
          touchActiveRef.current = true;
        }}
        onTouchEnd={() => {
          touchActiveRef.current = false;
        }}
        onTouchCancel={() => {
          touchActiveRef.current = false;
        }}
      >
        {messages.length === 0 && (
          <div className="chat-empty-state">
            <KittyIcon size={28} />
            <p className="chat-empty-title">{empty}</p>
            <p className="muted chat-empty-sub">
              {isAndroid()
                ? 'Ask anything, attach photos or files, or type / for commands.'
                : 'Ask anything, drop files, or type / for commands.'}
            </p>
          </div>
        )}
        {messages.slice(start).map((m, at) => {
          const i = start + at;
          return (
            <MessageItem
              key={m.id}
              message={m}
              index={i}
              progressStage={stageInLastTurn && i === messages.length - 1 ? stage : null}
              plan={plans?.get(m.id) ?? null}
            />
          );
        })}
        {stage && !stageInLastTurn && <ThinkingIndicator stage={stage} />}
      </div>
      {showScrollBottom && (
        <button
          type="button"
          className="scroll-bottom-btn"
          aria-label="Jump to latest"
          onClick={scrollToBottom}
        >
          ↓ Latest
        </button>
      )}
    </div>
  );
}

function VirtualList({
  messages,
  stage,
  carry,
  plans,
}: {
  messages: Message[];
  stage: ProgressStage | null;
  carry: ScrollCarry;
  plans: ReturnType<typeof planViews> | null;
}) {
  const { scrollRef } = carry;
  const stickToBottomRef = useRef(true);
  const lastScrollTopRef = useRef(0);
  const touchActiveRef = useRef(false);
  const [showScrollBottom, setShowScrollBottom] = useState(false);
  useScrollCarry(carry, stickToBottomRef);
  const rv = useVirtualizer({
    count: messages.length,
    getScrollElement: () => scrollRef.current,
    estimateSize: () => 90,
    overscan: 10,
  });

  const handleScroll = () => {
    const el = scrollRef.current;
    if (!el) return;
    dismissKeyboardOnUpwardScroll(el, lastScrollTopRef, touchActiveRef.current);
    const dist = el.scrollHeight - el.scrollTop - el.clientHeight;
    stickToBottomRef.current = dist <= BOTTOM_EPSILON;
    setShowScrollBottom(dist > SCROLL_BTN_THRESHOLD);
  };

  const scrollToBottom = () => {
    stickToBottomRef.current = true;
    setShowScrollBottom(false);
    if (messages.length > 0) rv.scrollToIndex(messages.length - 1, { align: 'end' });
  };

  // Keep pinned to the newest content as messages stream/append — but only
  // while the user is already at the bottom (see PlainList's same check).
  useEffect(() => {
    if (messages.length > 0 && stickToBottomRef.current) {
      rv.scrollToIndex(messages.length - 1, { align: 'end' });
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [messages]);
  useEffect(() => {
    const el = scrollRef.current;
    if (!el || typeof ResizeObserver === 'undefined') return;
    const ro = new ResizeObserver(() => {
      if (messages.length > 0 && stickToBottomRef.current) {
        rv.scrollToIndex(messages.length - 1, { align: 'end' });
      }
    });
    ro.observe(el);
    return () => ro.disconnect();
  }, [scrollRef, rv, messages.length]);

  const last = messages[messages.length - 1];
  const stageInLastTurn = Boolean(stage && last && messageHasThinkingBox(last));

  return (
    <div className="message-list-wrap">
      <div
        className="message-list"
        ref={scrollRef}
        onScroll={handleScroll}
        onTouchStart={() => {
          touchActiveRef.current = true;
        }}
        onTouchEnd={() => {
          touchActiveRef.current = false;
        }}
        onTouchCancel={() => {
          touchActiveRef.current = false;
        }}
      >
        <div style={{ height: rv.getTotalSize(), position: 'relative', width: '100%' }}>
          {rv.getVirtualItems().map((vi) => (
            <div
              key={messages[vi.index].id}
              data-index={vi.index}
              ref={rv.measureElement}
              style={{
                position: 'absolute',
                top: 0,
                left: 0,
                width: '100%',
                transform: `translateY(${vi.start}px)`,
              }}
            >
              <MessageItem
                message={messages[vi.index]}
                index={vi.index}
                progressStage={stageInLastTurn && vi.index === messages.length - 1 ? stage : null}
                plan={plans?.get(messages[vi.index].id) ?? null}
              />
            </div>
          ))}
        </div>
        {stage && !stageInLastTurn && <ThinkingIndicator stage={stage} />}
      </div>
      {showScrollBottom && (
        <button
          type="button"
          className="scroll-bottom-btn"
          aria-label="Jump to latest"
          onClick={scrollToBottom}
        >
          ↓ Latest
        </button>
      )}
    </div>
  );
}
