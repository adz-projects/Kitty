import { useEffect, useState } from 'react';
import type { PendingApproval, ProviderView } from '@/lib/types';
import { ipc, pickFolder } from '@/lib/ipc';
import { isAndroid } from '@/lib/platform';
import { defaultSetup, problemsNote, type SchedulePlanView } from '@/lib/schedule';
import { setupTitle } from '@/components/settings/setups/setupUtils';
import { useApprovalStore } from '@/stores/approvalStore';
import { useChatStore } from '@/stores/chatStore';
import { MarkdownBlocks } from './MarkdownBlocks';

/** A `/schedule` plan waiting for the user: what each run does, when, in
    which folder and on which setup. Approve saves it as a scheduled task
    (the same as Settings → Scheduled tasks would); Revise sends the user's
    words back so the model redrafts it; Reject ends it. Never answered
    automatically (`approvals::ALWAYS_ASK_TOOLS`). */
export function SchedulePrompt({
  approval,
  inline = true,
}: {
  approval: PendingApproval;
  inline?: boolean;
}) {
  const answer = useApprovalStore((s) => s.answer);
  const answering = useApprovalStore((s) => s.answering.includes(approval.action_id));
  const chatProvider = useChatStore((s) =>
    s.sessionId === approval.session_id ? s.sessionProviderId : null
  );
  const [plan, setPlan] = useState<SchedulePlanView | null>(null);
  const [loadFailed, setLoadFailed] = useState(false);
  const [setups, setSetups] = useState<ProviderView[]>([]);
  const [setup, setSetup] = useState<string | null>(null);
  const [folder, setFolder] = useState<string | null>(null);
  const [revising, setRevising] = useState(false);
  const [notes, setNotes] = useState('');
  const [working, setWorking] = useState(false);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    let live = true;
    ipc
      .previewSchedule(approval.tool_args)
      .then((p) => live && setPlan(p))
      .catch(() => live && setLoadFailed(true));
    // Best-effort: an empty list leaves only "the default when it runs".
    ipc
      .listProviders()
      .then((ps) => live && setSetups(ps.filter((p) => !p.disabled_reason)))
      .catch(() => {});
    return () => {
      live = false;
    };
  }, [approval.tool_args]);

  const chosenSetup =
    setup ??
    defaultSetup(
      chatProvider,
      setups.map((s) => s.id)
    );
  const chosenFolder = folder ?? plan?.folder ?? null;
  // A folder chosen here replaces the plan's, and with it any problem the
  // plan's folder had.
  const problems = (plan?.problems ?? []).filter(
    (p) => folder === null || !p.startsWith('The folder')
  );
  const busy = answering || working;

  const noEnter = (e: React.KeyboardEvent) => {
    if (e.key === 'Enter') e.preventDefault();
  };

  const save = async () => {
    setWorking(true);
    setError(null);
    try {
      await ipc.scheduleApply(approval.session_id, approval.action_id, chosenSetup || null, folder);
    } catch (e) {
      setError(String(e));
      setWorking(false);
    }
  };

  const chooseFolder = async () => {
    const picked = await pickFolder();
    if (picked) setFolder(picked.replace(/\\/g, '/'));
  };

  const startRevising = () => {
    setNotes((n) => n || problemsNote(problems));
    setRevising(true);
  };

  return (
    <div
      className={inline ? 'approval schedule-plan' : 'approval schedule-plan approval-in-dialog'}
      role={inline ? 'alertdialog' : undefined}
      aria-label={inline ? 'Scheduled task to approve' : undefined}
    >
      <div className="approval-head">
        <strong>Scheduled task{plan?.name ? `: ${plan.name}` : ''}</strong>
      </div>
      {loadFailed ? (
        <p className="muted">The plan could not be read.</p>
      ) : !plan ? (
        <p className="muted">Reading the plan…</p>
      ) : (
        <>
          {plan.summary && <p className="schedule-summary">{plan.summary}</p>}
          <dl className="schedule-facts">
            <dt>When</dt>
            <dd>{plan.when}</dd>
            <dt>Folder</dt>
            <dd>
              <span className="schedule-folder" title={chosenFolder ?? undefined}>
                {chosenFolder ?? 'Its own new folder'}
              </span>
              {!isAndroid() && (
                <button
                  className="link"
                  disabled={busy}
                  onKeyDown={noEnter}
                  onClick={() => void chooseFolder()}
                >
                  Change…
                </button>
              )}
            </dd>
            <dt>Runs on</dt>
            <dd>
              <select
                value={chosenSetup}
                disabled={busy}
                onChange={(e) => setSetup(e.target.value)}
              >
                <option value="">The default setup when it runs</option>
                {setups.map((p) => (
                  <option key={p.id} value={p.id} title={setupTitle(p)}>
                    {p.name}
                  </option>
                ))}
              </select>
            </dd>
          </dl>
          <div className="research-plan-body">
            <MarkdownBlocks text={plan.instructions || '_No instructions._'} />
          </div>
          {problems.length > 0 && (
            <ul className="schedule-problems" role="status">
              {problems.map((p) => (
                <li key={p}>{p}</li>
              ))}
            </ul>
          )}
        </>
      )}
      {error && <div className="chat-error">{error}</div>}
      {revising ? (
        <>
          <label className="research-plan-notes">
            <span className="muted">What should change?</span>
            <textarea
              value={notes}
              rows={3}
              autoFocus
              onChange={(e) => setNotes(e.target.value)}
              placeholder="e.g. make it 8am instead, and skip files under 1 MB"
            />
          </label>
          <div className="actions">
            <button
              className="primary"
              disabled={busy || notes.trim() === ''}
              onKeyDown={noEnter}
              onClick={() => void answer(approval.action_id, 'revise', notes.trim())}
            >
              Send revisions
            </button>
            <button disabled={busy} onKeyDown={noEnter} onClick={() => setRevising(false)}>
              Back
            </button>
          </div>
        </>
      ) : (
        <div className="actions">
          <button
            className="primary"
            disabled={busy || !plan || problems.length > 0}
            onKeyDown={noEnter}
            onClick={() => void save()}
          >
            Approve and schedule
          </button>
          <button disabled={busy} onKeyDown={noEnter} onClick={startRevising}>
            Revise…
          </button>
          <button
            disabled={busy}
            onKeyDown={noEnter}
            onClick={() =>
              void answer(approval.action_id, 'reject', 'The user rejected the scheduled task.')
            }
          >
            Reject
          </button>
        </div>
      )}
    </div>
  );
}
