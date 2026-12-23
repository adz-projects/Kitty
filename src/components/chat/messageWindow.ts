// Which of a long chat's messages are on the page when it is built from its end
// (`PlainList`'s `fromEnd`, Android). Pure, so the rules are testable.

/** How many of the newest messages a chat opens with. */
export const NEWEST_FIRST = 12;
/** How many older ones are added each time the reader nears the top. */
export const OLDER_STEP = 12;
/** How near the top is near, in heights of the list. */
const NEAR_TOP_PAGES = 2;

/** The index of the first message to render. `oldestId` is the oldest one
    already on the page; without it (or when it is gone, because another chat
    was opened) only the newest few are. */
export function firstShown(messages: { id: string }[], oldestId: string | null): number {
  const at = oldestId === null ? -1 : messages.findIndex((m) => m.id === oldestId);
  return at >= 0 ? at : Math.max(0, messages.length - NEWEST_FIRST);
}

/** Whether older messages should be brought in now. */
export function wantsOlder(start: number, scrollTop: number, clientHeight: number): boolean {
  return start > 0 && scrollTop < clientHeight * NEAR_TOP_PAGES;
}
