import { useCallback, useEffect, useRef, useState } from 'react';
import { ipc, type MemoryMigration } from '@/lib/ipc';
import { isAndroid } from '@/lib/platform';
import { Banner } from '@/components/shared/Banner';

/** When the user last said "ask again later": a timestamp in ms. */
export const MIGRATION_SNOOZE_KEY = 'kitty.memory-migration-snooze-until';
export const SNOOZE_MS = 2 * 60 * 60 * 1000;
/** How often to look again while idle (snooze expiry, memory switched on). */
const IDLE_POLL_MS = 10 * 60 * 1000;
/** How often to read progress while a run is going. */
const RUN_POLL_MS = 3000;

/** "about a minute", "about 35 minutes", "about 1 hour 20 minutes". Pure. */
export function durationText(seconds: number): string {
  const minutes = Math.max(1, Math.round(seconds / 60));
  if (minutes === 1) return 'about a minute';
  if (minutes < 60) return `about ${minutes} minutes`;
  // Round to five minutes first, so 2 h 58 m reads "about 3 hours".
  const rounded = Math.round(minutes / 5) * 5;
  const hours = Math.floor(rounded / 60);
  const rest = rounded % 60;
  const h = `${hours} hour${hours === 1 ? '' : 's'}`;
  return rest === 0 ? `about ${h}` : `about ${h} ${rest} minutes`;
}

/** Items waiting to move. Pure. */
export function pendingCount(m: MemoryMigration): number {
  return m.chunks_pending + m.claims_pending;
}

/** What the offer says. Pure. */
export function offerText(m: MemoryMigration): string {
  const n = pendingCount(m).toLocaleString();
  const time =
    m.estimate_seconds != null
      ? `It takes ${durationText(m.estimate_seconds)}`
      : 'Kitty could not estimate how long it takes';
  return (
    `Part of Kitty’s memory (${n} items) was saved with an older embedding model, so Kitty can’t ` +
    `find it when it’s relevant. ${time} to update, and you can keep chatting meanwhile.`
  );
}

/** What the progress line says. Pure. */
export function progressText(m: MemoryMigration): string {
  const total = Math.max(m.started_with, m.migrated);
  const left = m.estimate_seconds != null ? ` (${durationText(m.estimate_seconds)} left)` : '';
  return `Updating Kitty’s memory: ${m.migrated.toLocaleString()} of ${total.toLocaleString()}${left}.`;
}

/** Share of `total` items recall can reach (0–100, rounded down so it
    never reads 100 while anything is left). Pure. */
export function reachablePercent(total: number, m: MemoryMigration): number {
  if (total <= 0) return 100;
  const reachable = Math.max(0, total - pendingCount(m));
  return Math.floor((reachable / total) * 100);
}

/** Whether the user's "ask again later" still holds at `now`. Pure. */
export function isSnoozed(stored: string | null, now: number): boolean {
  const until = stored ? Number(stored) : 0;
  return Number.isFinite(until) && until > now;
}

type Shown = 'none' | 'offer' | 'running' | 'done' | 'stopped';

/** Offers to move memory stored under EmbeddingGemma 1 into the current
    model now, or to ask again in two hours; then shows progress. Desktop
    only (memorabilia does not run on Android). */
export function MemoryMigrationBanner() {
  const [status, setStatus] = useState<MemoryMigration | null>(null);
  const [shown, setShown] = useState<Shown>('none');
  const [error, setError] = useState<string | null>(null);
  const wasRunning = useRef(false);

  const refresh = useCallback(async () => {
    const s = await ipc.getMemoryMigration().catch(() => null);
    setStatus(s);
    if (!s) {
      setShown((v) => (v === 'done' || v === 'stopped' ? v : 'none'));
      return;
    }
    if (s.running) {
      wasRunning.current = true;
      setShown('running');
    } else if (wasRunning.current) {
      wasRunning.current = false;
      setShown(s.needed ? 'stopped' : 'done');
    } else if (s.needed && !isSnoozed(localStorage.getItem(MIGRATION_SNOOZE_KEY), Date.now())) {
      setShown((v) => (v === 'done' || v === 'stopped' ? v : 'offer'));
    } else {
      setShown((v) => (v === 'offer' ? 'none' : v));
    }
  }, []);

  useEffect(() => {
    if (isAndroid()) return;
    void refresh();
    const delay = shown === 'running' ? RUN_POLL_MS : IDLE_POLL_MS;
    const timer = window.setInterval(() => void refresh(), delay);
    return () => window.clearInterval(timer);
  }, [refresh, shown]);

  const startNow = async () => {
    setError(null);
    try {
      const r = await ipc.startMemoryMigration();
      wasRunning.current = true;
      setStatus(r.status);
      setShown('running');
    } catch (e) {
      setError(String(e));
    }
  };

  const askLater = () => {
    localStorage.setItem(MIGRATION_SNOOZE_KEY, String(Date.now() + SNOOZE_MS));
    setShown('none');
  };

  if (shown === 'none' || !status) return null;
  if (shown === 'offer') {
    return (
      <Banner
        tone="warn"
        actions={
          <>
            <button className="link" onClick={() => void startNow()}>
              Do it now
            </button>
            <button className="link" onClick={askLater}>
              Ask again in 2 hours
            </button>
          </>
        }
      >
        {offerText(status)}
        {error && ` ${error}`}
      </Banner>
    );
  }
  if (shown === 'running') {
    return <Banner tone="ok">{progressText(status)}</Banner>;
  }
  const dismiss = (
    <button className="link" onClick={() => setShown('none')}>
      Dismiss
    </button>
  );
  if (shown === 'done') {
    return (
      <Banner tone="ok" actions={dismiss}>
        Kitty’s memory is up to date: {status.migrated.toLocaleString()} items can be found again.
      </Banner>
    );
  }
  return (
    <Banner tone="warn" actions={dismiss}>
      Updating Kitty’s memory stopped with {pendingCount(status).toLocaleString()} items left
      {status.last_error ? ` (${status.last_error})` : ''}. The rest is updated overnight, or Kitty
      offers again later.
    </Banner>
  );
}
