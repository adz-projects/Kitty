import { useEffect, useState } from 'react';
import {
  formatDuration,
  isLiveRun,
  isStalled,
  otherVariants,
  runDelivering,
  runForSession,
  reportLabel,
  runStartedMs,
  runStatusLine,
  stageLabel,
  usesWebSearch,
  variantLabel,
} from '@/lib/cartridges';
import { ipc } from '@/lib/ipc';
import { isAndroid } from '@/lib/platform';
import { useCartridgeStore } from '@/stores/cartridgeStore';
import { useChatStore } from '@/stores/chatStore';

/** The button for running a run again as another variant. */
const VARIANT_ACTIONS: Record<string, string> = {
  multishot: 'Run as multishot',
  oneshot: 'Run as one pass',
  factcheck: 'Run with fact-checking',
  default: 'Run without fact-checking',
};

function variantAction(variant: string): string {
  return VARIANT_ACTIONS[variant] ?? `Run as ${variant}`;
}

/** The current time, ticking once a second while `on`: what makes "last
    activity 12s ago" count up between the engine's reports. */
function useNow(on: boolean): number {
  const [now, setNow] = useState(() => Date.now());
  useEffect(() => {
    if (!on) return;
    const t = window.setInterval(() => setNow(Date.now()), 1000);
    return () => window.clearInterval(t);
  }, [on]);
  return now;
}

/** A chat's cartridge run (`/critique`, `/deepresearch`, ...): what runs and
    why, its stages with the current one marked, what the stage is writing,
    how long since anything happened, Watch and Stop; once it is done, a way
    to run it again as the other variant. The engine does the work and
    reports `cartridge://progress`; at the end it posts the deliverable in
    the chat, which is reloaded once to show it. */
export function CartridgeRunCard({ sessionId }: { sessionId: string | null }) {
  const init = useCartridgeStore((s) => s.init);
  const loadForSession = useCartridgeStore((s) => s.loadForSession);
  const runs = useCartridgeStore((s) => s.runs);
  const catalog = useCartridgeStore((s) => s.catalog);
  const braveConfigured = useCartridgeStore((s) => s.braveConfigured);
  const reloaded = useCartridgeStore((s) => s.reloaded);
  const markReloaded = useCartridgeStore((s) => s.markReloaded);
  const cancel = useCartridgeStore((s) => s.cancel);
  const rerun = useCartridgeStore((s) => s.rerun);
  const reloadCurrent = useChatStore((s) => s.reloadCurrent);
  const busy = useChatStore((s) => s.busy);
  const cwd = useChatStore((s) => s.cwd);
  const lastAnswer = useChatStore((s) => {
    const last = s.messages[s.messages.length - 1];
    return last?.role === 'assistant' ? last.text : null;
  });
  const [error, setError] = useState<string | null>(null);
  const [dismissed, setDismissed] = useState<string[]>([]);
  const run = runForSession(runs, sessionId);
  const live = run ? isLiveRun(run.status) : false;
  const now = useNow(live);

  useEffect(() => {
    void init();
  }, [init]);
  useEffect(() => {
    if (sessionId) void loadForSession(sessionId);
  }, [sessionId, loadForSession]);

  // The deliverable (or the failure note) is posted by the engine outside
  // any turn this window streamed: reload once to show it. Never while this
  // chat is mid-reply; the effect runs again when the reply ends.
  const finished = run && !live ? run.id : null;
  useEffect(() => {
    if (!finished || busy || reloaded.includes(finished)) return;
    markReloaded(finished);
    void reloadCurrent();
  }, [finished, busy, reloaded, markReloaded, reloadCurrent]);

  if (!run || dismissed.includes(run.id)) return null;
  // A finished run stays only while its deliverable is the chat's last word;
  // one that failed or was stopped, until it is dismissed or run again.
  if (run.status === 'done' && !(lastAnswer !== null && runDelivering([run], lastAnswer))) {
    return null;
  }

  const name =
    run.cartridge.name ??
    catalog.find((c) => c.id === run.cartridge.id)?.name ??
    `/${run.cartridge.command}`;
  const others = otherVariants(run, catalog);
  const braveNotice = usesWebSearch(run, catalog) && braveConfigured === false;
  const cur = run.current ?? null;
  const stalled = isStalled(run, now);
  const variant = variantLabel(run, catalog);
  const started = runStartedMs(run);

  const watch = (stageSession: string, label: string) => {
    if (isAndroid()) {
      void useChatStore.getState().spectateSession(stageSession, label);
      return;
    }
    void ipc
      .openNewChatWindow({
        session_id: stageSession,
        cwd: cwd ?? '',
        spectate: true,
        specialist: label,
      })
      .catch(() => {
        // A convenience: the run carries on whether or not it opens.
      });
  };

  const runAgain = async (variant: string) => {
    setError(null);
    try {
      await rerun(run.id, variant);
    } catch (e) {
      setError(String(e));
    }
  };

  // A new chat that starts from the deliverable: it rides as a document
  // chip, so the next message is about the report, not a copy of it.
  const continueInNewChat = async () => {
    const report = run.deliverable ?? '';
    if (!report.trim()) return;
    setError(null);
    try {
      const chat = useChatStore.getState();
      await chat.newSession();
      useChatStore.getState().addPastedText(report, reportLabel(report, name));
    } catch (e) {
      setError(String(e));
    }
  };

  return (
    <section className="run-card" aria-label={`${name} run`}>
      <div className="run-card-head">
        <strong>{name}</strong>
        <span className="muted" title={run.choice_reason ?? undefined}>
          {variant ? `${variant}${run.choice_reason ? ` · ${run.choice_reason}` : ''}` : ''}
        </span>
        {live && (
          <button onClick={() => void cancel(run.id)} title="Stop the run. Nothing is posted.">
            Stop
          </button>
        )}
      </div>
      {run.stages.length > 1 && (
        <ol className="run-stages">
          {run.stages.map((s) => (
            <li
              key={s.id}
              className={
                s.id === cur?.stage ? 'run-stage active' : `run-stage run-stage-${s.status}`
              }
            >
              {stageLabel(s.id)}
            </li>
          ))}
        </ol>
      )}
      <div role="status" className="run-card-status">
        {live && <span className="progress-dot" aria-hidden="true" />}
        <span>{runStatusLine(run)}</span>
        {live && started !== null && (
          <span className="muted run-elapsed">{formatDuration(now - started)}</span>
        )}
        {cur && (
          <button
            className="link"
            onClick={() =>
              watch(
                cur.session_id,
                run.stages.length > 1 ? `${name}: ${stageLabel(cur.stage)}` : name
              )
            }
            title="Open this stage's chat in a new window and follow it live"
          >
            Watch
          </button>
        )}
      </div>
      {live && stalled && cur && (
        <div className="run-notice run-stalled">
          No activity for {formatDuration(now - cur.last_activity_ms)}. It may be stuck: Stop it, or
          give it a little longer.
        </div>
      )}
      {braveNotice && (
        <div className="run-notice">
          This searches the web without a Brave key, so it uses Firecrawl’s free search. Kitty’s
          tested runs used Brave.{' '}
          <button className="link" onClick={() => void ipc.openSettings('mcp_servers')}>
            Add a Brave key
          </button>
        </div>
      )}
      {!live && (
        <div className="run-card-actions">
          {run.status === 'done' && run.deliverable && (
            <button
              onClick={() => void continueInNewChat()}
              title="Start a new chat with this as its context"
            >
              New chat from this
            </button>
          )}
          {run.status !== 'done' && (
            <>
              <button onClick={() => void runAgain(run.variant)}>Run again</button>
              <button className="link" onClick={() => setDismissed((d) => [...d, run.id])}>
                Dismiss
              </button>
            </>
          )}
          {others.map((v) => (
            <button key={v} onClick={() => void runAgain(v)}>
              {variantAction(v)}
            </button>
          ))}
        </div>
      )}
      {error && <div className="run-notice run-stalled">{error}</div>}
    </section>
  );
}
